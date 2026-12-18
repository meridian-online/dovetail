//! `run_model`: one pass of `dovetail model`, from a database to an Ossie model.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::carry::{join_key, JoinKey};
use super::{
    carry, project, read, verify_full, Dataset, DecidedBy, Model, OssieError, Provenance, Verified,
    LINEAGE,
};
use crate::evidence::{
    has_file_rowid, list_columns, EvidenceError, Session, SessionTyping, FULL_PREFIX, SAMPLE_ROWS,
    SESSION_PREFIX,
};
use crate::finetype_ext::{TypingRequest, TypingSource};
use crate::packages::{all_tables, read_packages, PackagesError, SourceTable};
use crate::relate::quote;
use crate::roles::run_session;
use crate::unpick_run::{apply, UnpickOptions, UnpickRun};

/// What one run of `dovetail model` is asked to do.
#[derive(Debug, Clone)]
pub struct ModelRequest {
    /// The DuckDB holding the tables, attached read-only.
    pub db: PathBuf,
    /// A directory of data packages naming and typing the datasets; without it every
    /// table of `db` is a dataset, typed as `typing` asks.
    pub packages: Option<PathBuf>,
    /// `Sample` or `Full`.
    pub pass: Verified,
    /// The analyst's model, whose decisions are carried through.
    pub base: Option<PathBuf>,
    /// For the full pass, the sample pass's proposal to verify.
    pub verify: Option<PathBuf>,
    /// The model's name.
    pub name: String,
    /// The typing asked for when there are no packages.
    pub typing: TypingRequest,
    /// Whether discovery unpicks nested columns first. A database with no
    /// nested column is modelled the same either way.
    pub unpick: bool,
}

