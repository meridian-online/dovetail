//! The full pass's verification of the sample pass's proposal.
//!
//! The sample pass found its joins and keys on samples. [`verify_full`] measures each one
//! dovetail proposed again on every row and rewrites what the measurement says: a join's
//! evidence, cardinality, grade and warning, a dataset's row count, and a key the full
//! data does not bear out.
//! Nothing is moved, renamed, added or removed, so the analyst's view stays as it was.
//!
//! A table unpicking made, or rewrote, is read through its `source`; each pointer
//! unpicking measured is measured again as one; and each neatening that rests on the
//! sample (a list collapsed to its one element, a key-value list repacked into a
//! struct) is checked on every row, with a warning when the full data does not bear
//! it out.

use std::collections::BTreeMap;

use super::project::cardinality;
use super::run::{bind, create_view, in_passes, Binding};
use super::{Dataset, DecidedBy, Grade, Model, Relationship, SimplifiedColumn, Verified};
use crate::evidence::{
    self, edge_evidence_known, is_audit_name, ColumnEvidence, EdgeEvidence, EvidenceError, Pass,
    Session, FULL_PREFIX, VIEW_PREFIX,
};
use crate::nested_type::{parse_type, NestedType};
use crate::relate::{edge_from_evidence, quote, ColumnRef, Edge, EdgeStatus, Unpicked, CONF_HIGH};
use crate::unpick::SimplifyKind;
use crate::unpick_sql::{repack_duplicates_sql, repack_extras_sql, repack_keys_sql};

/// Verify `proposal` on the full data `session` reads: an unsampled session built by
/// [`Session::over`] over the run's source tables.
///
/// For each relationship dovetail decided, the one join is measured again on every row:
/// its `evidence` and `cardinality` are rewritten, its `grade` is `likely` when `relate`
/// would accept it and `possible` otherwise, and `verified` is `full`. A join whose grade
/// falls, or that `relate` would now reject, stays, graded `possible`, with a `warning`
/// naming each cause. For each dataset dovetail decided, `rows` is the full count, and a
/// `primary_key` whose columns repeat or are empty on the full data is removed, with a
/// sentence saying so added to `role_evidence`.
///
/// A combined dataset is read through its `source` query, run over the database's tables,
/// and so is a dataset unpicking made or rewrote, run over the database's tables
/// (each name bound to the database's table of that name). Such a dataset whose key
/// does not hold also gains a `warnings` entry saying so. A join out of a table unpicking made carries what unpicking knew of
/// it (`unpicked`) into its measurement, as the sample pass did. Each collapsed list
/// whose rows hold more than one element on the full data, each key-value list
/// repacked into a struct whose keys go beyond the struct's fields or repeat within
/// a row, and each repacked into a map whose keys repeat within a row,
/// gets a `warning` on its `simplified_columns` entry; one in a table unpicking made
/// is not checked, and its dataset's `warnings` say so.
///
/// An element that cannot be measured keeps its sample figures: a join among them is
/// graded `possible` with a warning saying why, and a dataset says why in its
/// `role_evidence`. Everything else, and every element the analyst decided, is returned
/// as given.
pub fn verify_full(mut proposal: Model, session: &Session) -> Model {
    let relations = relations(&proposal, session);
    for d in &mut proposal.datasets {
        if d.meta.decided_by != DecidedBy::Dovetail {
            continue;
        }
        let checked = match relations.get(&d.name) {
            Some(Ok(relation)) => verify_dataset(d, &relation.sql, session),
            Some(Err(why)) => Err(why.clone()),
            None => Err("it is no table of this run".to_string()),
        };
        if let Err(why) = checked {
            d.meta
                .role_evidence
                .push(format!("not checked on the full data: {why}"));
        }
        if !d.meta.simplified_columns.is_empty() {
            check_neatenings(d, relations.get(&d.name), session);
        }
    }
    // Each field's FineType label, by dataset and column: the proposal's typing.
    let labels: BTreeMap<(String, String), Option<String>> = proposal
        .datasets
        .iter()
        .flat_map(|d| {
            d.fields
                .iter()
                .map(|f| ((d.name.clone(), f.name.clone()), f.meta.finetype.clone()))
        })
        .collect();
    for r in &mut proposal.relationships {
        if r.meta.decided_by != DecidedBy::Dovetail {
            continue;
        }
        match measure(r, &labels, &relations, session) {
            Ok(measured) => rewrite(r, &measured),
            Err(why) => {
                r.meta.grade = Grade::Possible;
                r.meta.warning = Some(format!("not measured on the full data: {why}"));
            }
        }
    }
    proposal.meta.pass = Some(Verified::Full);
    proposal.meta.generator = format!("dovetail {}", env!("CARGO_PKG_VERSION"));
    proposal
}

