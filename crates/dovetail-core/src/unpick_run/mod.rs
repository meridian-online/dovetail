//! unpick_run: unpicking applied to a session.
//!
//! [`apply`] measures every nested column of a session's `src`
//! ([`crate::nested_evidence`]), proposes what to do with each
//! ([`crate::unpick::propose`]) and rewrites `src` to match: each table that
//! gives up or neatens a column becomes a view of the same name over its old
//! rows, which move aside, and each proposed table appears as a view beside
//! it. dovetail's relationship and role discovery then runs over `src`
//! unchanged, so the proposed tables get keys, joins and roles like any other.
//! A second round looks inside the tables the first made, up to
//! [`UNPICK_ROUNDS`].
//!
//! Before proposing, a table of one row holding one long list, map or
//! struct of records is an envelope: it is replaced under its own name by those
//! elements as rows, with the rest of the table folded onto every row as one
//! struct column, [`HEADER_COLUMN`].
//!
//! The whole rewrite is one transaction: when any step fails, `src` is put back
//! as it was. Every table it makes is recorded as a [`DerivedTable`] whose SQL
//! reads the explorer's own tables only, so it runs against the file alone.

use std::collections::{BTreeMap, BTreeSet};

mod envelope;
mod leaves;

use envelope::{envelope, envelope_decisions, envelope_paths};
use leaves::type_leaves;

use crate::evidence::{
    list_columns, DerivedShape, EvidenceError, KnownPointer, Numbering, Session, SESSION_PREFIX,
};
use crate::finetype_ext::{nested_support, TypingSource};
use crate::nested_evidence::{
    measure_nested, table_keys, write_nested, NestedColumnEvidence, Shape, TableKey,
};
use crate::nested_key::KeptAs;
use crate::nested_type::{parse_type, NestedType};
use crate::relate::{quote, ColumnRef};
use crate::unpick::{
    item_column_for, propose, Action, Decision, ExtractKind, Extraction, SimplifyKind, PARENT_ROW,
    POSITION, SOURCE_COLUMN,
};
use crate::unpick_sql::{
    extraction_sql, numbered_sql, parent_sql, repack_duplicates_sql, repack_extras_sql,
    repack_keys_sql, rowid_numbered_sql, simplify_expr, RowNumbering, Template,
};

/// How many times [`apply`] measures and rewrites: the first round over every
/// table, each later one over the tables the one before made.
pub const UNPICK_ROUNDS: usize = 2;
/// The rows an envelope has: one. A table of a few rows holding long lists
/// is a small parent (three teams of twenty players), not an envelope.
pub const ENVELOPE_MAX_ROWS: i64 = 1;
/// How many times as many elements as its table has rows an envelope's path
/// must hold.
pub const ENVELOPE_MIN_RATIO: i64 = 20;
/// The column an envelope's other columns fold into.
pub const HEADER_COLUMN: &str = "header";
/// The most non-null values of a nested text leaf the floor types it from.
pub const LEAF_SAMPLE: usize = 1000;
/// The most text leaves typed in one table; the rest are left untyped.
pub const NESTED_LEAVES_MAX: usize = 200;

/// Each nested column's text leaf labels, by `(table, column)` then leaf
/// path; see [`UnpickRun::nested_types`].
pub type NestedTypes = BTreeMap<(String, String), BTreeMap<String, String>>;

/// A table unpicking made or rewrote.
#[derive(Debug, Clone, PartialEq)]
pub struct DerivedTable {
    pub name: String,
    /// What it was extracted as; `None` for a rewritten parent of the
    /// explorer's.
    pub extraction: Option<Extraction>,
    /// Its query over the explorer's own tables only, earlier derived tables
    /// inlined. A child of a table with no key reads that table numbered
    /// inline, as its parent's query does. A keyless table of the attached
    /// file is numbered by its `rowid`, so the query gives the session's rows
    /// exactly, on every run, while the file's table is not rewritten. Any
    /// other keyless parent (a view, or a table unpicking made) is numbered
    /// by `row_number()`: the session held one such numbering, and the query
    /// numbers afresh, so the two agree only when the source's row order is
    /// stable from one read to the next.
    pub sql: Template,
    /// How `sql` numbers a keyless parent's rows as [`PARENT_ROW`], its own
    /// or an inlined table's; `None` when it numbers none. Set where the
    /// numbering is chosen; afresh wins when the query holds both.
    pub numbering: Option<RowNumbering>,
}

/// What [`apply`] decided and made.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UnpickRun {
    /// Every nested path's decision, every round, sorted by table and path.
    pub decisions: Vec<Decision>,
    /// Rewritten parents and new tables, sorted by name.
    pub derived: Vec<DerivedTable>,
    /// For each kept or neatened column still nested, by `(table, column)`:
    /// each text leaf's path (`city`, `[*]`, `[*].sku`, a map's `[*].key`)
    /// and the label the floor gives it. A leaf with no label is left out.
    pub nested_types: NestedTypes,
    /// How nested leaves were typed: always `floor` in this build, since no
    /// data package names a nested leaf's label and the pinned FineType
    /// types none in place.
    pub typing: String,
    /// Why unpicking stopped short of the rounds it would have run: measuring
    /// or planning a round failed, or a round failed inside its transaction
    /// and was rolled back. What earlier rounds made stands, and the failed
    /// round's changes are kept nested with guard `failed`. Every caller that
    /// renders a run must print this when it is set.
    pub failed: Option<String>,
    /// Why the nested leaves were not typed, when they were not: the rewrite
    /// stands and `nested_types` is empty. Every caller that renders a run
    /// must print this when it is set.
    pub leaves_not_typed: Option<String>,
    /// Why `memory.nested_evidence` was not written, when it was not; the
    /// rewrite stands either way. Every caller that renders or summarises a
    /// run must print this when it is set ([`UnpickRun::warnings`]), so a
    /// missing record is never reported as success.
    pub evidence_not_written: Option<String>,
    /// Why unpicking was given up altogether, when it errored outright: the
    /// run then holds no decision, and the caller relates the tables as they
    /// landed ([`crate::roles::Attached::open`]). Every caller that renders a
    /// run must print this when it is set.
    pub abandoned: Option<String>,
}

impl UnpickRun {
    /// The SQL of the derived table `name`, each of the explorer's tables
    /// rendered by `relation`.
    pub fn sql_for(&self, name: &str, relation: &dyn Fn(&str) -> String) -> Option<String> {
        self.derived
            .iter()
            .find(|d| d.name == name)
            .map(|d| d.sql.render(relation))
    }

    /// Whether unpicking ran over the session: false when it was not asked to
    /// or found no nested column.
    pub fn ran(&self) -> bool {
        !self.typing.is_empty()
    }

    /// What went wrong in the run, as plain sentences, one per field set of
    /// [`UnpickRun::abandoned`], [`UnpickRun::failed`],
    /// [`UnpickRun::leaves_not_typed`] and [`UnpickRun::evidence_not_written`];
    /// empty when none is.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(why) = &self.abandoned {
            out.push(format!(
                "unpicking failed, so the tables are related as they landed: {why}"
            ));
        }
        if let Some(why) = &self.failed {
            out.push(format!(
                "unpicking stopped short, and what it would have changed stays nested: {why}"
            ));
        }
        if let Some(why) = &self.leaves_not_typed {
            out.push(format!(
                "the nested columns' text leaves were not typed: {why}"
            ));
        }
        if let Some(why) = &self.evidence_not_written {
            out.push(format!("the nested evidence was not recorded: {why}"));
        }
        out
    }
}

/// What the explorer has already decided.
#[derive(Debug, Clone, Default)]
pub struct UnpickOptions {
    /// `(table, column_path)` pairs never to extract.
    pub rejected: Vec<(String, String)>,
    /// A failure to plant, for testing how the surfaces that render a run
    /// report one; `None` in every real run.
    pub fault: Option<Fault>,
}