/// Why a model could not be written.
#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    #[error("reading {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path}: {source}")]
    Ossie { path: PathBuf, source: OssieError },
    /// A pass that is neither `sample` nor `full`.
    #[error("the pass is sample or full, not {0:?}")]
    Pass(Verified),
    #[error(transparent)]
    Packages(#[from] PackagesError),
    #[error(transparent)]
    Evidence(#[from] EvidenceError),
}

/// Run one pass and return its model with the run's warnings: a package resource with
/// no table, typing that fell back to the floor, and a `verify` proposal that could not
/// be used.
///
/// The sample pass discovers on samples of at most [`SAMPLE_ROWS`] rows of each table,
/// unpicking nested columns first when `unpick` is set and keeping nested each one
/// `base` rejects extracting; what unpicking could not finish is among the warnings.
/// The full pass verifies the proposal at `verify` with [`verify_full`] when it reads,
/// was written by dovetail and names exactly the run's source tables; otherwise it
/// discovers afresh on every row. Either pass then carries the decisions of the model at
/// `base` through.
///
/// When unpicking errors outright, the tables are modelled as they landed and the
/// reason is among the warnings, as `dovetail relate` does.
///
/// Every session is sealed once its database is attached and its typing loaded: it
/// cannot read, write or load a file beyond what it has attached, so the text of a
/// model (`--base`, `--verify`) never reaches the file system.
///
/// # Errors
///
/// When the pass is neither sample nor full, `base` cannot be read, the packages cannot be read, or the database cannot be
/// measured.
pub fn run_model(req: &ModelRequest) -> Result<(Model, Vec<String>), ModelError> {
    run_model_with(req, &UnpickOptions::default())
}

/// [`run_model`], unpicking with `opts`, to which `base`'s rejected extractions are
/// added.
///
/// # Errors
///
/// As [`run_model`].
pub fn run_model_with(
    req: &ModelRequest,
    opts: &UnpickOptions,
) -> Result<(Model, Vec<String>), ModelError> {
    let base = req.base.as_deref().map(read_model).transpose()?;
    let (tables, mut warnings) = match &req.packages {
        Some(dir) => {
            let names: Vec<String> = all_tables(&req.db)?.into_iter().map(|t| t.name).collect();
            read_packages(dir, &names)?
        }
        None => (all_tables(&req.db)?, Vec::new()),
    };
    let typing = match req.packages {
        Some(_) => SessionTyping::Packages,
        None => SessionTyping::Request(req.typing),
    };

    let model = match req.pass {
        Verified::Full => {
            let proposal = req
                .verify
                .as_deref()
                .map(|path| usable(path, &tables, base.as_ref()));
            match proposal {
                Some(Ok(proposal)) => {
                    // The proposal's own typing stands: the full pass types nothing,
                    // so its session loads no typing.
                    let session = sealed(Session::over(
                        &req.db,
                        &tables,
                        None,
                        SessionTyping::Packages,
                    )?)?;
                    verify_full(proposal, &session)
                }
                Some(Err(why)) => {
                    warnings.push(format!("discovering afresh on the full data: {why}"));
                    let at = Scope::new(&tables, typing, None, base.as_ref());
                    discover(req, opts, &at, &mut warnings)?
                }
                None => {
                    let at = Scope::new(&tables, typing, None, base.as_ref());
                    discover(req, opts, &at, &mut warnings)?
                }
            }
        }
        Verified::Sample => {
            let at = Scope::new(&tables, typing, Some(SAMPLE_ROWS), base.as_ref());
            discover(req, opts, &at, &mut warnings)?
        }
        Verified::Unmeasured => return Err(ModelError::Pass(req.pass)),
    };
    Ok((
        match &base {
            Some(base) => carry(model, base),
            None => model,
        },
        warnings,
    ))
}

fn read_model(path: &Path) -> Result<Model, ModelError> {
    let text = std::fs::read_to_string(path).map_err(|source| ModelError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    read(&text).map_err(|source| ModelError::Ossie {
        path: path.to_path_buf(),
        source,
    })
}

/// Run table roles over `tables`, sampled at `sample` rows or on every row, and project
/// the result.
///
/// Unless the request says not to, nested columns are unpicked first, each extraction
/// `base` rejects kept nested; then each dataset `base` holds that the analyst decided
/// and that says what it was extracted from is made in the session from its `source`,
/// so roles and joins are found with it present.
fn discover(
    req: &ModelRequest,
    opts: &UnpickOptions,
    at: &Scope<'_>,
    warnings: &mut Vec<String>,
) -> Result<Model, ModelError> {
    let Scope {
        tables,
        typing,
        sample,
        base,
    } = *at;
    let open = || -> Result<Session, EvidenceError> {
        sealed(Session::over(&req.db, tables, sample, typing)?)
    };
    let mut session = open()?;
    if let (SessionTyping::Request(TypingRequest::Best), TypingSource::Floor { reason }) =
        (typing, &session.typing)
    {
        warnings.push(format!("typing fell back to the floor: {reason}"));
    }
    let unpicked = match req.unpick {
        true => {
            let mut rejected = opts.rejected.clone();
            rejected.extend(
                base.map_or(&[][..], |b| b.meta.rejected_extractions.as_slice())
                    .iter()
                    .map(|r| (r.dataset.clone(), r.column_path.clone())),
            );
            let opts = UnpickOptions {
                rejected,
                ..opts.clone()
            };
            let run = match apply(&mut session, &opts) {
                Ok(run) => run,
                // As relate does: a database that modelled before unpicking existed
                // still models, as it landed, saying why.
                Err(e) => {
                    session = open()?;
                    UnpickRun {
                        abandoned: Some(e.to_string()),
                        ..UnpickRun::default()
                    }
                }
            };
            // relate's sentence says "related"; this command models. An
            // abandoned run holds nothing else to warn of.
            match &run.abandoned {
                Some(why) => warnings.push(format!(
                    "unpicking failed, so the tables are modelled as they landed: {why}"
                )),
                None => warnings.extend(run.warnings()),
            }
            run
        }
        false => Default::default(),
    };
    // An explorer's datasets are carried as written and never combined unless
    // they are a source part the explorer kept combined (`combined_into` set).
    for d in base
        .map_or(&[][..], |b| b.datasets.as_slice())
        .iter()
        .filter(|d| kept_apart(d))
    {
        session.keep_apart(&d.name);
    }
    let explorers: Vec<&Dataset> = base
        .map_or(&[][..], |b| b.datasets.as_slice())
        .iter()
        .filter(|d| d.meta.decided_by == DecidedBy::Analyst && d.meta.extracted_from.is_some())
        .collect();
    // One of the explorer's datasets may read another, in any order.
    let made = in_passes(&explorers, |d| define_explorers(&mut session, tables, d));
    for (d, made) in explorers.iter().zip(made) {
        match made {
            Ok(true) => warnings.push(format!(
                "the explorer's dataset {} reads rowid, so the sample pass reads it \
                 on every row of the database",
                d.name
            )),
            Ok(false) => {}
            Err(why) => warnings.push(format!(
                "the explorer's dataset {} is not measured: {why}",
                d.name
            )),
        }
    }
    let mut roles = run_session(&session)?;
    roles.unpick = unpicked;
    let provenance = Provenance {
        pass: if sample.is_some() {
            Verified::Sample
        } else {
            Verified::Full
        },
        typing: roles.typing.clone(),
        sample_rows: sample,
    };
    Ok(project(&roles, tables, &session, &req.name, &provenance)?)
}

/// `make` run on each of `items`, which may depend on one another in any
/// order: each that fails is tried again after a pass that made another,
/// until a pass makes none. Each item's last result, in `items`' order; an
/// error is left only on one that never succeeds (its source is broken, or
/// it reads itself through others).
pub(super) fn in_passes<T, R>(
    items: &[T],
    mut make: impl FnMut(&T) -> Result<R, String>,
) -> Vec<Result<R, String>> {
    let mut out: Vec<Option<Result<R, String>>> = items.iter().map(|_| None).collect();
    loop {
        let mut progress = false;
        for (i, item) in items.iter().enumerate() {
            if matches!(out[i], Some(Ok(_))) {
                continue;
            }
            let result = make(item);
            progress |= result.is_ok();
            out[i] = Some(result);
        }
        if !progress {
            break;
        }
    }
    out.into_iter()
        .map(|r| r.expect("every item is tried at least once"))
        .collect()
}

/// What one discovery pass runs over.
#[derive(Clone, Copy)]
struct Scope<'a> {
    tables: &'a [SourceTable],
    typing: SessionTyping,
    sample: Option<u64>,
    base: Option<&'a Model>,
}

impl<'a> Scope<'a> {
    fn new(
        tables: &'a [SourceTable],
        typing: SessionTyping,
        sample: Option<u64>,
        base: Option<&'a Model>,
    ) -> Self {
        Scope {
            tables,
            typing,
            sample,
            base,
        }
    }
}

/// `s`, its database attached and its typing loaded, refused any further access to
/// files: no file can be read, written, attached or loaded from here on, whatever SQL
/// it runs. DuckDB does not let a running database turn that access back on. What it
/// has attached stays readable.
fn sealed(s: Session) -> Result<Session, EvidenceError> {
    s.conn()
        .execute_batch("SET enable_external_access = false")?;
    Ok(s)
}

/// Create the view `view` over `select`, a query carrying text from a model, once
/// DuckDB's `query()` has parsed it as one `SELECT` and nothing else, so the text
/// can neither add a statement of its own nor be one that is not a query. A
/// prepared statement is no guard here: the `duckdb` crate runs every statement
/// before the last when it prepares several.
///
/// `view` is qualified as `<catalogue>.<schema>.<name>`. The check runs with that
/// catalogue and schema in use, so `select`'s unqualified names resolve exactly as
/// the view's will, and the previous catalogue and schema are put back whether or
/// not it passes.
pub(super) fn create_view(s: &Session, view: &str, select: &str) -> Result<(), String> {
    let conn = s.conn();
    let mut parts = view.splitn(3, '.');
    let (catalogue, schema) = match (parts.next(), parts.next(), parts.next()) {
        (Some(c), Some(sc), Some(_)) => (c, sc),
        _ => return Err(format!("{view} is not qualified by catalogue and schema")),
    };
    let (was_catalogue, was_schema): (String, String) = conn
        .query_row("SELECT current_database(), current_schema()", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .map_err(|e| e.to_string())?;
    conn.execute_batch(&format!("USE {catalogue}.{schema}"))
        .map_err(|e| e.to_string())?;
    let literal = select.replace('\'', "''");
    let checked = conn
        .execute(&format!("SELECT * FROM query('{literal}') LIMIT 0"), [])
        .map_err(|e| e.to_string());
    let restored = conn
        .execute_batch(&format!(
            "USE {}.{}",
            quote(&was_catalogue),
            quote(&was_schema)
        ))
        .map_err(|e| e.to_string());
    checked?;
    restored?;
    conn.execute(&format!("CREATE OR REPLACE VIEW {view} AS {select}"), [])
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Whether `text` holds `word` as a whole word: not inside a longer name such as
/// `parent_rowid`.
fn has_word(text: &str, word: &str) -> bool {
    let part = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(word).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + word.len()..].chars().next();
        !before.is_some_and(part) && !after.is_some_and(part)
    })
}