/// Where a dataset's full data is read in the session.
struct Relation {
    sql: String,
    dataset: evidence::Dataset,
}

/// Each dataset the session can read: a source table as the session holds it, and a
/// combined dataset as a view over its `source`, created now, or why that view could not
/// be made. The explorer's datasets are made last, and may read one another and the
/// tables unpicking made in any order: one is retried while another pass makes one
/// ([`in_passes`]), so only one that never binds keeps its error.
fn relations(proposal: &Model, session: &Session) -> BTreeMap<String, Result<Relation, String>> {
    let mut out = BTreeMap::new();
    let explorers: Vec<&Dataset> = proposal
        .datasets
        .iter()
        .filter(|d| d.meta.combination.is_none() && d.meta.decided_by != DecidedBy::Dovetail)
        .filter(|d| from_source(d, session))
        .collect();
    for d in &proposal.datasets {
        if explorers.iter().any(|e| std::ptr::eq(*e, d)) {
            continue;
        }
        if let Some(c) = &d.meta.combination {
            let relation = combined_view(session, &d.name, &d.source, &c.parts).map(|sql| {
                let mut dataset = evidence::Dataset::view(&d.name);
                dataset.parts = c.parts.clone();
                Relation { sql, dataset }
            });
            out.insert(d.name.clone(), relation);
        } else if from_source(d, session) {
            let relation = source_view(session, &d.name, &d.source).map(|sql| Relation {
                sql,
                dataset: evidence::Dataset::view(&d.name),
            });
            out.insert(d.name.clone(), relation);
        } else if session.full_relation(&d.name).is_some() {
            let dataset = evidence::Dataset::source(&d.name);
            out.insert(
                d.name.clone(),
                Ok(Relation {
                    sql: dataset.relation_sql(),
                    dataset,
                }),
            );
        }
    }
    let made = in_passes(&explorers, |d| source_view(session, &d.name, &d.source));
    for (d, made) in explorers.iter().zip(made) {
        let relation = made.map(|sql| Relation {
            sql,
            dataset: evidence::Dataset::view(&d.name),
        });
        out.insert(d.name.clone(), relation);
    }
    out
}

/// Whether `d` is read through its `source` rather than as a table of the run: it was
/// extracted from another dataset, or dovetail decided it and its source is not the
/// table's own name.
fn from_source(d: &Dataset, session: &Session) -> bool {
    if d.meta.extracted_from.is_some() {
        return true;
    }
    if d.meta.decided_by != DecidedBy::Dovetail {
        return false;
    }
    match session
        .full_relation(&d.name)
        .and_then(|r| r.strip_prefix(FULL_PREFIX))
    {
        Some(quoted) => d.source != quoted && d.source != unquote(quoted),
        None => false,
    }
}

/// A quoted identifier's name.
fn unquote(quoted: &str) -> String {
    quoted
        .strip_prefix('"')
        .and_then(|q| q.strip_suffix('"'))
        .map_or_else(|| quoted.to_string(), |q| q.replace("\"\"", "\""))
}

/// Create a view named `name` in the session over `source`, a query naming the
/// database's tables as the database does. Returns the view's relation, or why it
/// could not be made.
fn source_view(session: &Session, name: &str, source: &str) -> Result<String, String> {
    let bound = bind(session, source, Binding::File)
        .map_err(|e| format!("its source cannot be read: {e}"))?;
    let view = format!("{VIEW_PREFIX}{}", quote(name));
    create_view(session, &view, &bound.sql)
        .map_err(|e| format!("its source does not run as one query: {e}"))?;
    Ok(view)
}