/// A failure [`apply`] plants when asked, so a test reaches the paths a real
/// failure takes without building a database that fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Planning the first round fails: the run stops short with
    /// [`UnpickRun::failed`] set and nothing rewritten.
    Stop,
    /// Planning the second round fails: the run stops short with
    /// [`UnpickRun::failed`] set and the first round's decisions standing.
    StopLater,
    /// [`apply`] returns an error.
    Fail,
}

impl Fault {
    /// The fault a test names by `stop`, `stop-later` or `fail`.
    pub fn parse(name: &str) -> Option<Fault> {
        match name {
            "stop" => Some(Fault::Stop),
            "stop-later" => Some(Fault::StopLater),
            "fail" => Some(Fault::Fail),
            _ => None,
        }
    }
}

/// Whether any column of the session's `src` is nested. A type that does not
/// parse counts as not nested.
pub fn has_nested(s: &Session) -> Result<bool, EvidenceError> {
    Ok(list_columns(s.conn(), "src")?
        .iter()
        .any(|c| parse_type(&c.duckdb_type).is_ok_and(|t| t.is_nested())))
}

/// Measure, propose and rewrite `src`, up to [`UNPICK_ROUNDS`] times (a second
/// round looks inside the tables the first created). A session with no nested
/// column is returned untouched with an empty run.
///
/// The evidence of every round is written to `memory.nested_evidence` once
/// the rewrite has succeeded; if that write fails, the run is still returned,
/// with the failure in [`UnpickRun::evidence_not_written`]. A session whose `src` is the attached file
/// (made by [`Session::attach`]) cannot be rewritten and is an error when it
/// has a nested column.
pub fn apply(s: &mut Session, opts: &UnpickOptions) -> Result<UnpickRun, EvidenceError> {
    if !has_nested(s)? {
        return Ok(UnpickRun::default());
    }
    // FineType's nested typing is probed outside the rewrite's transaction,
    // since a probe that does not bind would abort it. No release yet types
    // nested values, so the answer changes nothing in this build.
    if matches!(s.typing, TypingSource::Profiled { .. }) {
        let _types_in_place = nested_support(s.conn());
    }
    s.refuse_file()?;
    if opts.fault == Some(Fault::Fail) {
        return Err(EvidenceError::Session(
            "unpicking was made to fail, for a test".to_string(),
        ));
    }
    let (mut run, evidence) = rounds(s, opts)?;
    // Each round's rewrite has committed or been rolled back, so the run is
    // returned whatever happens to its record.
    if let Err(e) = write_nested(s, &evidence) {
        run.evidence_not_written = Some(e.to_string());
    }
    Ok(run)
}

/// What the rounds have made so far.
#[derive(Default, Clone)]
struct Made {
    run: UnpickRun,
    derived: BTreeMap<String, DerivedTable>,
    /// Each extracted table's key, after checking it on its rows.
    keys: BTreeMap<String, Vec<String>>,
    /// The envelopes with a header: what they folded stays one struct, so a
    /// later round does not look inside it.
    headers: BTreeSet<String>,
}

fn rounds(
    s: &mut Session,
    opts: &UnpickOptions,
) -> Result<(UnpickRun, Vec<NestedColumnEvidence>), EvidenceError> {
    let mut made = Made::default();
    let mut all = Vec::new();
    let mut scope: Option<BTreeSet<String>> = None;
    for round in 0..UNPICK_ROUNDS {
        if scope.as_ref().is_some_and(BTreeSet::is_empty) {
            break;
        }
        // Measuring and planning only read; one that fails stops the rounds
        // with what earlier rounds made, and says why.
        let planned =
            (|| -> Result<Option<(Vec<NestedColumnEvidence>, RoundPlan)>, EvidenceError> {
                let planted = match opts.fault {
                    Some(Fault::Stop) => round == 0,
                    Some(Fault::StopLater) => round > 0,
                    _ => false,
                };
                if planted {
                    return Err(EvidenceError::Session(
                        "planning was made to fail, for a test".to_string(),
                    ));
                }
                let keys = table_keys(s)?;
                let mut evidence = measure_nested(s, &keys, scope.as_ref())?;
                evidence.retain(|r| {
                    !made.headers.contains(&r.table)
                        || (r.column_path != HEADER_COLUMN
                            && !r.column_path.starts_with(&format!("{HEADER_COLUMN}.")))
                });
                if evidence.is_empty() {
                    return Ok(None);
                }
                let first = scope.is_none();
                let plan = plan_round(s, opts, &keys, &evidence, first, &made)?;
                Ok(Some((evidence, plan)))
            })();
        let (evidence, plan) = match planned {
            Ok(Some(planned)) => planned,
            Ok(None) => break,
            Err(e) => {
                made.run.failed = Some(e.to_string());
                break;
            }
        };
        all.extend(evidence);
        match run_round(s, plan, &mut made) {
            Some(created) => scope = Some(created),
            None => break,
        }
    }
    let mut run = made.run;
    run.derived = made.derived.into_values().collect();
    run.decisions
        .sort_by(|a, b| (&a.table, &a.column_path).cmp(&(&b.table, &b.column_path)));
    debug_assert!(
        run.decisions
            .windows(2)
            .all(|w| (&w[0].table, &w[0].column_path) != (&w[1].table, &w[1].column_path)),
        "a path decided twice"
    );
    // The rounds have committed, so a failure here is recorded, not returned.
    match type_leaves(s, &run.decisions, &all) {
        Ok(types) => run.nested_types = types,
        Err(e) => run.leaves_not_typed = Some(e.to_string()),
    }
    // No package carries a nested leaf's label, and the pinned FineType
    // types none, so every leaf label is the floor's.
    run.typing = "floor".to_string();
    all.sort_by(|a, b| (&a.table, &a.column_path).cmp(&(&b.table, &b.column_path)));
    Ok((run, all))
}

/// One table's columns and their types, by table, in column order.
type Columns = BTreeMap<String, Vec<(String, NestedType)>>;

/// A type that cannot be parsed (nested deeper than
/// [`crate::nested_type::MAX_TYPE_DEPTH`]) is a plain value here, as in
/// [`has_nested`] and [`measure_nested`]: not nested, carried through as it is.
pub(super) fn table_columns(s: &Session) -> Result<Columns, EvidenceError> {
    let mut out: Columns = BTreeMap::new();
    for c in list_columns(s.conn(), "src")? {
        let ty = parse_type(&c.duckdb_type)
            .unwrap_or_else(|_| NestedType::Scalar(c.duckdb_type.clone()));
        out.entry(c.table).or_default().push((c.column, ty));
    }
    Ok(out)
}

/// One proposed table, ready to make.
struct Planned {
    x: Extraction,
    sql: Template,
    /// The decisions that share it.
    decisions: Vec<usize>,
}

/// One rewritten parent.
struct Rewrite {
    sql: Template,
    numbered: Option<Template>,
    /// Whether `numbered` reads the file table's rowid.
    by_rowid: bool,
}

/// One round's decisions and every rewrite that goes ahead, each already
/// known to bind.
struct RoundPlan {
    decisions: Vec<Decision>,
    /// Where `propose`'s decisions start; the envelopes' come first.
    first: usize,
    envelopes: BTreeMap<String, Template>,
    parents: BTreeMap<String, Rewrite>,
    planned: Vec<Planned>,
    /// The envelopes with a header.
    headers: BTreeSet<String>,
    shapes: BTreeMap<(String, String), Shape>,
}

/// Decide one round's tables and plan their rewrite, reading only: every
/// statement the rewrite will run is bound here, each repack's keys and each
/// proposed table's key read here, against the relations as they stand, so a
/// table whose rewrite cannot be built, bound or read is kept nested (guard
/// `failed`) and the transaction runs only statements known to bind.
fn plan_round(
    s: &Session,
    opts: &UnpickOptions,
    keys: &[TableKey],
    evidence: &[NestedColumnEvidence],
    first_round: bool,
    made: &Made,
) -> Result<RoundPlan, EvidenceError> {
    plan_round_with(s, opts, keys, evidence, first_round, made, &|_| {})
}