/// Make the analyst's dataset `d` in the session's `src`, as a view of its `source`
/// with the names in it read as the analyst's database names its tables ([`bind`]):
/// in a sampled session, over the session's own rows of each table, so it is
/// measured on the rows of the tables it points at. It replaces a table unpicking
/// proposed under its name, but never a source table. Returns whether it reads the
/// database's tables in full though the session is sampled (its source reads rowid).
fn define_explorers(s: &mut Session, tables: &[SourceTable], d: &Dataset) -> Result<bool, String> {
    if tables.iter().any(|t| t.name.eq_ignore_ascii_case(&d.name)) {
        return Err("a table of the database has its name".to_string());
    }
    let binding = match s.sampled() {
        Some(_) => Binding::Session(tables),
        None => Binding::File,
    };
    let bound = bind(s, &d.source, binding).map_err(|e| e.to_string())?;
    create_view(
        s,
        &format!("{SESSION_PREFIX}{}", quote(&d.name)),
        &bound.sql,
    )
    .map_err(|e| format!("its source does not run as one query: {e}"))?;
    // The explorer's view may stand where unpicking made a table of the same
    // name: dovetail's key and pointers for that table are not the explorer's.
    s.forget_shape(&d.name);
    Ok(bound.unsampled)
}

/// Where [`bind`] binds the names of a source.
#[derive(Clone, Copy)]
pub(super) enum Binding<'a> {
    /// Each name to the database's table of that name, every row of it.
    File,
    /// Each name of one of these tables to the session's rows of it, as they were
    /// before unpicking rewrote it; any other name to the database's table.
    Session(&'a [SourceTable]),
}

