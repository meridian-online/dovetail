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
use crate::unpick_run::{apply, UnpickOptions};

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
/// # Errors
///
/// When the pass is neither sample nor full, `base` cannot be read, the packages cannot be read, or the database cannot be
/// measured.
pub fn run_model(req: &ModelRequest) -> Result<(Model, Vec<String>), ModelError> {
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
                    let session = Session::over(&req.db, &tables, None, SessionTyping::Packages)?;
                    verify_full(proposal, &session)
                }
                Some(Err(why)) => {
                    warnings.push(format!("discovering afresh on the full data: {why}"));
                    discover(req, &tables, typing, None, base.as_ref(), &mut warnings)?
                }
                None => discover(req, &tables, typing, None, base.as_ref(), &mut warnings)?,
            }
        }
        Verified::Sample => discover(
            req,
            &tables,
            typing,
            Some(SAMPLE_ROWS),
            base.as_ref(),
            &mut warnings,
        )?,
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
    tables: &[SourceTable],
    typing: SessionTyping,
    sample: Option<u64>,
    base: Option<&Model>,
    warnings: &mut Vec<String>,
) -> Result<Model, ModelError> {
    let mut session = Session::over(&req.db, tables, sample, typing)?;
    if let (SessionTyping::Request(TypingRequest::Best), TypingSource::Floor { reason }) =
        (typing, &session.typing)
    {
        warnings.push(format!("typing fell back to the floor: {reason}"));
    }
    let unpicked = match req.unpick {
        true => {
            let rejected = base
                .map_or(&[][..], |b| b.meta.rejected_extractions.as_slice())
                .iter()
                .map(|r| (r.dataset.clone(), r.column_path.clone()))
                .collect();
            let run = apply(
                &mut session,
                &UnpickOptions {
                    rejected,
                    ..UnpickOptions::default()
                },
            )?;
            warnings.extend(run.warnings());
            run
        }
        false => Default::default(),
    };
    for d in base.map_or(&[][..], |b| b.datasets.as_slice()) {
        if d.meta.decided_by == DecidedBy::Analyst && d.meta.extracted_from.is_some() {
            if let Err(why) = define_explorers(&session, tables, d) {
                warnings.push(format!(
                    "the explorer's dataset {} is not measured: {why}",
                    d.name
                ));
            }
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

/// Make the analyst's dataset `d` in the session's `src`, as a view of its `source`
/// with the names in it read as the analyst's database names its tables ([`over_file`]).
/// It replaces a table unpicking proposed under its name, but never a source table.
fn define_explorers(s: &Session, tables: &[SourceTable], d: &Dataset) -> Result<(), String> {
    if tables.iter().any(|t| t.name.eq_ignore_ascii_case(&d.name)) {
        return Err("a table of the database has its name".to_string());
    }
    let sql = over_file(s, &d.source).map_err(|e| e.to_string())?;
    s.conn()
        .execute_batch(&format!(
            "CREATE OR REPLACE VIEW {SESSION_PREFIX}{} AS {sql}",
            quote(&d.name)
        ))
        .map_err(|e| format!("its source does not run: {e}"))
}

/// `source`, a query naming tables as the analyst's database names them, as a query
/// the session can run: each table of the attached database the text may name is
/// bound to that table by a common table expression of its own name, without its
/// lineage columns, so the query reads the database whatever the session's own
/// relations are called. A view binds its names where it is created, so `USE` cannot
/// do this for one. A table's `rowid` is carried as a column when the query reads one.
pub(super) fn over_file(s: &Session, source: &str) -> Result<String, EvidenceError> {
    let text = source.to_lowercase();
    let wants_rowid = text.contains("rowid");
    let mut tables: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for c in list_columns(s.conn(), "full")? {
        tables.entry(c.table).or_default().push(c.column);
    }
    let mut ctes = Vec::new();
    for (table, columns) in tables {
        if !text.contains(&table.to_lowercase()) {
            continue;
        }
        let lineage: Vec<String> = columns
            .iter()
            .filter(|c| LINEAGE.contains(&c.as_str()))
            .map(|c| quote(c))
            .collect();
        let exclude = match lineage.is_empty() {
            true => String::new(),
            false => format!(" EXCLUDE ({})", lineage.join(", ")),
        };
        let rowid = match wants_rowid && has_file_rowid(s.conn(), &table)? {
            true => "rowid, ",
            false => "",
        };
        ctes.push(format!(
            "{} AS NOT MATERIALIZED (SELECT {rowid}*{exclude} FROM {FULL_PREFIX}{})",
            quote(&table),
            quote(&table)
        ));
    }
    let body = source.trim().trim_end_matches(';').trim_end();
    let select = format!("SELECT * FROM ({body}) AS {}", quote("dovetail_source"));
    Ok(match ctes.is_empty() {
        true => select,
        false => format!("WITH {} {select}", ctes.join(", ")),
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
/// since changes which tables there are.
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