/// Check each of `d`'s neatenings that rests on its sample against the full data of
/// the table it was made from, and set its `warning` when they disagree. `relation`
/// is where `d` itself is read, which holds the repacked struct's fields. A dataset
/// that is no table of the run was neatened in a table unpicking made, which the full
/// data does not hold as such: its dataset says so instead.
fn check_neatenings(
    d: &mut Dataset,
    relation: Option<&Result<Relation, String>>,
    session: &Session,
) {
    let collapse = SimplifyKind::CollapseSingleton.as_str();
    let repack = SimplifyKind::RepackStruct.as_str();
    let repack_map = SimplifyKind::RepackMap.as_str();
    let checked =
        |s: &SimplifiedColumn| s.action == collapse || s.action == repack || s.action == repack_map;
    let table = match session.full_relation(&d.name) {
        Some(table) if d.meta.extracted_from.is_none() => table.to_string(),
        _ => {
            for s in d.meta.simplified_columns.iter().filter(|s| checked(s)) {
                d.meta.warnings.push(format!(
                    "{} was not checked on the full data: it was neatened in a table \
                     unpicking made",
                    s.column
                ));
            }
            return;
        }
    };
    let view = relation
        .and_then(|r| r.as_ref().ok())
        .map(|r| r.sql.clone());
    let mut unchecked = Vec::new();
    for s in d.meta.simplified_columns.iter_mut().filter(|s| checked(s)) {
        let found = if s.action == collapse {
            longer_lists(session, &table, &s.column)
        } else if s.action == repack_map {
            repeated_keys(session, &table, &s.column)
        } else {
            repack_drift(session, &table, view.as_deref(), &s.column)
        };
        match found {
            Ok(found) => s.warning = found,
            Err(e) => unchecked.push(format!(
                "{} was not checked on the full data: {e}",
                s.column
            )),
        }
    }
    d.meta.warnings.extend(unchecked);
}

/// The column path `path`, dotted, as its parts.
fn segments(path: &str) -> Vec<String> {
    path.split('.').map(str::to_string).collect()
}

/// The type at `path` in `relation`: its first part a column, the rest fields.
fn type_at(session: &Session, relation: &str, path: &[String]) -> Result<NestedType, String> {
    let column: String = session
        .conn()
        .query_row(
            &format!("SELECT column_type FROM (DESCRIBE {relation}) WHERE column_name = ?"),
            [&path[0]],
            |r| r.get(0),
        )
        .map_err(|e| format!("{relation} has no column {}: {e}", path[0]))?;
    let mut ty = parse_type(&column)?;
    for field in &path[1..] {
        ty = match ty {
            NestedType::Struct(fields) => fields
                .into_iter()
                .find(|(n, _)| n == field)
                .map(|(_, t)| t)
                .ok_or_else(|| format!("no field {field}"))?,
            other => return Err(format!("{} has no field {field}", other.to_sql())),
        };
    }
    Ok(ty)
}