/// A source made runnable in the session.
pub(super) struct Bound {
    pub sql: String,
    /// Whether a name [`Binding::Session`] asked for was bound to the database's
    /// table in full, because the source reads `rowid`, which the session's rows
    /// do not number as the database does.
    pub unsampled: bool,
}

/// `source`, a query naming tables as the analyst's database names them, as a query
/// the session can run: each table of the attached database the text may name is
/// bound, as `binding` says, by a common table expression of its own name, without
/// its lineage columns, so the query runs whatever the session's own relations are
/// called. A view binds its names where it is created, so `USE` cannot do this for
/// one. A table's `rowid` is carried as a column when the query reads one.
///
/// The source is wrapped as a subquery with a line break before its closing
/// parenthesis, so a source ending in a `--` comment still closes; one that opens
/// a comment it does not close, or holds a second statement, does not run.
pub(super) fn bind(
    s: &Session,
    source: &str,
    binding: Binding<'_>,
) -> Result<Bound, EvidenceError> {
    let text = source.to_lowercase();
    let wants_rowid = has_word(&text, "rowid");
    let mut tables: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for c in list_columns(s.conn(), "full")? {
        tables.entry(c.table).or_default().push(c.column);
    }
    let mut ctes = Vec::new();
    let mut unsampled = false;
    for (table, columns) in tables {
        if !text.contains(&table.to_lowercase()) {
            continue;
        }
        let own: Vec<String> = columns
            .iter()
            .filter(|c| !LINEAGE.contains(&c.as_str()))
            .map(|c| quote(c))
            .collect();
        let in_session = match binding {
            Binding::Session(run) => run.iter().find(|t| t.relation == table),
            Binding::File => None,
        };
        let body = match in_session {
            Some(t) if !wants_rowid => {
                if own.is_empty() {
                    continue;
                }
                format!(
                    "SELECT {} FROM {}",
                    own.join(", "),
                    s.held_relation(&t.name)
                )
            }
            _ => {
                let mut select = own;
                if wants_rowid && has_file_rowid(s.conn(), &table)? {
                    select.insert(0, "rowid".to_string());
                }
                // A table of nothing but lineage columns has nothing to read.
                if select.is_empty() {
                    continue;
                }
                unsampled |= in_session.is_some();
                format!(
                    "SELECT {} FROM {FULL_PREFIX}{}",
                    select.join(", "),
                    quote(&table)
                )
            }
        };
        ctes.push(format!("{} AS NOT MATERIALIZED ({body})", quote(&table)));
    }
    let body = source.trim().trim_end_matches(';').trim_end();
    let select = format!("SELECT * FROM (\n{body}\n) AS {}", quote("dovetail_source"));
    Ok(Bound {
        sql: match ctes.is_empty() {
            true => select,
            false => format!("WITH {} {select}", ctes.join(", ")),
        },
        unsampled,
    })
}

