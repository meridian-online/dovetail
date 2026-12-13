//! The tables dovetail's DuckDB extension returns, one per table function, as
//! plain columns and rows.
//!
//! The extension in `crates/dovetail-duckdb` only copies these into DuckDB's
//! vectors; what each function returns is decided here, from the same run the
//! `relate` command makes, so the extension and the CLI cannot drift apart.
//! [`Analysis::run`] attaches the database read-only, unpicks its nested
//! columns, measures and types its columns once, and scores the roles; each
//! `*_table` method reads one part of that run.

use std::path::Path;

use crate::combine::Combination;
use crate::derived::DerivedRelations;
use crate::enrich::{
    enrich_path, EnrichError, EnrichOptions, EnrichRun, EnrichSuggestion, LakeSpec,
};
use crate::evidence::{ColumnEvidence, EvidenceError};
use crate::finetype_ext::{TypingRequest, TypingSource};
use crate::relate::Edge;
use crate::role_key::{CombinationKind, Role};
use crate::roles::{Attached, Fold, RoleCall, RoleModel};
use crate::unpick::{Action, Decision};

/// A column's SQL type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlType {
    Varchar,
    Bigint,
    Double,
    Boolean,
    /// `VARCHAR[]`.
    VarcharList,
}

/// One value of a row, of its column's [`SqlType`].
#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    Null,
    Varchar(String),
    Bigint(i64),
    Double(f64),
    Boolean(bool),
    VarcharList(Vec<String>),
}

/// A table function's result: its columns, then its rows in column order.
#[derive(Debug, Clone, PartialEq)]
pub struct SqlTable {
    pub columns: Vec<(&'static str, SqlType)>,
    pub rows: Vec<Vec<Cell>>,
}

/// The table functions, by SQL name, in the order the extension registers them.
pub const FUNCTIONS: &[&str] = &[
    "dovetail_columns",
    "dovetail_relate",
    "dovetail_roles",
    "dovetail_folds",
    "dovetail_combinations",
    "dovetail_unpick",
];

/// One run over a database: its columns' evidence, its role model, and what
/// of it the file does not hold as it is.
pub struct Analysis {
    pub columns: Vec<ColumnEvidence>,
    pub model: RoleModel,
    pub derived: DerivedRelations,
}

impl Analysis {
    /// Attach the DuckDB file at `db` read-only, unpick its nested columns,
    /// and run `relate` and the role scoring over it, as `dovetail relate`
    /// and [`crate::roles::run_path`] do.
    pub fn run(db: &Path, typing: TypingRequest) -> Result<Analysis, EvidenceError> {
        Analysis::run_with(db, typing, true)
    }

    /// [`Analysis::run`], unpicking only when `unpick` is true, as
    /// `dovetail relate --no-unpick` turns it off.
    pub fn run_with(
        db: &Path,
        typing: TypingRequest,
        unpick: bool,
    ) -> Result<Analysis, EvidenceError> {
        Analysis::from_attached(Attached::open(db, typing, unpick)?)
    }

    /// The run over a file already attached (and unpicked, or fallen back to
    /// its tables as they landed; see [`Attached::open_with`]).
    pub fn from_attached(attached: Attached) -> Result<Analysis, EvidenceError> {
        let parts = attached.parts()?;
        let columns = parts.columns.clone();
        let model = attached.roles(parts)?;
        Ok(Analysis {
            columns,
            model,
            derived: attached.derived,
        })
    }

    /// The table the function `name` returns, or `None` for a name not in
    /// [`FUNCTIONS`].
    pub fn table(&self, name: &str) -> Option<SqlTable> {
        Some(match name {
            "dovetail_columns" => self.columns_table(),
            "dovetail_relate" => self.relate_table(),
            "dovetail_roles" => self.roles_table(),
            "dovetail_folds" => self.folds_table(),
            "dovetail_combinations" => self.combinations_table(),
            "dovetail_unpick" => self.unpick_table(),
            _ => return None,
        })
    }

    /// One row per column of the tables the run read: what was measured, the
    /// FineType label when the typing gave one, and whether its table is not
    /// as the file holds it ([`DerivedRelations::relation`]).
    pub fn columns_table(&self) -> SqlTable {
        use SqlType::*;
        SqlTable {
            columns: vec![
                ("table_name", Varchar),
                ("column_name", Varchar),
                ("duckdb_type", Varchar),
                ("row_count", Bigint),
                ("non_null", Bigint),
                ("distinct_values", Bigint),
                ("finetype", Varchar),
                ("audit_name", Boolean),
                ("typing", Varchar),
                ("derived", Boolean),
            ],
            rows: self
                .columns
                .iter()
                .map(|c| {
                    vec![
                        text(&c.table),
                        text(&c.column),
                        text(&c.duckdb_type),
                        Cell::Bigint(c.rows),
                        Cell::Bigint(c.non_null),
                        Cell::Bigint(c.distinct),
                        opt_text(c.label.as_deref()),
                        Cell::Boolean(c.audit_name),
                        text(&typing_name(&self.model.typing)),
                        Cell::Boolean(self.derived.relation(&c.table)),
                    ]
                })
                .collect(),
        }
    }