/// [`plan_round`], with `adjust` given the proposed tables once they bind and
/// before their keys are read: a test's way to plant a statement that binds
/// but fails when run.
fn plan_round_with(
    s: &Session,
    opts: &UnpickOptions,
    keys: &[TableKey],
    evidence: &[NestedColumnEvidence],
    first_round: bool,
    made: &Made,
    adjust: &dyn Fn(&mut Vec<Planned>),
) -> Result<RoundPlan, EvidenceError> {
    let columns = table_columns(s)?;
    let mut taken: BTreeSet<String> = columns.keys().map(|t| t.to_lowercase()).collect();
    let rejected: BTreeSet<(&str, &str)> = opts
        .rejected
        .iter()
        .map(|(t, p)| (t.as_str(), p.as_str()))
        .collect();

    // Envelopes replace their whole table, so nothing else of it is proposed.
    // Only the explorer's own tables are envelopes, so only in the first
    // round: a table unpicking made with one row is a child like any other.
    let mut decisions = Vec::new();
    let mut envelopes: BTreeMap<String, Template> = BTreeMap::new();
    let mut headers = BTreeSet::new();
    let mut unwrapped_failed: BTreeMap<(String, String), String> = BTreeMap::new();
    let found = match first_round {
        true => envelope_paths(evidence, &rejected),
        false => Vec::new(),
    };
    for (table, row) in found {
        if s.is_derived(&table) {
            continue;
        }
        let Some(cols) = columns.get(&table) else {
            continue;
        };
        let Ok(unwrapped) = envelope(&table, cols, row) else {
            continue;
        };
        let envelope::Unwrapped {
            sql,
            x,
            header,
            empty_keys,
        } = unwrapped;
        // An envelope that does not bind is none: the table is decided as
        // any other, and the decision for its path says why.
        if let Err(e) = binds(s, &sql, &|_| None) {
            let first = e.lines().next().unwrap_or(&e).to_string();
            unwrapped_failed.insert((table, row.column_path.clone()), first);
            continue;
        }
        // A key whose list is empty gives no row, so the decision names it.
        let empty = match &empty_keys {
            Some(q) => match read_texts(s, &table, q) {
                Ok(keys) => keys,
                Err(e) => {
                    unwrapped_failed.insert((table, row.column_path.clone()), e.to_string());
                    continue;
                }
            },
            None => Vec::new(),
        };
        decisions.extend(envelope_decisions(&table, row, x, header, &empty, evidence));
        if header {
            headers.insert(table.clone());
        }
        envelopes.insert(table, sql);
    }
    let rest: Vec<NestedColumnEvidence> = evidence
        .iter()
        .filter(|r| !envelopes.contains_key(&r.table))
        .cloned()
        .collect();
    // A table unpicking made is keyed by the key checked on its rows, not by
    // a column that happens to be unique in it.
    let keys: Vec<TableKey> = keys
        .iter()
        .filter(|k| {
            made.keys
                .get(&k.table)
                .is_none_or(|key| key.as_slice() == std::slice::from_ref(&k.column))
        })
        .cloned()
        .collect();
    let first = decisions.len();
    decisions.extend(propose(&rest, &keys, &opts.rejected));
    for d in decisions.iter_mut().skip(first) {
        if let Some(e) = unwrapped_failed.get(&(d.table.clone(), d.column_path.clone())) {
            d.evidence.push(format!(
                "not unwrapped as an envelope: its rewrite failed ({e})"
            ));
        }
    }

    let types: BTreeMap<(String, String), NestedType> = evidence
        .iter()
        .filter_map(|r| {
            let ty = parse_type(&r.duckdb_type).ok()?;
            Some(((r.table.clone(), r.column_path.clone()), ty))
        })
        .collect();
    let shapes: BTreeMap<(&str, &str), Shape> = evidence
        .iter()
        .map(|r| ((r.table.as_str(), r.column_path.as_str()), r.shape))
        .collect();

    // Each proposed table: pointed at its parent's checked key when the
    // parent is one unpicking made, named so it hides no table, and its SQL
    // built. One whose SQL cannot be built is kept nested. A table is the
    // paths it unpicks, so two that want one name (`depends_on.cask` and
    // `conflicts_with.cask`) stay two tables, the second named by
    // `free_name`.
    let mut groups: BTreeMap<(String, String, Vec<String>), Vec<usize>> = BTreeMap::new();
    for (i, d) in decisions.iter().enumerate().skip(first) {
        if let Some(x) = d
            .extraction
            .as_ref()
            .filter(|_| d.action == Action::ExtractTable)
        {
            groups
                .entry((x.parent.clone(), x.name.clone(), x.paths.clone()))
                .or_default()
                .push(i);
        }
    }
    let mut planned: Vec<Planned> = Vec::new();
    for ((_, wanted, _), ids) in groups {
        let mut x = decisions[ids[0]]
            .extraction
            .clone()
            .expect("grouped by its extraction");
        let mut renamed = Vec::new();
        if let Some(key) = made.keys.get(&x.parent).filter(|k| k.len() > 1) {
            if x.parent_key.is_empty() {
                renamed = point_at_made_key(&mut x, key);
            }
        }
        for &j in &ids {
            for (from, to) in &renamed {
                decisions[j].evidence.push(format!(
                    "{from} is named {to} here, since the parent's key has a column {from}"
                ));
            }
        }
        x.name = free_name(&wanted, &taken);
        let path_types: BTreeMap<String, NestedType> = x
            .paths
            .iter()
            .filter_map(|p| {
                let ty = types.get(&(x.parent.clone(), p.clone()))?;
                Some((p.clone(), ty.clone()))
            })
            .collect();
        let sql = match extraction_sql(&x, &path_types) {
            Ok(sql) => sql,
            Err(e) => {
                for j in ids {
                    let shape = shape_of(&shapes, &decisions[j]);
                    keep(
                        &mut decisions[j],
                        shape,
                        format!("keep nested: its table cannot be built ({e})"),
                    );
                }
                continue;
            }
        };
        taken.insert(x.name.to_lowercase());
        if x.name != wanted {
            for &j in &ids {
                let d = &mut decisions[j];
                if let Some(lead) = d.evidence.first_mut() {
                    *lead = lead.replacen(
                        &format!("extract {wanted} as"),
                        &format!("extract {} as", x.name),
                        1,
                    );
                }
                d.evidence.push(format!(
                    "named {}, since a table named {wanted} already exists",
                    x.name
                ));
            }
        }
        planned.push(Planned {
            x,
            sql,
            decisions: ids,
        });
    }

    // Each proposed table's SQL bound before anything moves; one that does
    // not bind is kept nested, its parent untouched by it.
    let numbered_for = |table: &str| -> Option<Template> {
        let cols = columns.get(table)?;
        numbered_sql(table, cols).ok()
    };
    planned.retain(|p| {
        let keyless = p.x.parent_key.is_empty();
        let inline = |t: &str| {
            (keyless && t == p.x.parent)
                .then(|| numbered_for(t))
                .flatten()
        };
        match binds(s, &p.sql, &inline) {
            Ok(()) => true,
            Err(e) => {
                for &j in &p.decisions {
                    let shape = shape_of(&shapes, &decisions[j]);
                    fail(&mut decisions[j], shape, &e);
                }
                false
            }
        }
    });

    adjust(&mut planned);

    // Each proposed table's key checked on its rows, read as its query over
    // the relations as they stand (a keyless parent numbered inline: the
    // numbering differs from the one the rewrite holds, and a key's
    // uniqueness does not). Binding does not catch every error, so one that
    // fails when run is kept nested, and before its parent's rewrite is
    // built, so the parent keeps the column.
    planned.retain_mut(|p| {
        let keyless = p.x.parent_key.is_empty();
        let inline = |t: &str| {
            (keyless && t == p.x.parent)
                .then(|| numbered_for(t))
                .flatten()
        };
        let relation = format!(
            "({})",
            p.sql
                .inline(&inline)
                .render(&|t| format!("{SESSION_PREFIX}{}", quote(t)))
        );
        match settle_key(s, &relation, &mut p.x) {
            Ok(why) => {
                for &j in &p.decisions {
                    if let Some(why) = &why {
                        decisions[j].evidence.push(why.clone());
                    }
                    decisions[j].extraction = Some(p.x.clone());
                }
                true
            }
            Err(e) => {
                for &j in &p.decisions {
                    let shape = shape_of(&shapes, &decisions[j]);
                    fail(&mut decisions[j], shape, &e.to_string());
                }
                false
            }
        }
    });

    // Neatenings: their keys read, and each checked to build.
    let mut repack: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();
    for d in decisions.iter_mut().skip(first) {
        let Some(kind) = d.simplify.filter(|_| d.action == Action::SimplifyOrRepack) else {
            continue;
        };
        let Some(ty) = types.get(&(d.table.clone(), d.column_path.clone())) else {
            continue;
        };
        let path: Vec<String> = d.column_path.split('.').map(str::to_string).collect();
        // The proposer saw repeated keys on the element sample only; a repack
        // keeps a key's first value, so a repeat in any of the session's rows
        // keeps the list as it is.
        if matches!(kind, SimplifyKind::RepackStruct | SimplifyKind::RepackMap) {
            if let Ok(sql) = repack_duplicates_sql(&d.table, &path, ty) {
                match count_rows(s, &d.table, &sql) {
                    Ok(0) => {}
                    Ok(n) => {
                        let shape = shape_of(&shapes, d);
                        let rows = if n == 1 {
                            "1 row".to_string()
                        } else {
                            format!("{n} rows")
                        };
                        keep(
                            d,
                            shape,
                            format!(
                                "keep nested: a key repeats within the list on {rows}, so repacking would lose values"
                            ),
                        );
                        continue;
                    }
                    Err(e) => {
                        let shape = shape_of(&shapes, d);
                        fail(d, shape, &e.to_string());
                        continue;
                    }
                }
            }
            // Likewise a field beyond the key and the value, which a repack
            // drops: the proposer saw it filled on the element sample only.
            if let Ok(Some((sql, extras))) = repack_extras_sql(&d.table, &path, ty) {
                match filled_extras(s, &d.table, &sql, &extras) {
                    Ok(filled) if filled.is_empty() => {}
                    Ok(filled) => {
                        let shape = shape_of(&shapes, d);
                        keep(d, shape, extras_sentence(&filled));
                        continue;
                    }
                    Err(e) => {
                        let shape = shape_of(&shapes, d);
                        fail(d, shape, &e.to_string());
                        continue;
                    }
                }
            }
        }
        let mut keys = Vec::new();
        if kind == SimplifyKind::RepackStruct {
            if let Ok(sql) = repack_keys_sql(&d.table, &path, ty) {
                match repack_keys(s, &d.table, &sql) {
                    Ok(read) => keys = read,
                    Err(e) => {
                        let shape = shape_of(&shapes, d);
                        fail(d, shape, &e.to_string());
                        continue;
                    }
                }
            }
        }
        if let Err(e) = simplify_expr(&path, ty, kind, &keys) {
            let shape = shape_of(&shapes, d);
            keep(
                d,
                shape,
                format!("keep nested: it cannot be neatened ({e})"),
            );
            continue;
        }
        repack
            .entry(d.table.clone())
            .or_default()
            .insert(d.column_path.clone(), keys);
    }

    // Each parent losing or neatening a column, rebuilt.
    let mut parents: BTreeMap<String, Rewrite> = BTreeMap::new();
    let touched: BTreeSet<String> = decisions[first..]
        .iter()
        .filter(|d| d.action != Action::KeepNested)
        .map(|d| d.table.clone())
        .collect();
    for table in touched {
        let Some(cols) = columns.get(&table) else {
            continue;
        };
        let keyless = planned
            .iter()
            .any(|p| p.x.parent == table && p.x.parent_key.is_empty());
        let by_rowid = s.numbers_by_rowid(&table);
        let mine: Vec<Decision> = decisions[first..]
            .iter()
            .filter(|d| d.table == table)
            .cloned()
            .collect();
        let none = BTreeMap::new();
        let built = (|| -> Result<(Template, Option<Template>), String> {
            let numbered = match (keyless, by_rowid) {
                (false, _) => None,
                (true, true) => Some(rowid_numbered_sql(&table, cols)?),
                (true, false) => Some(numbered_sql(&table, cols)?),
            };
            let sql = parent_sql(
                &table,
                cols,
                &mine,
                keyless,
                repack.get(&table).unwrap_or(&none),
            )?;
            let check = match keyless {
                true => Some(numbered_sql(&table, cols)?),
                false => None,
            };
            binds(s, &sql, &|_| check.clone())?;
            Ok((sql, numbered))
        })();
        let (sql, numbered) = match built {
            Ok(built) => built,
            Err(e) => {
                // The table stays as it is: every change to it, and every
                // table proposed from it, is kept nested.
                for d in decisions.iter_mut().skip(first) {
                    if d.table == table && d.action != Action::KeepNested {
                        let shape = shape_of(&shapes, d);
                        fail(d, shape, &e);
                    }
                }
                planned.retain(|p| p.x.parent != table);
                continue;
            }
        };
        parents.insert(
            table,
            Rewrite {
                sql,
                numbered,
                by_rowid,
            },
        );
    }

    let shapes = shapes
        .iter()
        .map(|((t, c), sh)| ((t.to_string(), c.to_string()), *sh))
        .collect();
    Ok(RoundPlan {
        decisions,
        first,
        envelopes,
        parents,
        planned,
        headers,
        shapes,
    })
}