/// The proposal at `path` when the full pass can verify it, else why not.
///
/// It must read, say `dovetail` wrote it, and name exactly the run's source tables: each
/// table is a dataset that is not a combination, every such dataset dovetail decided is
/// a table, and every combination's parts are tables. An analyst's dataset with no
/// table of its own is carried, not compared.
///
/// Every dataset, field or relationship in it that the analyst decided must be the
/// current `base`'s, as written: the sample pass carries the analyst's elements into the
/// proposal, and one the analyst has since deleted or changed would otherwise come back.
/// With no `base`, any such element makes the proposal stale.
///
/// A dataset dovetail decided that unpicking made is a table of the run when the
/// datasets its `extracted_from` names lead to one. The proposal's rejected
/// extractions must be the current base's, since an extraction rejected or allowed
/// since changes which tables there are. A dovetail-decided combination that combines
/// a dataset the current `base` keeps apart (explorer-decided with `combined_into`
/// unset, or an explorer's extracted dataset) is also stale, since such a dataset is
/// never combined.
fn usable(path: &Path, tables: &[SourceTable], base: Option<&Model>) -> Result<Model, String> {
    let model = read_model(path).map_err(|e| e.to_string())?;
    if !model.meta.generator.starts_with("dovetail ") {
        return Err(format!(
            "{} was written by {}, not dovetail",
            path.display(),
            model.meta.generator
        ));
    }
    if model.meta.pass != Some(Verified::Sample) {
        return Err(format!(
            "{} is not a sample pass's proposal, and a full pass's model is not verified again",
            path.display()
        ));
    }
    let run: BTreeSet<&str> = tables.iter().map(|t| t.name.as_str()).collect();
    let plain: BTreeSet<&str> = model
        .datasets
        .iter()
        .filter(|d| d.meta.combination.is_none())
        .map(|d| d.name.as_str())
        .collect();
    let stale = |what: String| format!("{} is out of date: {what}", path.display());
    if let Some(missing) = run.difference(&plain).next() {
        return Err(stale(format!("it has no dataset {missing}")));
    }
    let kept_apart: BTreeSet<String> = base
        .map_or(&[][..], |b| b.datasets.as_slice())
        .iter()
        .filter(|d| kept_apart(d))
        .map(|d| d.name.to_ascii_lowercase())
        .collect();
    for d in &model.datasets {
        let decided = d.meta.decided_by == DecidedBy::Dovetail;
        match &d.meta.combination {
            None if decided && !from_the_run(&model, d, &run) => {
                return Err(stale(format!(
                    "its dataset {} is no table of this run",
                    d.name
                )));
            }
            Some(c) => {
                if let Some(p) = c.parts.iter().find(|p| !run.contains(p.as_str())) {
                    return Err(stale(format!(
                        "its dataset {} combines {p}, no table of this run",
                        d.name
                    )));
                }
                if decided {
                    if let Some(p) = c
                        .parts
                        .iter()
                        .find(|p| kept_apart.contains(&p.to_ascii_lowercase()))
                    {
                        return Err(stale(format!(
                            "its dataset {} combines {p}, which the explorer decided",
                            d.name
                        )));
                    }
                }
            }
            None => {}
        }
    }
    // The sample pass copied the base's rejections, so one the base no longer holds has
    // been lifted since, and the join it hid was never proposed.
    // Rejections are matched by the join's key: the floats and the name in an entry are
    // evidence, not identity.
    let rejected: BTreeSet<JoinKey<'_>> = base
        .map_or(&[][..], |b| b.meta.rejected.as_slice())
        .iter()
        .map(join_key)
        .collect();
    if let Some(r) = model
        .meta
        .rejected
        .iter()
        .find(|r| !rejected.contains(&join_key(r)))
    {
        return Err(stale(format!(
            "it rejects the join {}, which the current base no longer rejects",
            r.name
        )));
    }
    let rejections = |m: &Model| -> BTreeSet<(String, String)> {
        m.meta
            .rejected_extractions
            .iter()
            .map(|r| (r.dataset.clone(), r.column_path.clone()))
            .collect()
    };
    if rejections(&model) != base.map(rejections).unwrap_or_default() {
        return Err(stale(
            "its rejected extractions are not the current base's".to_string(),
        ));
    }
    let current = base.map(analyst_elements).unwrap_or_default();
    if let Some((what, _)) = analyst_elements(&model)
        .into_iter()
        .find(|(what, held)| !covered(&current, what, held))
    {
        return Err(stale(format!(
            "its {what} was decided by the explorer and the current base does not hold it as it is"
        )));
    }
    Ok(model)
}