    /// One row per candidate join between the tables the run read, every
    /// status included: the joins `dovetail relate` reports and writes to the
    /// descriptor's `foreignKeys`. `derived` is true when either end's table
    /// is not as the file holds it.
    pub fn relate_table(&self) -> SqlTable {
        edges_table(&self.model.relate.edges, &self.derived)
    }

    /// One row per dataset, after combining: its role, every role's score, and
    /// the evidence behind the call.
    pub fn roles_table(&self) -> SqlTable {
        use SqlType::*;
        SqlTable {
            columns: vec![
                ("table_name", Varchar),
                ("role", Varchar),
                ("score", Double),
                ("entity", Double),
                ("event", Double),
                ("reference", Double),
                ("bridge", Double),
                ("snapshot", Double),
                ("primary_key", VarcharList),
                ("time_field", Varchar),
                ("audit_time_fields", VarcharList),
                ("evidence", VarcharList),
                ("typing", Varchar),
            ],
            rows: self.model.tables.iter().map(role_row).collect(),
        }
    }

    /// One row per lookup proposed folded into the one table that uses it.
    pub fn folds_table(&self) -> SqlTable {
        use SqlType::*;
        SqlTable {
            columns: vec![
                ("reference", Varchar),
                ("host", Varchar),
                ("child_column", Varchar),
                ("parent_column", Varchar),
                ("struct_column", Varchar),
            ],
            rows: self.model.folds.iter().map(fold_row).collect(),
        }
    }

    /// One row per set of tables proposed combined into one dataset.
    pub fn combinations_table(&self) -> SqlTable {
        use SqlType::*;
        SqlTable {
            columns: vec![
                ("name", Varchar),
                ("kind", Varchar),
                ("parts", VarcharList),
                ("token_column", Varchar),
                ("key", VarcharList),
                ("source_sql", Varchar),
                ("evidence", VarcharList),
            ],
            rows: self
                .model
                .combinations
                .iter()
                .map(combination_row)
                .collect(),
        }
    }

    /// One row per nested column decision of the run, every round, sorted
    /// by table and path: what was done with it, each action's score, the
    /// evidence, and the SQL of what it made (the proposed table's query over
    /// the file's own tables, or the expression neatening the column).
    /// Empty when nothing was unpicked. When unpicking was given up, or
    /// stopped before deciding anything, it is instead one status row:
    /// `action` `failed`, the run's warnings as `evidence`, every other cell
    /// NULL; so a failed run is not mistaken for a file with no nested
    /// column.
    pub fn unpick_table(&self) -> SqlTable {
        use SqlType::*;
        SqlTable {
            columns: vec![
                ("table_name", Varchar),
                ("column_path", Varchar),
                ("duckdb_type", Varchar),
                ("action", Varchar),
                ("proposed_table", Varchar),
                ("kind", Varchar),
                ("score", Double),
                ("extract_score", Double),
                ("simplify_score", Double),
                ("keep_score", Double),
                ("evidence", VarcharList),
                ("sql", Varchar),
                ("typing", Varchar),
            ],
            rows: match self.failed_row() {
                Some(row) => vec![row],
                None => self
                    .model
                    .unpick
                    .decisions
                    .iter()
                    .enumerate()
                    .map(|(i, d)| self.unpick_row(i, d))
                    .collect(),
            },
        }
    }

    /// The status row of a run abandoned, or stopped short before any
    /// decision; `None` for any other run.
    fn failed_row(&self) -> Option<Vec<Cell>> {
        let run = &self.model.unpick;
        let failed = run.abandoned.is_some() || (run.failed.is_some() && run.decisions.is_empty());
        if !failed {
            return None;
        }
        let mut row = vec![Cell::Null; 13];
        row[3] = text("failed");
        row[10] = Cell::VarcharList(run.warnings());
        Some(row)
    }