/// Run one round's planned rewrite, inside the caller's transaction: every
/// relation moved aside first, then the views made. Returns the names of the
/// tables it made or replaced, for the next round to look inside.
fn execute_round(
    s: &mut Session,
    plan: &RoundPlan,
    made: &mut Made,
) -> Result<BTreeSet<String>, EvidenceError> {
    let RoundPlan {
        decisions,
        first,
        envelopes,
        parents,
        planned,
        ..
    } = plan;
    let first = *first;
    for (table, r) in parents {
        let numbering = r.numbered.as_ref().map(|t| match r.by_rowid {
            true => Numbering::Rowid,
            false => Numbering::Held(t),
        });
        s.move_to_base(table, numbering)?;
    }
    for table in envelopes.keys() {
        s.move_to_base(table, None)?;
    }
    // Each relation as the explorer's own tables give it, for the records.
    let at_start: BTreeMap<String, Template> = made
        .derived
        .iter()
        .map(|(n, d)| (n.clone(), d.sql.clone()))
        .collect();
    let numbering: BTreeMap<String, Template> = parents
        .iter()
        .filter_map(|(t, r)| Some((t.clone(), r.numbered.clone()?)))
        .collect();
    // How each relation a query may read numbers rows: a parent numbered
    // this round as its rewrite chose, else as an earlier round recorded.
    let numbered_as: BTreeMap<String, RowNumbering> = made
        .derived
        .iter()
        .filter_map(|(n, d)| Some((n.clone(), d.numbering?)))
        .chain(
            parents
                .iter()
                .filter(|(_, r)| r.numbered.is_some())
                .map(|(t, r)| {
                    let n = match r.by_rowid {
                        true => RowNumbering::Rowid,
                        false => RowNumbering::Afresh,
                    };
                    (t.clone(), n)
                }),
        )
        .collect();
    let numbering_of = |sql: &Template| -> Option<RowNumbering> {
        sql.tables()
            .iter()
            .filter_map(|t| numbered_as.get(t).copied())
            .max()
    };
    let explorer_terms = |sql: &Template| -> Template {
        sql.inline(&|t| {
            let earlier = at_start.get(t).cloned();
            match numbering.get(t) {
                Some(n) => Some(match &earlier {
                    Some(e) => n.inline(&|_| Some(e.clone())),
                    None => n.clone(),
                }),
                None => earlier,
            }
        })
    };
    let mut created = BTreeSet::new();
    for (table, sql) in envelopes {
        s.define_derived(table, sql)?;
        let x = decisions[..first]
            .iter()
            .find(|d| &d.table == table && d.action == Action::ExtractTable)
            .and_then(|d| d.extraction.clone());
        made.derived.insert(
            table.clone(),
            DerivedTable {
                name: table.clone(),
                extraction: x,
                sql: explorer_terms(sql),
                numbering: numbering_of(sql),
            },
        );
        created.insert(table.clone());
    }
    for (table, r) in parents {
        s.define_derived(table, &r.sql)?;
        let extraction = made.derived.get(table).and_then(|d| d.extraction.clone());
        made.derived.insert(
            table.clone(),
            DerivedTable {
                name: table.clone(),
                extraction,
                sql: explorer_terms(&r.sql),
                numbering: numbering_of(&r.sql),
            },
        );
    }
    for p in planned {
        s.define_derived(&p.x.name, &p.sql)?;
        made.keys.insert(p.x.name.clone(), p.x.key.clone());
        let built: BTreeSet<String> = table_columns(s)?
            .remove(&p.x.name)
            .unwrap_or_default()
            .into_iter()
            .map(|(c, _)| c)
            .collect();
        s.record_shape(&p.x.name, shape(&p.x, &built));
        made.derived.insert(
            p.x.name.clone(),
            DerivedTable {
                name: p.x.name.clone(),
                extraction: Some(p.x.clone()),
                sql: explorer_terms(&p.sql),
                numbering: numbering_of(&p.sql),
            },
        );
        created.insert(p.x.name.clone());
    }
    Ok(created)
}