/// Whether `d` from `--base` must be kept out of combinations: an explorer's
/// dataset with `combined_into` unset (including one kept apart from a
/// combination), or any explorer-decided extracted dataset (which is not a
/// table of the database). An explorer-decided source part that still carries
/// `combined_into` stays eligible so its combination is not orphaned.
fn kept_apart(d: &Dataset) -> bool {
    d.meta.decided_by == DecidedBy::Analyst
        && (d.meta.combined_into.is_none() || d.meta.extracted_from.is_some())
}

/// Whether `d` is a table of `run`, or was extracted from datasets of `model` that
/// lead to one.
fn from_the_run(model: &Model, d: &Dataset, run: &BTreeSet<&str>) -> bool {
    let mut at = d;
    for _ in 0..=model.datasets.len() {
        if run.contains(at.name.as_str()) {
            return true;
        }
        let Some(from) = &at.meta.extracted_from else {
            return false;
        };
        match model.datasets.iter().find(|p| p.name == from.dataset) {
            Some(parent) => at = parent,
            None => return false,
        }
    }
    false
}

/// Whether the base's analyst elements `current` hold `what` as `held`. An analyst
/// dataset in the base covers every field of that dataset: carry replaces it whole.
fn covered(current: &BTreeMap<Identity, String>, what: &Identity, held: &str) -> bool {
    if current.get(what).map(String::as_str) == Some(held) {
        return true;
    }
    match what {
        Identity::Field(dataset, _) => current.contains_key(&Identity::Dataset(dataset.clone())),
        _ => false,
    }
}