    /// The row of the run's decision `d`, at `index` among its decisions.
    /// The SQL is the one [`DerivedRelations::of`] read for it, which errs
    /// rather than leave a decision that made something without its SQL.
    fn unpick_row(&self, index: usize, d: &Decision) -> Vec<Cell> {
        let proposed = d
            .extraction
            .as_ref()
            .filter(|_| d.action == Action::ExtractTable);
        let (kind, score) = match d.action {
            Action::ExtractTable => (proposed.map(|x| x.kind.as_str()), d.scores.extract),
            Action::SimplifyOrRepack => (d.simplify.map(|k| k.as_str()), d.scores.simplify),
            Action::KeepNested => (d.kept_as.map(|k| k.as_str()), d.scores.keep),
        };
        let sql = self.derived.decision_sql(index);
        // The leaves' typing, or `untyped` when typing them failed.
        let typing = match &self.model.unpick.leaves_not_typed {
            Some(_) => "untyped",
            None => self.model.unpick.typing.as_str(),
        };
        vec![
            text(&d.table),
            text(&d.column_path),
            text(&d.duckdb_type),
            text(d.action.as_str()),
            opt_text(proposed.map(|x| x.name.as_str())),
            opt_text(kind),
            Cell::Double(score),
            Cell::Double(d.scores.extract),
            Cell::Double(d.scores.simplify),
            Cell::Double(d.scores.keep),
            Cell::VarcharList(d.evidence.clone()),
            opt_text(sql),
            text(typing),
        ]
    }
}

fn edges_table(edges: &[Edge], derived: &DerivedRelations) -> SqlTable {
    use SqlType::*;
    SqlTable {
        columns: vec![
            ("child_table", Varchar),
            ("child_column", Varchar),
            ("parent_table", Varchar),
            ("parent_column", Varchar),
            ("status", Varchar),
            ("confidence", Double),
            ("name_similarity", Double),
            ("semantic_similarity", Double),
            ("value_overlap", Double),
            ("parent_key_likeness", Double),
            ("child_finetype", Varchar),
            ("parent_finetype", Varchar),
            ("semantic_mismatch", Boolean),
            ("orphan_rows", Bigint),
            ("child_rows", Bigint),
            ("parent_unique", Boolean),
            ("reason", Varchar),
            ("derived", Boolean),
        ],
        rows: edges
            .iter()
            .map(|e| {
                vec![
                    text(&e.child.table),
                    text(&e.child.column),
                    text(&e.parent.table),
                    text(&e.parent.column),
                    text(e.status.as_str()),
                    Cell::Double(e.confidence),
                    Cell::Double(e.evidence.name_similarity),
                    Cell::Double(e.evidence.semantic_similarity),
                    Cell::Double(e.evidence.value_overlap),
                    Cell::Double(e.evidence.parent_key_likeness),
                    opt_text(e.evidence.child_semantic_type.as_deref()),
                    opt_text(e.evidence.parent_semantic_type.as_deref()),
                    Cell::Boolean(e.evidence.semantic_mismatch),
                    Cell::Bigint(e.verification.orphan_count),
                    Cell::Bigint(e.verification.child_total),
                    Cell::Boolean(e.verification.parent_unique),
                    text(&e.reason),
                    Cell::Boolean(derived.edge(e)),
                ]
            })
            .collect(),
    }
}

fn role_row(c: &RoleCall) -> Vec<Cell> {
    let score_of = |role: Role| {
        c.scores
            .iter()
            .find(|(r, _)| *r == role)
            .map_or(Cell::Null, |(_, s)| Cell::Double(*s))
    };
    // The chosen role's score; `unclear` wins on no score of its own.
    let score = match c.role {
        Role::Unclear => Cell::Null,
        role => score_of(role),
    };
    vec![
        text(&c.table),
        text(role_name(c.role)),
        score,
        score_of(Role::Entity),
        score_of(Role::Event),
        score_of(Role::Reference),
        score_of(Role::Bridge),
        score_of(Role::Snapshot),
        Cell::VarcharList(c.primary_key.clone()),
        opt_text(c.time_field.as_deref()),
        Cell::VarcharList(c.audit_time_fields.clone()),
        Cell::VarcharList(c.evidence.clone()),
        text(&c.typing),
    ]
}

fn fold_row(f: &Fold) -> Vec<Cell> {
    vec![
        text(&f.reference),
        text(&f.host),
        text(&f.child_column),
        text(&f.parent_column),
        text(&f.struct_column),
    ]
}

fn combination_row(c: &Combination) -> Vec<Cell> {
    vec![
        text(&c.name),
        text(kind_name(c.kind)),
        Cell::VarcharList(c.parts.clone()),
        opt_text(c.token_column.as_ref().map(|t| t.name.as_str())),
        Cell::VarcharList(c.key.clone()),
        text(&c.source_sql),
        Cell::VarcharList(c.evidence.clone()),
    ]
}

/// A role's name as the answer keys and the Ossie model spell it.
pub fn role_name(role: Role) -> &'static str {
    match role {
        Role::Entity => "entity",
        Role::Event => "event",
        Role::Reference => "reference",
        Role::Bridge => "bridge",
        Role::Snapshot => "snapshot",
        Role::Unclear => "unclear",
    }
}