/// Run `plan` in one transaction. When it fails inside DuckDB all the same,
/// the round is rolled back, every change it planned is kept nested with
/// guard `failed`, and `None` says the rounds stop; the session and `made`
/// stand as before the round.
fn run_round(s: &mut Session, plan: RoundPlan, made: &mut Made) -> Option<BTreeSet<String>> {
    let before = made.clone();
    match s.rewrite(|s| execute_round(s, &plan, made)) {
        Ok(created) => {
            made.headers.extend(plan.headers);
            made.run.decisions.extend(plan.decisions);
            Some(created)
        }
        Err(e) => {
            *made = before;
            let mut decisions = plan.decisions;
            let error = e.to_string();
            made.run.failed = Some(format!(
                "a round was rolled back: {}",
                error.lines().next().unwrap_or(&error)
            ));
            for d in &mut decisions {
                if d.action != Action::KeepNested {
                    let shape = plan
                        .shapes
                        .get(&(d.table.clone(), d.column_path.clone()))
                        .copied()
                        .unwrap_or(Shape::Struct);
                    fail(d, shape, &error);
                }
            }
            made.run.decisions.extend(decisions);
            None
        }
    }
}

/// What `x`, built with the columns `built`, hands on: its checked key, and
/// each pointer it measured whose column the table holds: to its parent's
/// key, or to its [`PARENT_ROW`] when the parent has none, and to each
/// target.
fn shape(x: &Extraction, built: &BTreeSet<String>) -> DerivedShape {
    let column = |table: &str, column: &str| ColumnRef {
        table: table.to_string(),
        column: column.to_string(),
    };
    let mut pointers: Vec<KnownPointer> = Vec::new();
    // A keyless parent's children point by its row number, which its
    // rewritten view carries under the same name.
    let parent_key = match x.parent_key.is_empty() {
        true => vec![PARENT_ROW.to_string()],
        false => x.parent_key.clone(),
    };
    for (child, key) in x.pointer_columns().iter().zip(&parent_key) {
        pointers.push(KnownPointer {
            child: column(&x.name, child),
            parent: column(&x.parent, key),
            to_parent: true,
        });
    }
    for t in &x.targets {
        pointers.push(KnownPointer {
            child: column(&x.name, &t.column),
            parent: column(&t.table, &t.key),
            to_parent: false,
        });
    }
    pointers.retain(|p| built.contains(&p.child.column));
    pointers.sort();
    pointers.dedup();
    DerivedShape {
        key: x.key.clone(),
        pointers,
    }
}

/// Point `x`, whose parent unpicking made with the checked key `key` of
/// several columns, at that key: each column keeps its own name, and the
/// element's place takes the next free name, as does any column `x` adds
/// that would share a key column's name. Returns each such rename.
fn point_at_made_key(x: &mut Extraction, key: &[String]) -> Vec<(String, String)> {
    let before = x.pointer_columns();
    x.parent_key = key.to_vec();
    x.pointers = key.to_vec();
    let position = x.position_column();
    // A column the table adds or an item column, named against the old
    // pointers, may now be a pointer's name (a map's `key` in a table keyed
    // by `key`). Rename it once here, so the key, the targets, the item
    // column and the SQL all name the column the table really has.
    let taken = |name: &str| {
        key.iter().any(|k| k.eq_ignore_ascii_case(name)) || position.eq_ignore_ascii_case(name)
    };
    let free = |wanted: &str| -> String {
        (2..)
            .map(|n| format!("{wanted}_{n}"))
            .find(|n| !taken(n))
            .expect("an unbounded range holds a free name")
    };
    let mut renames: Vec<(String, String)> = Vec::new();
    if let Some(item) = x.item_column.clone().filter(|i| taken(i)) {
        let to = free(&item);
        x.item_column = Some(to.clone());
        renames.push((item, to));
    }
    if x.kind == ExtractKind::CombinedSiblings {
        let source = x
            .source_column
            .clone()
            .unwrap_or_else(|| SOURCE_COLUMN.to_string());
        if taken(&source) {
            let to = free(&source);
            x.source_column = Some(to.clone());
            renames.push((source, to));
        }
    }
    if x.kind == ExtractKind::ZippedArrays {
        for path in &x.paths {
            let (old, new) = (
                item_column_for(path, &before),
                item_column_for(path, &x.pointer_columns()),
            );
            if old != new {
                renames.push((old, new));
            }
        }
    }
    for (from, to) in &renames {
        for t in &mut x.targets {
            if t.column.eq_ignore_ascii_case(from) {
                t.column = to.clone();
            }
        }
    }
    let renamed = |c: &String| -> String {
        renames
            .iter()
            .find(|(from, _)| from.eq_ignore_ascii_case(c))
            .map_or_else(|| c.clone(), |(_, to)| to.clone())
    };
    x.key = x
        .key
        .iter()
        .flat_map(|c| {
            if c == PARENT_ROW {
                key.to_vec()
            } else if c == POSITION {
                vec![position.clone()]
            } else {
                vec![renamed(c)]
            }
        })
        .collect();
    renames
}

/// `wanted`, or the first of `wanted_2`, `wanted_3` and so on that `taken`
/// does not hold, case ignored.
fn free_name(wanted: &str, taken: &BTreeSet<String>) -> String {
    if !taken.contains(&wanted.to_lowercase()) {
        return wanted.to_string();
    }
    (2..)
        .map(|n| format!("{wanted}_{n}"))
        .find(|n| !taken.contains(&n.to_lowercase()))
        .expect("an unbounded range holds a free name")
}