/// For a list collapsed to its one element: how many rows of `table` hold more than
/// one, as a warning, or `None` when none does.
fn longer_lists(session: &Session, table: &str, column: &str) -> Result<Option<String>, String> {
    let path: Vec<String> = segments(column).iter().map(|p| quote(p)).collect();
    let n: i64 = session
        .conn()
        .query_row(
            &format!(
                "SELECT count(*) FROM {table} WHERE len({}) > 1",
                path.join(".")
            ),
            [],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    Ok((n > 0).then(|| {
        let verb = if n == 1 { "holds" } else { "hold" };
        format!(
            "{} {verb} more than one element on the full data",
            rows_of(n)
        )
    }))
}

/// For a key-value list repacked into a struct: the keys of `table`'s full data the
/// struct in `view` has no field for, and the rows whose list names a key twice, as
/// a warning, or `None` when there are neither.
fn repack_drift(
    session: &Session,
    table: &str,
    view: Option<&str>,
    column: &str,
) -> Result<Option<String>, String> {
    let path = segments(column);
    let ty = type_at(session, table, &path)?;
    let view = view.ok_or("its dataset cannot be read")?;
    let fields: Vec<String> = match type_at(session, view, &path)? {
        NestedType::Struct(fields) => fields.into_iter().map(|(n, _)| n).collect(),
        other => return Err(format!("it is a {}, not a struct", other.to_sql())),
    };
    let name = "dovetail_repacked";
    let render = |sql: crate::unpick_sql::Template| sql.render(&|_| table.to_string());
    let keys_sql = render(repack_keys_sql(name, &path, &ty)?);
    let mut stmt = session
        .conn()
        .prepare(&keys_sql)
        .map_err(|e| e.to_string())?;
    let keys: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .and_then(|rows| rows.collect())
        .map_err(|e| e.to_string())?;
    let beyond: Vec<String> = keys.into_iter().filter(|k| !fields.contains(k)).collect();
    let repeated = repeated_rows(session, table, &path, &ty)?;
    let mut found = Vec::new();
    if !beyond.is_empty() {
        let (noun, pronoun) = match beyond.len() {
            1 => ("key", "it"),
            _ => ("keys", "them"),
        };
        found.push(format!(
            "the full data holds {} {noun} beyond the sampled set: {}; a MAP would hold {pronoun}",
            beyond.len(),
            beyond
                .iter()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    found.extend(repeat_warning(repeated));
    found.extend(extras_warning(session, table, &path, &ty)?);
    Ok((!found.is_empty()).then(|| found.join("; ")))
}

/// For a key-value list repacked into a map: the rows whose list names a key
/// twice, as a warning, or `None` when there are none.
fn repeated_keys(session: &Session, table: &str, column: &str) -> Result<Option<String>, String> {
    let path = segments(column);
    let ty = type_at(session, table, &path)?;
    let found: Vec<String> = repeat_warning(repeated_rows(session, table, &path, &ty)?)
        .into_iter()
        .chain(extras_warning(session, table, &path, &ty)?)
        .collect();
    Ok((!found.is_empty()).then(|| found.join("; ")))
}

/// For a repacked key-value list whose structs carry fields beyond the key
/// and the value: the rows of the full data filling them, which the repack
/// dropped, as a warning, or `None` when none is filled.
fn extras_warning(
    session: &Session,
    table: &str,
    path: &[String],
    ty: &NestedType,
) -> Result<Option<String>, String> {
    let Some((sql, extras)) = repack_extras_sql("dovetail_repacked", path, ty)? else {
        return Ok(None);
    };
    let counts: Vec<i64> = session
        .conn()
        .query_row(&sql.render(&|_| table.to_string()), [], |r| {
            (0..extras.len()).map(|i| r.get(i)).collect()
        })
        .map_err(|e| e.to_string())?;
    let filled: Vec<(String, i64)> = extras
        .into_iter()
        .zip(counts)
        .filter(|(_, n)| *n > 0)
        .collect();
    Ok((!filled.is_empty()).then(|| {
        format!(
            "on the full data, beyond the key and the value, {}, which the repack dropped",
            crate::unpick_run::filled_text(&filled)
        )
    }))
}

/// How many rows of `table` hold a key-value list at `path` whose key repeats.
fn repeated_rows(
    session: &Session,
    table: &str,
    path: &[String],
    ty: &NestedType,
) -> Result<i64, String> {
    let sql = repack_duplicates_sql("dovetail_repacked", path, ty)?.render(&|_| table.to_string());
    session
        .conn()
        .query_row(&sql, [], |r| r.get(0))
        .map_err(|e| e.to_string())
}

/// The warning for `repeated` rows repeating a key, when there are any.
fn repeat_warning(repeated: i64) -> Option<String> {
    (repeated > 0).then(|| {
        let verb = if repeated == 1 { "repeats" } else { "repeat" };
        format!(
            "{} {verb} a key within one list on the full data; the first value was kept",
            rows_of(repeated)
        )
    })
}

/// Create a view named `name` in the session over a combined dataset's `source`, each
/// part's table read from the attached database so any lineage columns the query carries
/// bind cleanly. The query names each part's table as `FROM "<relation>"`, as the
/// projection writes it. Returns the view's relation, or why it could not be made.
fn combined_view(
    session: &Session,
    name: &str,
    source: &str,
    parts: &[String],
) -> Result<String, String> {
    let mut sql = source.to_string();
    for p in parts {
        let full = session
            .full_relation(p)
            .ok_or_else(|| format!("its part {p} is no table of this run"))?;
        let relation = full
            .strip_prefix(FULL_PREFIX)
            .ok_or_else(|| format!("its part {p} is no table of this run"))?;
        sql = sql.replace(&format!("FROM {relation}"), &format!("FROM {full}"));
    }
    let view = format!("{VIEW_PREFIX}{}", quote(name));
    create_view(session, &view, &sql)
        .map_err(|e| format!("its source does not run as one query: {e}"))?;
    Ok(view)
}

/// The full row count, and the key checked: dropped when a key column is empty in any
/// row, or the key's values repeat among the rows that fill it.
fn verify_dataset(d: &mut Dataset, relation: &str, session: &Session) -> Result<(), String> {
    let conn = session.conn();
    let rows: i64 = conn
        .query_row(&format!("SELECT count(*) FROM {relation}"), [], |r| {
            r.get(0)
        })
        .map_err(|e| format!("its rows could not be counted: {e}"))?;
    d.meta.rows = u64::try_from(rows).ok();
    if d.primary_key.is_empty() {
        return Ok(());
    }
    let unchecked = |e: duckdb::Error| format!("its key could not be checked: {e}");
    let mut failed = Vec::new();
    for column in &d.primary_key {
        let empty: i64 = conn
            .query_row(
                &format!(
                    "SELECT count(*) FROM {relation} WHERE {} IS NULL",
                    quote(column)
                ),
                [],
                |r| r.get(0),
            )
            .map_err(unchecked)?;
        if empty > 0 {
            failed.push(format!(
                "{column} is empty in {} of the full table",
                rows_of(empty)
            ));
        }
    }
    let key: Vec<String> = d.primary_key.iter().map(|c| quote(c)).collect();
    let filled: Vec<String> = key.iter().map(|c| format!("{c} IS NOT NULL")).collect();
    let repeated: i64 = conn
        .query_row(
            &format!(
                "SELECT coalesce(sum(n), 0)::BIGINT FROM \
                 (SELECT count(*) AS n FROM {relation} WHERE {} GROUP BY {} HAVING count(*) > 1)",
                filled.join(" AND "),
                key.join(", ")
            ),
            [],
            |r| r.get(0),
        )
        .map_err(unchecked)?;
    if repeated > 0 {
        failed.push(format!(
            "{} repeats in {} of the full table",
            d.primary_key.join(", "),
            rows_of(repeated)
        ));
    }
    if !failed.is_empty() {
        if d.meta.extracted_from.is_some() {
            d.meta.warnings.push(format!(
                "its key ({}) does not hold on the full data, so it has none: {}",
                d.primary_key.join(", "),
                failed.join("; ")
            ));
        }
        d.meta.role_evidence.extend(failed);
        d.primary_key.clear();
    }
    Ok(())
}

/// Measure the one join `r` names on the full data.
fn measure(
    r: &Relationship,
    labels: &BTreeMap<(String, String), Option<String>>,
    relations: &BTreeMap<String, Result<Relation, String>>,
    session: &Session,
) -> Result<EdgeEvidence, String> {
    let ([from_column], [to_column]) = (r.from_columns.as_slice(), r.to_columns.as_slice()) else {
        return Err("only a join on one column is measured".to_string());
    };
    let side = |name: &str| match relations.get(name) {
        Some(Ok(relation)) => Ok(relation),
        Some(Err(why)) => Err(format!("{name}: {why}")),
        None => Err(format!("{name} is no table of this run")),
    };
    let (from, to) = (side(&r.from)?, side(&r.to)?);
    let column = |dataset: &str, relation: &Relation, column: &str| {
        let label = labels
            .get(&(dataset.to_string(), column.to_string()))
            .cloned()
            .flatten();
        column_evidence(session, dataset, &relation.sql, column, label)
            .map_err(|e| format!("{dataset}.{column}: {e}"))
    };
    let cols = [
        column(&r.from, from, from_column)?,
        column(&r.to, to, to_column)?,
    ];
    // Only `from` pointing at `to` is measured: the other way round would group the
    // many side's whole column for nothing.
    let reverse = |child: &str, parent: &str| child == r.to && parent == r.from;
    // What unpicking knew of the join, as the sample pass measured it.
    let unpicked = match r.meta.evidence.unpicked.as_deref() {
        Some("parent") => Some(Unpicked::Parent),
        Some("target") => Some(Unpicked::Target),
        _ => None,
    };
    let known = |child: &ColumnRef, parent: &ColumnRef| {
        let this = child.table == r.from
            && child.column == *from_column
            && parent.table == r.to
            && parent.column == *to_column;
        unpicked.filter(|_| this)
    };
    let measured = edge_evidence_known(
        session,
        &cols,
        &[from.dataset.clone(), to.dataset.clone()],
        Pass::Combined,
        &reverse,
        Vec::new(),
        &known,
    )
    .map_err(|e| e.to_string())?;
    measured
        .into_iter()
        .find(|e| {
            e.child.table == r.from
                && e.child.column == *from_column
                && e.parent.table == r.to
                && e.parent.column == *to_column
        })
        .ok_or_else(|| "the full data no longer makes it a candidate join".to_string())
}

/// One column's counts on the full data, labelled as the proposal typed it.
fn column_evidence(
    session: &Session,
    table: &str,
    relation: &str,
    column: &str,
    label: Option<String>,
) -> Result<ColumnEvidence, EvidenceError> {
    let duckdb_type: String = session.conn().query_row(
        &format!("SELECT column_type FROM (DESCRIBE {relation}) WHERE column_name = ?"),
        [column],
        |r| r.get(0),
    )?;
    let c = quote(column);
    let (rows, non_null, distinct) = session.conn().query_row(
        &format!("SELECT count(*), count({c}), count(DISTINCT {c}) FROM {relation}"),
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    Ok(ColumnEvidence {
        table: table.to_string(),
        column: column.to_string(),
        duckdb_type,
        rows,
        non_null,
        distinct,
        label,
        audit_name: is_audit_name(column),
    })
}

/// Rewrite `r`'s measurements, cardinality and grade from the join measured on the full
/// data. Its types, and whether they agree, are the proposal's typing and stay as they are.
fn rewrite(r: &mut Relationship, measured: &EdgeEvidence) {
    let edge = edge_from_evidence(measured);
    let count = |n: i64| u64::try_from(n).unwrap_or(0);
    let e = &mut r.meta.evidence;
    e.value_overlap = edge.evidence.value_overlap;
    e.orphans = count(edge.verification.orphan_count);
    e.child_rows = count(edge.verification.child_total);
    e.name_similarity = edge.evidence.name_similarity;
    e.parent_duplicates = count(edge.evidence.parent_duplicates);
    r.meta.cardinality = cardinality(measured.child_total, measured.child_distinct);
    let grade = match edge.status {
        EdgeStatus::Accepted => Grade::Likely,
        _ => Grade::Possible,
    };
    let fell = r.meta.grade == Grade::Likely && grade == Grade::Possible;
    r.meta.warning = (fell || edge.status == EdgeStatus::Rejected).then(|| warning(r, &edge));
    r.meta.grade = grade;
    r.meta.verified = Verified::Full;
}

/// Why the full data weakens `r`, measured as `edge`: each cause, with its counts.
fn warning(r: &Relationship, edge: &Edge) -> String {
    let mut causes = Vec::new();
    let orphans = edge.verification.orphan_count;
    if orphans > 0 {
        causes.push(format!(
            "{} of {} rows of {} {} at no row of {}",
            grouped(orphans),
            grouped(edge.verification.child_total),
            r.from,
            if orphans == 1 { "points" } else { "point" },
            r.to
        ));
    }
    let duplicates = edge.evidence.parent_duplicates;
    if duplicates > 0 || !edge.verification.parent_unique {
        let key = format!("{}.{}", r.to, r.to_columns.join(", "));
        causes.push(match duplicates {
            0 => format!("{key} is not unique"),
            1 => format!("1 value of {key} is held by more than one row"),
            n => format!(
                "{} values of {key} are held by more than one row",
                grouped(n)
            ),
        });
    }
    if edge.confidence < CONF_HIGH {
        causes.push(low_confidence(edge.confidence));
    }
    if edge.evidence.semantic_mismatch {
        causes.push(format!(
            "its columns' types disagree ({} and {})",
            edge.evidence
                .child_semantic_type
                .as_deref()
                .unwrap_or("untyped"),
            edge.evidence
                .parent_semantic_type
                .as_deref()
                .unwrap_or("untyped")
        ));
    }
    if causes.is_empty() {
        causes.push(edge.reason.clone());
    }
    format!("on the full data, {}", causes.join("; "))
}

/// Say that `confidence`, below [`CONF_HIGH`], is below it. The value is cut, not
/// rounded, to three places, so it never reads as the threshold itself.
fn low_confidence(confidence: f64) -> String {
    let shown = (confidence * 1000.0).floor() / 1000.0;
    format!("its confidence {shown:.3} is below the {CONF_HIGH} threshold")
}

/// `n` rows, grouped: `1 row`, `4,812 rows`.
fn rows_of(n: i64) -> String {
    if n == 1 {
        "1 row".to_string()
    } else {
        format!("{} rows", grouped(n))
    }
}

/// `n` with its thousands grouped by commas: `4,812`.
fn grouped(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, d) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(d);
    }
    if n < 0 {
        format!("-{out}")
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_confidence_just_below_the_threshold_reads_below_it() {
        assert_eq!(
            low_confidence(0.596),
            "its confidence 0.596 is below the 0.6 threshold"
        );
        assert_eq!(
            low_confidence(0.5999),
            "its confidence 0.599 is below the 0.6 threshold"
        );
    }
}