fn kind_name(kind: CombinationKind) -> &'static str {
    match kind {
        CombinationKind::Partition => "partition",
        CombinationKind::Snapshot => "snapshot",
        CombinationKind::Duplicate => "duplicate",
    }
}

/// Run lake enrichment over `db` against `lake` (a path, URL, or
/// `[alias=]path-or-url`) and return the suggestions as a [`SqlTable`] for
/// `dovetail_enrich(db_path, lake)`.
pub fn enrich_table_for_path(
    db: &Path,
    lake: &str,
    typing: TypingRequest,
) -> Result<SqlTable, EnrichError> {
    let spec = LakeSpec::parse(lake)?;
    let run = enrich_path(db, &[spec], &EnrichOptions::default(), typing)?;
    Ok(enrich_table(&run))
}

/// Convert an [`EnrichRun`] into the rows `dovetail_enrich` returns.
pub fn enrich_table(run: &EnrichRun) -> SqlTable {
    use SqlType::*;
    SqlTable {
        columns: vec![
            ("source_table", Varchar),
            ("source_column", Varchar),
            ("source_finetype", Varchar),
            ("source_distinct", Bigint),
            ("lake_alias", Varchar),
            ("target_table", Varchar),
            ("target_column", Varchar),
            ("target_finetype", Varchar),
            ("table_title", Varchar),
            ("sole_key", Boolean),
            ("enrichment_columns", VarcharList),
            ("match_basis", Varchar),
            ("constraint_fit", Double),
            ("sample_distinct", Bigint),
            ("matched_distinct", Bigint),
            ("overlap", Double),
            ("status", Varchar),
            ("join_sql", Varchar),
            ("reason", Varchar),
            ("typing", Varchar),
        ],
        rows: run
            .suggestions
            .iter()
            .map(|s| enrich_row(s, &run.typing))
            .collect(),
    }
}

fn enrich_row(s: &EnrichSuggestion, typing: &str) -> Vec<Cell> {
    vec![
        text(&s.source_table),
        text(&s.source_column),
        opt_text(s.source_finetype.as_deref()),
        Cell::Bigint(s.source_distinct),
        text(&s.lake_alias),
        text(&s.target_table),
        text(&s.target_column),
        opt_text(s.target_finetype.as_deref()),
        opt_text(s.table_title.as_deref()),
        Cell::Boolean(s.sole_key),
        Cell::VarcharList(s.enrichment_columns.clone()),
        text(s.match_basis.as_str()),
        s.constraint_fit.map_or(Cell::Null, Cell::Double),
        Cell::Bigint(i64::try_from(s.sample_distinct).unwrap_or(i64::MAX)),
        Cell::Bigint(i64::try_from(s.matched_distinct).unwrap_or(i64::MAX)),
        Cell::Double(s.overlap),
        text(s.status.as_str()),
        text(&s.join_sql),
        text(&s.reason),
        text(typing),
    ]
}

/// `profiled by <version>`, `floor: <reason>` or `packages`, as the role
/// summary's first line says it.
pub(crate) fn typing_name(t: &TypingSource) -> String {
    match t {
        TypingSource::Profiled {
            extension_version, ..
        } => format!("profiled by {extension_version}"),
        TypingSource::Floor { reason } => format!("floor: {reason}"),
        TypingSource::Packages => "packages".to_string(),
    }
}

fn text(s: &str) -> Cell {
    Cell::Varchar(s.to_string())
}

fn opt_text(s: Option<&str>) -> Cell {
    s.map_or(Cell::Null, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_names_match_their_serialised_form() {
        for role in [
            Role::Entity,
            Role::Event,
            Role::Reference,
            Role::Bridge,
            Role::Snapshot,
            Role::Unclear,
        ] {
            assert_eq!(
                serde_json::to_value(role).unwrap(),
                serde_json::Value::from(role_name(role))
            );
        }
        for kind in [
            CombinationKind::Partition,
            CombinationKind::Snapshot,
            CombinationKind::Duplicate,
        ] {
            assert_eq!(
                serde_json::to_value(kind).unwrap(),
                serde_json::Value::from(kind_name(kind))
            );
        }
        use crate::nested_key::KeptAs;
        for kept in [KeptAs::Struct, KeptAs::List, KeptAs::Map, KeptAs::Variant] {
            assert_eq!(
                serde_json::to_value(kept).unwrap(),
                serde_json::Value::from(kept.as_str())
            );
        }
    }
}