fn shape_of(shapes: &BTreeMap<(&str, &str), Shape>, d: &Decision) -> Shape {
    shapes
        .get(&(d.table.as_str(), d.column_path.as_str()))
        .copied()
        .unwrap_or(Shape::Struct)
}

/// Keep `d` nested because its rewrite failed with `error`, saying so.
fn fail(d: &mut Decision, shape: Shape, error: &str) {
    let first = error.lines().next().unwrap_or(error);
    keep(
        d,
        shape,
        format!("keep nested: its rewrite failed ({first})"),
    );
    d.guard = Some(FAILED);
}

/// The guard on a decision whose rewrite failed.
pub const FAILED: &str = "failed";

/// Whether `sql` binds over the session's relations as they are now, each
/// name rendered as `inline` gives (a subquery), else as the `src` relation
/// of that name; nothing is read. The error's text when it does not.
fn binds(
    s: &Session,
    sql: &Template,
    inline: &dyn Fn(&str) -> Option<Template>,
) -> Result<(), String> {
    let sql = sql.inline(inline);
    let text = sql.render(&|t| format!("{SESSION_PREFIX}{}", quote(t)));
    s.conn()
        .prepare(&format!("SELECT * FROM ({text}) LIMIT 0"))
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn keep(d: &mut Decision, shape: Shape, why: String) {
    d.action = Action::KeepNested;
    d.extraction = None;
    d.simplify = None;
    d.kept_as = Some(kept_as(shape));
    d.evidence.insert(0, why);
}

pub(super) fn kept_as(shape: Shape) -> KeptAs {
    match shape {
        Shape::Struct | Shape::TextStruct => KeptAs::Struct,
        Shape::ListScalar
        | Shape::ListStruct
        | Shape::ListMap
        | Shape::ListJson
        | Shape::ListList => KeptAs::List,
        Shape::Map => KeptAs::Map,
        Shape::Json | Shape::Variant | Shape::Union => KeptAs::Variant,
    }
}

/// The keys a repack makes fields of, read from the table's full data in a
/// sampled session, so a key the sample missed still has its field.
fn repack_keys(s: &Session, table: &str, sql: &Template) -> Result<Vec<String>, EvidenceError> {
    let relation = match s.sampled().and(s.full_relation(table)) {
        Some(full) => full.to_string(),
        None => format!("{SESSION_PREFIX}{}", quote(table)),
    };
    let mut stmt = s.conn().prepare(&sql.render(&|_| relation.clone()))?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<duckdb::Result<_>>()?)
}

/// The text column `sql` gives over the session's `table`, in order.
fn read_texts(s: &Session, table: &str, sql: &Template) -> Result<Vec<String>, EvidenceError> {
    let relation = format!("{SESSION_PREFIX}{}", quote(table));
    let mut stmt = s.conn().prepare(&sql.render(&|_| relation.clone()))?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<duckdb::Result<_>>()?)
}

/// The one count `sql` gives over every row of the session's `table`.
/// The extra fields of a key-value list that some row of the session fills,
/// each with how many rows fill it, from [`repack_extras_sql`]'s query.
fn filled_extras(
    s: &Session,
    table: &str,
    sql: &Template,
    extras: &[String],
) -> Result<Vec<(String, i64)>, EvidenceError> {
    let relation = format!("{SESSION_PREFIX}{}", quote(table));
    let counts: Vec<i64> = s
        .conn()
        .query_row(&sql.render(&|_| relation.clone()), [], |r| {
            (0..extras.len()).map(|i| r.get(i)).collect()
        })?;
    Ok(extras
        .iter()
        .cloned()
        .zip(counts)
        .filter(|(_, n)| *n > 0)
        .collect())
}

/// The sentence keeping a key-value list whose extra fields are filled.
fn extras_sentence(filled: &[(String, i64)]) -> String {
    format!(
        "keep nested: beyond the key and the value, {}, which repacking would drop",
        filled_text(filled)
    )
}