/// What names an element: a dataset, a field of a dataset, or a join by its endpoints
/// and columns.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Identity {
    Dataset(String),
    Field(String, String),
    Join(String, Vec<String>, String, Vec<String>),
}

impl std::fmt::Display for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dataset(d) => write!(f, "dataset {d}"),
            Self::Field(d, n) => write!(f, "field {n} of dataset {d}"),
            Self::Join(from, fc, to, tc) => write!(f, "join {from}{fc:?} -> {to}{tc:?}"),
        }
    }
}

/// The elements of `model` the analyst decided, by identity and as written. A field of
/// an analyst dataset is part of that dataset.
fn analyst_elements(model: &Model) -> BTreeMap<Identity, String> {
    let mut held = BTreeMap::new();
    for d in &model.datasets {
        if d.meta.decided_by == DecidedBy::Analyst {
            held.insert(Identity::Dataset(d.name.clone()), format!("{d:?}"));
            continue;
        }
        for f in &d.fields {
            if f.meta.decided_by == DecidedBy::Analyst {
                let id = Identity::Field(d.name.clone(), f.name.clone());
                held.insert(id, format!("{f:?}"));
            }
        }
    }
    for r in &model.relationships {
        if r.meta.decided_by == DecidedBy::Analyst {
            let id = Identity::Join(
                r.from.clone(),
                r.from_columns.clone(),
                r.to.clone(),
                r.to_columns.clone(),
            );
            // The name is not part of a join's identity, but it is part of how it is written.
            held.insert(id, format!("{r:?}"));
        }
    }
    held
}

#[cfg(test)]
mod tests {
    use super::{has_word, in_passes};
    use std::collections::BTreeSet;

    /// Each item is made once what it reads is made, in any order; a cycle or
    /// a read of nothing never is, and keeps its error.
    #[test]
    fn items_are_made_in_passes_and_a_cycle_is_refused() {
        // (name, what it reads)
        let items = [
            ("reader", Some("middle")),
            ("middle", Some("base")),
            ("base", None),
            ("one", Some("two")),
            ("two", Some("one")),
            ("broken", Some("nothing")),
        ];
        let mut made: BTreeSet<&str> = BTreeSet::new();
        let mut tries = 0;
        let out = in_passes(&items, |(name, reads)| {
            tries += 1;
            match reads {
                Some(r) if !made.contains(r) => Err(format!("{r} does not exist")),
                _ => {
                    made.insert(name);
                    Ok(*name)
                }
            }
        });
        let names: Vec<Result<&str, String>> = out;
        assert_eq!(names[0], Ok("reader"));
        assert_eq!(names[1], Ok("middle"));
        assert_eq!(names[2], Ok("base"));
        assert_eq!(names[3], Err("two does not exist".to_string()));
        assert_eq!(names[4], Err("one does not exist".to_string()));
        assert_eq!(names[5], Err("nothing does not exist".to_string()));
        // Three passes make something, and a fourth makes nothing and stops.
        assert_eq!(tries, 6 + 5 + 4 + 3);
    }

    #[test]
    fn rowid_is_read_only_as_a_word_of_its_own() {
        assert!(has_word("select rowid, x from t", "rowid"));
        assert!(has_word("select t.rowid from t", "rowid"));
        assert!(!has_word("select parent_rowid from t", "rowid"));
        assert!(!has_word("select rowids from t", "rowid"));
        assert!(!has_word("select x from t", "rowid"));
    }
}