/// `lang is filled on 3 rows, type on 1 row`.
pub(crate) fn filled_text(filled: &[(String, i64)]) -> String {
    filled
        .iter()
        .enumerate()
        .map(|(i, (f, n))| {
            let rows = if *n == 1 {
                "1 row".to_string()
            } else {
                format!("{n} rows")
            };
            if i == 0 {
                format!("{f} is filled on {rows}")
            } else {
                format!("{f} on {rows}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn count_rows(s: &Session, table: &str, sql: &Template) -> Result<i64, EvidenceError> {
    let relation = format!("{SESSION_PREFIX}{}", quote(table));
    Ok(s.conn()
        .query_row(&sql.render(&|_| relation.clone()), [], |r| r.get(0))?)
}

/// Check the proposed key on the made table's rows. When it is empty in a
/// row or repeats, the table is keyed by its pointers and its position when
/// it has one and that holds, else by nothing; the sentence saying so is
/// returned.
fn settle_key(
    s: &Session,
    relation: &str,
    x: &mut Extraction,
) -> Result<Option<String>, EvidenceError> {
    if key_holds(s, relation, &x.key)? {
        return Ok(None);
    }
    let proposed = x.key.join(", ");
    let has_position = match x.kind {
        ExtractKind::ListOfRecords | ExtractKind::SubtypeArray | ExtractKind::ZippedArrays => true,
        ExtractKind::CombinedSiblings => x.item_column.is_none(),
        _ => false,
    };
    let mut fallback = x.pointer_columns();
    fallback.push(x.position_column());
    if has_position && fallback != x.key && key_holds(s, relation, &fallback)? {
        let why = format!(
            "the proposed key ({proposed}) did not hold on its rows, so it is keyed by ({})",
            fallback.join(", ")
        );
        x.key = fallback;
        return Ok(Some(why));
    }
    x.key = Vec::new();
    Ok(Some(format!(
        "the proposed key ({proposed}) did not hold on its rows, so it has no key"
    )))
}

/// Whether `key` is filled and unique on every row of `relation` (a
/// subquery). An empty key holds nothing and is not checked.
fn key_holds(s: &Session, relation: &str, key: &[String]) -> Result<bool, EvidenceError> {
    if key.is_empty() {
        return Ok(true);
    }
    let cols: Vec<String> = key.iter().map(|k| quote(k)).collect();
    let filled = cols
        .iter()
        .map(|c| format!("{c} IS NOT NULL"))
        .collect::<Vec<_>>()
        .join(" AND ");
    let (rows, distinct, full): (i64, i64, i64) = s.conn().query_row(
        &format!(
            "SELECT count(*), count(DISTINCT ({})), count(*) FILTER (WHERE {filled}) \
             FROM {relation} AS {}",
            cols.join(", "),
            quote("dovetail_rows")
        ),
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    Ok(distinct == rows && full == rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_warns_of_each_thing_that_went_wrong() {
        assert!(UnpickRun::default().warnings().is_empty());
        let run = UnpickRun {
            failed: Some("a round was rolled back: boom".into()),
            leaves_not_typed: Some("no types".into()),
            evidence_not_written: Some("no room".into()),
            ..UnpickRun::default()
        };
        assert_eq!(
            run.warnings(),
            [
                "unpicking stopped short, and what it would have changed stays nested: \
                 a round was rolled back: boom",
                "the nested columns' text leaves were not typed: no types",
                "the nested evidence was not recorded: no room",
            ]
        );
    }

    fn rows_of(s: &Session, sql: &str) -> Vec<String> {
        let mut stmt = s.conn().prepare(sql).unwrap();
        let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    }

    #[test]
    fn a_failed_rewrite_puts_src_back() {
        use crate::finetype_ext::TypingRequest;
        let mut s = Session::from_sql(
            "CREATE TABLE t AS SELECT 'a' AS x, [1, 2] AS xs;",
            TypingRequest::Floor,
        )
        .unwrap();
        let failed: Result<(), EvidenceError> = s.rewrite(|s| {
            s.move_to_base("t", None)?;
            s.define_derived(
                "t",
                &Template {
                    text: "SELECT x FROM {{t}}".into(),
                },
            )?;
            s.define_derived(
                "t_xs",
                &Template {
                    text: "SELECT x, unnest(xs) AS v FROM {{t}}".into(),
                },
            )?;
            assert!(s.is_derived("t_xs"));
            Err(EvidenceError::Session("a later step failed".into()))
        });
        assert!(failed.is_err());
        assert!(!s.is_derived("t") && !s.is_derived("t_xs"));
        // The table is back, whole, and nothing made is left.
        assert_eq!(
            rows_of(
                &s,
                "SELECT table_name || ':' || table_type FROM information_schema.tables \
                 WHERE table_catalog = 'src' ORDER BY 1"
            ),
            ["t:BASE TABLE"]
        );
        assert_eq!(
            rows_of(&s, "SELECT x || CAST(xs AS VARCHAR) FROM src.main.t"),
            ["a[1, 2]"]
        );
        // And the session can still rewrite.
        s.rewrite(|s| {
            s.move_to_base("t", None)?;
            s.define_derived(
                "t",
                &Template {
                    text: "SELECT x FROM {{t}}".into(),
                },
            )
        })
        .unwrap();
        assert!(s.is_derived("t"));
        assert_eq!(rows_of(&s, "SELECT x FROM src.main.t"), ["a"]);
    }

    #[test]
    fn a_made_table_of_one_row_is_not_an_envelope() {
        use crate::finetype_ext::TypingRequest;
        // A table unpicking made, of one row holding a long list: as an
        // explorer's table it would be an envelope.
        let mut s = Session::from_sql(
            "CREATE TABLE base AS SELECT i AS id,
                 list_transform(range(40), lambda j: {'n': j, 'm': 'x' || j, 'k': j % 3}) AS items
             FROM range(2) r(i);",
            TypingRequest::Floor,
        )
        .unwrap();
        s.rewrite(|s| {
            s.define_derived(
                "made",
                &Template {
                    text: "SELECT * FROM {{base}} WHERE id = 0".into(),
                },
            )
        })
        .unwrap();
        // The explorer's own table stays as it is, so the made one reads it.
        let opts = UnpickOptions {
            rejected: vec![("base".into(), "items".into())],
            ..UnpickOptions::default()
        };
        let run = apply(&mut s, &opts).unwrap();
        assert!(
            run.decisions
                .iter()
                .filter_map(|d| d.extraction.as_ref())
                .all(|x| x.kind != ExtractKind::Envelope),
            "{:#?}",
            run.decisions
        );
        assert!(!rows_of(
            &s,
            "SELECT column_name FROM information_schema.columns \
             WHERE table_catalog = 'src' AND table_name = 'made'"
        )
        .contains(&HEADER_COLUMN.to_string()));
    }

    #[test]
    fn a_query_that_does_not_bind_fails_its_decision_and_reads_nothing() {
        use crate::finetype_ext::TypingRequest;
        let s = Session::from_sql(
            "CREATE TABLE t AS SELECT 1 AS a, [1, 2] AS xs;",
            TypingRequest::Floor,
        )
        .unwrap();
        let ok = Template {
            text: "SELECT a, unnest(xs) AS x FROM {{t}}".into(),
        };
        assert_eq!(binds(&s, &ok, &|_| None), Ok(()));
        let bad = Template {
            text: "SELECT nope FROM {{t}}".into(),
        };
        let e = binds(&s, &bad, &|_| None).unwrap_err();
        assert!(e.contains("nope"), "{e}");
        let mut d = Decision {
            table: "t".into(),
            column_path: "xs".into(),
            duckdb_type: "INTEGER[]".into(),
            action: Action::ExtractTable,
            extraction: None,
            simplify: None,
            kept_as: None,
            scores: crate::unpick::Scores {
                extract: 1.0,
                simplify: 0.0,
                keep: 0.0,
            },
            evidence: vec!["extract".into()],
            guard: None,
        };
        fail(&mut d, Shape::ListScalar, &format!("{e}\nsecond line"));
        assert_eq!(d.action, Action::KeepNested);
        assert_eq!(d.guard, Some(FAILED));
        assert!(!d.evidence[0].contains("second line"), "{:?}", d.evidence);
    }

    #[test]
    fn only_a_relation_the_session_derived_is_replaced() {
        use crate::finetype_ext::TypingRequest;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v.duckdb");
        duckdb::Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE t AS SELECT 1 AS a;")
            .unwrap();
        let mut s = Session::attach_unpicked(&path, TypingRequest::Floor).unwrap();
        let select = Template {
            text: "SELECT a FROM {{t}}".into(),
        };
        // `t` is a view, of the file's table, that the session did not derive.
        let refused = s.rewrite(|s| s.define_derived("t", &select)).unwrap_err();
        assert!(refused.to_string().contains("did not derive"), "{refused}");
        s.rewrite(|s| s.define_derived("u", &select)).unwrap();
        // Its own derived view it may replace.
        s.rewrite(|s| s.define_derived("u", &select)).unwrap();
        assert!(s.is_derived("u"));
    }

    #[test]
    fn an_envelope_that_does_not_bind_is_decided_as_any_other_table() {
        use crate::finetype_ext::TypingRequest;
        let mut s = Session::from_sql(
            "CREATE TABLE t AS SELECT 'v1' AS version,
                 list_transform(range(40), lambda i: {'id': i, 'name': 'n' || i, 'k': i % 3})
                     AS results;",
            TypingRequest::Floor,
        )
        .unwrap();
        let keys = table_keys(&s).unwrap();
        let mut evidence = measure_nested(&s, &keys, None).unwrap();
        // Evidence that names a field the column does not have: the
        // envelope's SQL cannot bind.
        for r in &mut evidence {
            if r.column_path == "results" {
                r.duckdb_type = "STRUCT(id BIGINT, nope VARCHAR)[]".into();
            }
        }
        let mut made = Made::default();
        let plan =
            plan_round(&s, &UnpickOptions::default(), &keys, &evidence, true, &made).unwrap();
        assert!(run_round(&mut s, plan, &mut made).is_some());
        let decisions = &made.run.decisions;
        let results: Vec<&Decision> = decisions
            .iter()
            .filter(|d| d.column_path == "results")
            .collect();
        assert_eq!(results.len(), 1, "{decisions:#?}");
        assert!(results[0]
            .extraction
            .as_ref()
            .is_none_or(|x| x.kind != ExtractKind::Envelope));
        assert!(
            results[0]
                .evidence
                .iter()
                .any(|e| e.starts_with("not unwrapped as an envelope: its rewrite failed")),
            "{:?}",
            results[0].evidence
        );
        assert!(decisions
            .iter()
            .all(|d| !d.evidence.iter().any(|e| e.contains("folded into"))));
    }

    /// Two tables with a list of records each, both keyed.
    const TWO: &str = "CREATE TABLE a AS SELECT CAST(i AS INTEGER) AS a_id,
             list_transform(range(1 + i % 3), lambda j: {'x': 'x' || j, 'y': j, 'z': j % 2}) AS items
         FROM range(30) r(i);
         CREATE TABLE b AS SELECT CAST(i AS INTEGER) AS b_id,
             list_transform(range(1 + i % 3), lambda j: {'p': 'p' || j, 'q': j, 'r': j % 2}) AS parts
         FROM range(30) r(i);";

    fn derived_tables(s: &Session) -> Vec<String> {
        rows_of(
            s,
            "SELECT table_name FROM information_schema.tables \
             WHERE table_catalog = 'src' AND table_schema = 'main' ORDER BY 1",
        )
    }

    #[test]
    fn a_table_duckdb_will_not_bind_is_kept_before_anything_moves() {
        use crate::finetype_ext::TypingRequest;
        let mut s = Session::from_sql(TWO, TypingRequest::Floor).unwrap();
        let keys = table_keys(&s).unwrap();
        let mut evidence = measure_nested(&s, &keys, None).unwrap();
        // `a.items` claims a field it does not have: DuckDB refuses its SQL.
        for r in &mut evidence {
            if r.table == "a" && r.column_path == "items" {
                r.duckdb_type = "STRUCT(x VARCHAR, y BIGINT, nope VARCHAR)[]".into();
            }
        }
        let mut made = Made::default();
        let plan =
            plan_round(&s, &UnpickOptions::default(), &keys, &evidence, true, &made).unwrap();
        assert!(run_round(&mut s, plan, &mut made).is_some());
        let a = made
            .run
            .decisions
            .iter()
            .find(|d| d.table == "a" && d.column_path == "items")
            .unwrap();
        assert_eq!(a.guard, Some(FAILED));
        assert!(a.evidence[0].contains("nope"), "{:?}", a.evidence);
        // The other table is unpicked; `a` keeps its list.
        assert_eq!(derived_tables(&s), ["a", "b", "b_parts"]);
        assert!(!s.is_derived("a") && s.is_derived("b_parts"));
    }

    #[test]
    fn a_round_that_fails_inside_duckdb_rolls_back_and_says_so() {
        use crate::finetype_ext::TypingRequest;
        let mut s = Session::from_sql(TWO, TypingRequest::Floor).unwrap();
        let keys = table_keys(&s).unwrap();
        let evidence = measure_nested(&s, &keys, None).unwrap();
        let mut made = Made::default();
        let mut plan =
            plan_round(&s, &UnpickOptions::default(), &keys, &evidence, true, &made).unwrap();
        // A statement that fails only once the transaction has begun.
        plan.parents.get_mut("b").unwrap().sql = Template {
            text: "SELECT nope FROM {{b}}".into(),
        };
        assert!(run_round(&mut s, plan, &mut made).is_none());
        assert!(made
            .run
            .failed
            .as_deref()
            .is_some_and(|f| f.starts_with("a round was rolled back: ")));
        // Nothing of the round is left, and every change it planned says why.
        assert_eq!(derived_tables(&s), ["a", "b"]);
        assert!(!s.is_derived("a_items") && !s.is_derived("b_parts"));
        assert!(made.derived.is_empty());
        for d in &made.run.decisions {
            assert_eq!(d.action, Action::KeepNested, "{d:?}");
            assert_eq!(d.guard, Some(FAILED));
        }
        // The session still rewrites.
        let run = apply(&mut s, &UnpickOptions::default()).unwrap();
        assert!(run.failed.is_none());
        assert!(s.is_derived("a_items") && s.is_derived("b_parts"));
    }

    /// In a sampled session, a rolled-back round leaves the full data's
    /// relations as they were too.
    #[test]
    fn a_rolled_back_round_restores_the_full_relations() {
        use crate::evidence::SessionTyping;
        use crate::finetype_ext::TypingRequest;
        use crate::packages::SourceTable;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("two.duckdb");
        duckdb::Connection::open(&path)
            .unwrap()
            .execute_batch(TWO)
            .unwrap();
        let tables: Vec<SourceTable> = ["a", "b"]
            .iter()
            .map(|name| SourceTable {
                name: name.to_string(),
                relation: name.to_string(),
                source_file: None,
                source_part: None,
                fields: Vec::new(),
            })
            .collect();
        let mut s = Session::over(
            &path,
            &tables,
            Some(20),
            SessionTyping::Request(TypingRequest::Floor),
        )
        .unwrap();
        let full = |s: &Session| -> Vec<Option<String>> {
            ["a", "b", "a_items", "b_parts"]
                .iter()
                .map(|t| s.full_relation(t).map(str::to_string))
                .collect()
        };
        let before = full(&s);
        assert!(before[0].is_some() && before[2].is_none(), "{before:?}");
        let keys = table_keys(&s).unwrap();
        let evidence = measure_nested(&s, &keys, None).unwrap();
        let mut made = Made::default();
        let mut plan =
            plan_round(&s, &UnpickOptions::default(), &keys, &evidence, true, &made).unwrap();
        plan.parents.get_mut("b").unwrap().sql = Template {
            text: "SELECT nope FROM {{b}}".into(),
        };
        assert!(run_round(&mut s, plan, &mut made).is_none());
        assert_eq!(full(&s), before);
        // The session still rewrites, and the full data follows.
        let run = apply(&mut s, &UnpickOptions::default()).unwrap();
        assert!(run.failed.is_none());
        assert!(full(&s).iter().all(Option::is_some), "{:?}", full(&s));
    }

    #[test]
    fn a_key_check_that_fails_when_run_keeps_only_its_table() {
        use crate::finetype_ext::TypingRequest;
        let mut s = Session::from_sql(TWO, TypingRequest::Floor).unwrap();
        let keys = table_keys(&s).unwrap();
        let evidence = measure_nested(&s, &keys, None).unwrap();
        let mut made = Made::default();
        // `a_items` binds but fails when its rows are read.
        let plant = |planned: &mut Vec<Planned>| {
            for p in planned.iter_mut().filter(|p| p.x.parent == "a") {
                p.sql = Template {
                    text: format!(
                        "SELECT a_id, CAST('x' || a_id AS INTEGER) AS {} FROM {{{{a}}}}",
                        quote(&p.x.position_column())
                    ),
                };
            }
        };
        let plan = plan_round_with(
            &s,
            &UnpickOptions::default(),
            &keys,
            &evidence,
            true,
            &made,
            &plant,
        )
        .unwrap();
        assert!(run_round(&mut s, plan, &mut made).is_some());
        let a = made
            .run
            .decisions
            .iter()
            .find(|d| d.table == "a" && d.column_path == "items")
            .unwrap();
        assert_eq!(a.guard, Some(FAILED), "{a:?}");
        assert_eq!(a.action, Action::KeepNested);
        // `a` keeps its list; `b` is unpicked.
        assert_eq!(derived_tables(&s), ["a", "b", "b_parts"]);
        assert!(!s.is_derived("a") && s.is_derived("b_parts"));
        assert!(made.run.failed.is_none());
    }

    #[test]
    fn the_attached_file_is_never_rewritten() {
        use crate::finetype_ext::TypingRequest;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("n.duckdb");
        duckdb::Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE t AS SELECT [1, 2] AS xs;")
            .unwrap();
        let mut s = Session::attach(&path, TypingRequest::Floor).unwrap();
        let refused = apply(&mut s, &UnpickOptions::default()).unwrap_err();
        assert!(refused.to_string().contains("attach_unpicked"), "{refused}");
        let mut s = s.into_unpicked().unwrap();
        let run = apply(&mut s, &UnpickOptions::default()).unwrap();
        assert_eq!(run.decisions.len(), 1);
    }

    #[test]
    fn a_free_name_takes_the_next_suffix() {
        let taken: BTreeSet<String> = ["orders_items", "orders_items_2"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(free_name("Orders_Items", &taken), "Orders_Items_3");
        assert_eq!(free_name("orders_tags", &taken), "orders_tags");
    }

    #[test]
    fn a_child_of_a_made_table_points_by_its_key() {
        let mut x = Extraction {
            name: "orders_line_items_discounts".into(),
            kind: ExtractKind::ListOfRecords,
            parent: "orders_line_items".into(),
            paths: vec!["discounts".into()],
            key: vec![PARENT_ROW.into(), POSITION.into()],
            parent_key: Vec::new(),
            pointers: Vec::new(),
            targets: Vec::new(),
            item_column: None,
            source_column: None,
            filter: None,
        };
        point_at_made_key(&mut x, &["order_id".into(), "position".into()]);
        assert_eq!(x.key, ["order_id", "position", "position_2"]);
        assert_eq!(x.pointer_columns(), ["order_id", "position"]);
    }
}
