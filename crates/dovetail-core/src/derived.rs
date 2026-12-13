//! derived: what of an unpicked run is not the explorer's file as it is.
//!
//! Unpicking ([`crate::unpick_run::apply`]) rewrites a session so the tables
//! it proposes exist beside the explorer's, and the explorer's tables it
//! changes are read as rewritten. Discovery then runs over those relations as
//! over any other. The surfaces that report the run (`dovetail relate`'s
//! descriptor and SQL, and the `derived` column of the table functions) must
//! still say which of what they describe the file holds as it is, and how to
//! make the rest: [`DerivedRelations`] holds that, built once per run from
//! the session and its [`UnpickRun`].
//!
//! A run that derived nothing gives an empty [`DerivedRelations`] and reads
//! nothing, so a database with no nested column is described exactly as
//! before.

use std::collections::{BTreeMap, BTreeSet};

use crate::evidence::{list_columns, EvidenceError, Session};
use crate::nested_type::{parse_type, NestedType};
use crate::relate::{accepted, quote, Edge};
use crate::unpick::Decision;
use crate::unpick::{Action, SimplifyKind, PARENT_ROW};
use crate::unpick_run::UnpickRun;
use crate::unpick_sql::{simplify_expr, RowNumbering, Template};

/// The descriptor property marking a resource the file does not hold as it
/// is, holding the file it is made from and its SQL.
pub const DERIVED_PROPERTY: &str = "x-dovetailDerived";

/// A relation unpicking made or rewrote, as the file's own tables make it.
#[derive(Debug, Clone, PartialEq)]
pub struct DerivedRelation {
    pub name: String,
    /// Its query over the file's own tables, each read by its name, so it
    /// runs in a DuckDB opened on the file.
    pub sql: String,
    /// Whether unpicking proposed it; false for an explorer's table it
    /// rewrote under the same name.
    pub proposed: bool,
    /// Whether a table of the file has its name, so no view of that name
    /// can be made beside it.
    pub names_a_file_table: bool,
    /// Whether its columns, names and types in order, are exactly the file
    /// table's of the same name.
    pub schema_is_file: bool,
    /// How its query numbers a keyless parent's rows as [`PARENT_ROW`],
    /// when it does.
    pub numbering: Option<RowNumbering>,
    /// Its columns the file does not hold as they are: all of a proposed
    /// table's, and of a rewritten one, each column it added or changed.
    columns: BTreeSet<String>,
}

/// What of an unpicked session the file does not hold as it is; empty for a
/// run that derived nothing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DerivedRelations {
    /// The file's name, as the descriptor names it.
    database: String,
    tables: BTreeMap<String, DerivedRelation>,
    /// Each decision's SQL, in the run's order: an extracted table's query,
    /// a neatened column's expression, `None` for a column kept nested.
    decisions: Vec<Option<String>>,
    /// Where each neatened column's expression is in `decisions`, by
    /// `(table, column_path)`.
    neatened: BTreeMap<(String, String), usize>,
}

impl DerivedRelations {
    /// Read the session `s` that `run` rewrote: its relations' columns
    /// beside the file's (attached as `"full"`), and each derived relation's
    /// SQL over the file's own names, and each decision's SQL. A run that
    /// derived nothing reads nothing. An extracted table with no derived
    /// relation, or a neatening that cannot be written out, is an error,
    /// never a missing SQL.
    pub fn of(s: &Session, run: &UnpickRun) -> Result<DerivedRelations, EvidenceError> {
        if run.derived.is_empty() {
            if let Some(d) = run
                .decisions
                .iter()
                .find(|d| d.action != Action::KeepNested)
            {
                return Err(made_nothing(d));
            }
            return Ok(DerivedRelations {
                decisions: vec![None; run.decisions.len()],
                ..DerivedRelations::default()
            });
        }
        let mut file: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        for c in list_columns(s.conn(), "full")? {
            file.entry(c.table)
                .or_default()
                .push((c.column, c.duckdb_type));
        }
        let mut session: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        for c in list_columns(s.conn(), "src")? {
            session
                .entry(c.table)
                .or_default()
                .push((c.column, c.duckdb_type));
        }
        let none = Vec::new();
        let mut tables = BTreeMap::new();
        for d in &run.derived {
            let own = file.get(&d.name).unwrap_or(&none);
            let now = session.get(&d.name).unwrap_or(&none);
            let proposed = d.extraction.is_some();
            let columns = now
                .iter()
                .filter(|c| proposed || !own.contains(c))
                .map(|(n, _)| n.clone())
                .collect();
            tables.insert(
                d.name.clone(),
                DerivedRelation {
                    name: d.name.clone(),
                    sql: d.sql.render(&|t| quote(t)),
                    proposed,
                    names_a_file_table: file.contains_key(&d.name),
                    schema_is_file: !proposed && own == now,
                    numbering: d.numbering,
                    columns,
                },
            );
        }
        let mut decisions = Vec::with_capacity(run.decisions.len());
        let mut neatened = BTreeMap::new();
        for d in &run.decisions {
            if d.action == Action::ExtractTable {
                let sql = d
                    .extraction
                    .as_ref()
                    .and_then(|x| tables.get(&x.name))
                    .map(|t: &DerivedRelation| t.sql.clone())
                    .ok_or_else(|| made_nothing(d))?;
                decisions.push(Some(sql));
                continue;
            }
            let Some(kind) = d.simplify.filter(|_| d.action == Action::SimplifyOrRepack) else {
                decisions.push(None);
                continue;
            };
            let fail = |e: String| {
                EvidenceError::Session(format!(
                    "{}.{}: its neatening cannot be written out: {e}",
                    d.table, d.column_path
                ))
            };
            let ty = parse_type(&d.duckdb_type).map_err(|e| fail(e.to_string()))?;
            let path: Vec<String> = d.column_path.split('.').map(str::to_string).collect();
            let keys = match kind {
                SimplifyKind::RepackStruct => {
                    repacked_keys(session.get(&d.table).unwrap_or(&none), &path)
                }
                _ => Vec::new(),
            };
            let expr = simplify_expr(&path, &ty, kind, &keys).map_err(fail)?;
            decisions.push(Some(Template { text: expr }.render(&|_| String::new())));
            neatened.insert(
                (d.table.clone(), d.column_path.clone()),
                decisions.len() - 1,
            );
        }
        Ok(DerivedRelations {
            database: database_name(s.source()),
            tables,
            decisions,
            neatened,
        })
    }

    /// Whether the run derived nothing.
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// The relation `name` unpicking made or rewrote, if it is one.
    pub fn get(&self, name: &str) -> Option<&DerivedRelation> {
        self.tables.get(name)
    }

    /// Every relation unpicking made or rewrote, by name.
    pub fn relations(&self) -> impl Iterator<Item = &DerivedRelation> {
        self.tables.values()
    }

    /// Whether the relation `name` is not as the file holds it: a table
    /// unpicking proposed, an envelope's rows, or a table it rewrote whose
    /// columns are no longer the file table's. The same test marks a
    /// resource derived in the descriptor; the table functions' `derived`
    /// column reads it.
    pub fn relation(&self, name: &str) -> bool {
        self.tables.get(name).is_some_and(|t| !t.schema_is_file)
    }

    /// Whether either end of `e` is a relation not as the file holds it.
    pub fn edge(&self, e: &Edge) -> bool {
        self.relation(&e.child.table) || self.relation(&e.parent.table)
    }

    /// Whether the column `table.column` is not the file's own as it is: a
    /// column of a table unpicking proposed, or one it added to or changed
    /// in a table it rewrote. Finer than [`DerivedRelations::relation`], for
    /// the constraint DDL alone: a join between two columns the file holds
    /// still compiles to a constraint.
    fn column(&self, table: &str, column: &str) -> bool {
        self.tables
            .get(table)
            .is_some_and(|t| t.columns.contains(column))
    }

    /// Whether either end of `e` is a column the file does not hold as it is.
    fn edge_columns(&self, e: &Edge) -> bool {
        self.column(&e.child.table, &e.child.column)
            || self.column(&e.parent.table, &e.parent.column)
    }

    /// The SQL of the run's decision at `index` (in [`UnpickRun::decisions`]
    /// order): the proposed table's query over the file's own tables, or the
    /// expression neatening the column, reading its table's columns; `None`
    /// for a column kept nested.
    pub fn decision_sql(&self, index: usize) -> Option<&str> {
        self.decisions.get(index).and_then(Option::as_deref)
    }

    /// The expression neatening the nested column at `column_path` of
    /// `table`, reading that table's columns, when unpicking neatened it.
    pub fn neatening(&self, table: &str, column_path: &str) -> Option<&str> {
        let i = self
            .neatened
            .get(&(table.to_string(), column_path.to_string()))?;
        self.decision_sql(*i)
    }

    /// Mark each resource of `descriptor` that the file does not hold as it
    /// is: its `path` into the file is removed, and [`DERIVED_PROPERTY`]
    /// carries the file and the SQL that makes it from the file's own
    /// tables. A rewritten table whose columns are still the file table's
    /// keeps its path. Every other resource, and every `foreignKeys` entry,
    /// is left as it is.
    pub fn mark_descriptor(&self, descriptor: &mut serde_json::Value) {
        let Some(resources) = descriptor
            .get_mut("resources")
            .and_then(serde_json::Value::as_array_mut)
        else {
            return;
        };
        for r in resources {
            let Some(t) = r
                .get("name")
                .and_then(serde_json::Value::as_str)
                .and_then(|n| self.tables.get(n))
                .filter(|t| !t.schema_is_file)
            else {
                continue;
            };
            let Some(obj) = r.as_object_mut() else {
                continue;
            };
            obj.remove("path");
            obj.insert(
                DERIVED_PROPERTY.to_string(),
                serde_json::json!({ "database": self.database, "sql": t.sql }),
            );
        }
    }

    /// The SQL that makes each table unpicking proposed as a view over the
    /// file's own tables, sorted by name. Each view reads the file's tables
    /// alone, so they run in any order and alter nothing of the explorer's.
    /// A relation under the name of one of the file's tables (a rewritten
    /// table, or an envelope's rows) is not made, since its view would
    /// replace the explorer's table: its query is printed as a comment.
    pub fn views_sql(&self) -> String {
        let mut out = String::from(
            "-- Generated by dovetail relate: the tables unpicking proposed, as views over the file's own tables\n",
        );
        for t in self.tables.values() {
            if t.names_a_file_table {
                out.push_str(&format!(
                    "-- {} is left as the file holds it; unpicking reads it as:\n",
                    quote(&t.name)
                ));
                for line in t.sql.lines() {
                    out.push_str(&format!("--   {line}\n"));
                }
            } else {
                out.push_str(&format!(
                    "CREATE OR REPLACE VIEW {} AS {};\n",
                    quote(&t.name),
                    t.sql
                ));
            }
        }
        out
    }

    /// Constraint DDL for every accepted edge, in [`crate::relate::constraint_ddl`]'s
    /// order and form, but for an edge with an end the file does not hold
    /// as it is: that is a comment naming the join, since a view takes no
    /// constraint. A join on [`PARENT_ROW`] says whether the numbering is the
    /// file table's row id or made afresh. With nothing derived this is
    /// [`crate::relate::constraint_ddl`] exactly.
    pub fn constraint_ddl(&self, edges: &[Edge]) -> String {
        let mut accepted: Vec<&Edge> = accepted(edges);
        accepted.sort_by(|a, b| a.child.qualified().cmp(&b.child.qualified()));
        // The header is the flat DDL's, byte for byte.
        let mut out =
            String::from("-- Generated by dovetail relate \u{2014} accepted foreign keys\n");
        for e in accepted {
            if !self.edge_columns(e) {
                out.push_str(&e.constraint_ddl());
                out.push('\n');
                continue;
            }
            out.push_str(&format!(
                "-- {} -> {} joins a column unpicking made, which no table of the file holds, so it is not a constraint",
                e.child.qualified(),
                e.parent.qualified()
            ));
            if e.parent.column == PARENT_ROW {
                let numbering = [&e.child.table, &e.parent.table]
                    .iter()
                    .filter_map(|t| self.tables.get(t.as_str()).and_then(|t| t.numbering))
                    .max_by_key(|n| *n == RowNumbering::Afresh);
                match numbering {
                    Some(RowNumbering::Afresh) => out.push_str(&format!(
                        "; {PARENT_ROW} numbers the rows of {} afresh each time they are read, \
                         so the join holds only within one build of the views",
                        e.parent.table
                    )),
                    Some(RowNumbering::Rowid) => out.push_str(&format!(
                        "; {PARENT_ROW} is the row id of {} in the file, the same on every build \
                         while that table is not rewritten",
                        e.parent.table
                    )),
                    None => {}
                }
            }
            out.push('\n');
        }
        out
    }
}

/// The error for a decision that changed its table but whose result the run
/// does not hold.
fn made_nothing(d: &Decision) -> EvidenceError {
    EvidenceError::Session(format!(
        "{}.{}: decided {}, but the run holds no table it made",
        d.table,
        d.column_path,
        d.action.as_str()
    ))
}

/// The field names of the struct a repack made at `path` among `columns`
/// (a table's columns and types): what the repack's keys were.
fn repacked_keys(columns: &[(String, String)], path: &[String]) -> Vec<String> {
    let Some((first, rest)) = path.split_first() else {
        return Vec::new();
    };
    let Some(ty) = columns
        .iter()
        .find(|(n, _)| n == first)
        .and_then(|(_, t)| parse_type(t).ok())
    else {
        return Vec::new();
    };
    let mut at = &ty;
    for p in rest {
        match at {
            NestedType::Struct(fields) => match fields.iter().find(|(n, _)| n == p) {
                Some((_, t)) => at = t,
                None => return Vec::new(),
            },
            _ => return Vec::new(),
        }
    }
    match at {
        NestedType::Struct(fields) => fields.iter().map(|(n, _)| n.clone()).collect(),
        _ => Vec::new(),
    }
}

/// The file's name without its directory, as the descriptor names it.
fn database_name(source: &str) -> String {
    std::path::Path::new(source)
        .file_name()
        .map_or_else(|| source.to_string(), |n| n.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relate::{ColumnRef, EdgeStatus, Evidence, Verification};

    fn edge(child: (&str, &str), parent: (&str, &str)) -> Edge {
        let col = |(t, c): (&str, &str)| ColumnRef {
            table: t.into(),
            column: c.into(),
        };
        Edge {
            child: col(child),
            parent: col(parent),
            evidence: Evidence {
                name_similarity: 1.0,
                semantic_similarity: 0.0,
                value_overlap: 1.0,
                parent_key_likeness: 1.0,
                child_semantic_type: None,
                parent_semantic_type: None,
                semantic_mismatch: false,
                child_distinct: 1,
                parent_distinct: 1,
                parent_total: 1,
                parent_duplicates: 0,
                parent_full_total: 1,
                unpicked: None,
            },
            verification: Verification {
                orphan_count: 0,
                child_total: 1,
                parent_unique: true,
            },
            confidence: 1.0,
            status: EdgeStatus::Accepted,
            reason: String::new(),
        }
    }

    fn relation(name: &str, numbering: Option<RowNumbering>, columns: &[&str]) -> DerivedRelation {
        DerivedRelation {
            name: name.into(),
            sql: "SELECT 1".into(),
            proposed: true,
            names_a_file_table: false,
            schema_is_file: false,
            numbering,
            columns: columns.iter().map(|c| c.to_string()).collect(),
        }
    }

    fn derived(tables: Vec<DerivedRelation>) -> DerivedRelations {
        DerivedRelations {
            database: "db.duckdb".into(),
            tables: tables.into_iter().map(|t| (t.name.clone(), t)).collect(),
            decisions: Vec::new(),
            neatened: BTreeMap::new(),
        }
    }

    #[test]
    fn nothing_derived_is_the_flat_constraint_ddl() {
        let edges = [
            edge(("a", "b_id"), ("b", "id")),
            edge(("c", "a_id"), ("a", "id")),
        ];
        assert_eq!(
            DerivedRelations::default().constraint_ddl(&edges),
            crate::relate::constraint_ddl(&edges)
        );
    }

    #[test]
    fn a_parent_row_numbered_afresh_holds_within_one_build() {
        let d = derived(vec![
            relation("p", Some(RowNumbering::Afresh), &["parent_row", "x"]),
            relation("p_items", Some(RowNumbering::Afresh), &["parent_row", "y"]),
        ]);
        let ddl = d.constraint_ddl(&[
            edge(("p_items", "parent_row"), ("p", "parent_row")),
            edge(("own", "b_id"), ("b", "id")),
        ]);
        let lines: Vec<&str> = ddl.lines().collect();
        assert_eq!(lines.len(), 3, "{ddl}");
        assert!(lines[1].starts_with("ALTER TABLE \"own\""), "{ddl}");
        assert!(lines[2].starts_with("-- p_items.parent_row -> p.parent_row joins"));
        assert!(lines[2].ends_with(
            "parent_row numbers the rows of p afresh each time they are read, \
             so the join holds only within one build of the views"
        ));
    }

    #[test]
    fn a_parent_row_by_row_id_is_the_files() {
        let d = derived(vec![relation(
            "t_items",
            Some(RowNumbering::Rowid),
            &["parent_row", "y"],
        )]);
        let ddl = d.constraint_ddl(&[edge(("t_items", "parent_row"), ("t", "parent_row"))]);
        assert!(
            ddl.contains("parent_row is the row id of t in the file"),
            "{ddl}"
        );
        // A key the parent has is no numbering, and says none.
        let ddl = d.constraint_ddl(&[edge(("t_items", "y"), ("t", "id"))]);
        assert!(ddl
            .lines()
            .nth(1)
            .unwrap()
            .ends_with("so it is not a constraint"));
    }

    #[test]
    fn a_rewritten_table_is_derived_whole_but_its_kept_columns_still_compile() {
        let mut t = relation("orders", None, &["note"]);
        t.proposed = false;
        let d = derived(vec![t]);
        // For the constraints, a column the file holds as it is.
        assert!(d.column("orders", "note"));
        assert!(!d.column("orders", "order_id"));
        assert!(!d.column("customers", "note"));
        assert!(d.edge_columns(&edge(("x", "note_id"), ("orders", "note"))));
        assert!(!d.edge_columns(&edge(("orders", "customer_id"), ("customers", "id"))));
        // For the table functions, the whole relation is not the file's.
        assert!(d.relation("orders"));
        assert!(!d.relation("customers"));
        assert!(d.edge(&edge(("orders", "customer_id"), ("customers", "id"))));
        assert!(!d.edge(&edge(("a", "b_id"), ("customers", "id"))));
        // A rewritten table whose columns are still the file's is the file's.
        let mut same = relation("t", None, &[]);
        same.proposed = false;
        same.schema_is_file = true;
        assert!(!derived(vec![same]).relation("t"));
    }

    #[test]
    fn an_extraction_whose_table_is_missing_is_an_error() {
        use crate::finetype_ext::TypingRequest;
        use crate::unpick_run::{apply, UnpickOptions};
        let build = include_str!("../../../tests/role-fixtures/nested-orders/build.sql");
        let mut s = Session::from_sql(build, TypingRequest::Floor).unwrap();
        let mut run = apply(&mut s, &UnpickOptions::default()).unwrap();
        let whole = DerivedRelations::of(&s, &run).unwrap();
        let line_items = run
            .decisions
            .iter()
            .position(|d| d.column_path == "line_items")
            .unwrap();
        assert!(whole.decision_sql(line_items).unwrap().contains("unnest"));
        run.derived.retain(|d| d.name != "orders_line_items");
        let err = DerivedRelations::of(&s, &run).unwrap_err().to_string();
        assert!(err.contains("orders.line_items"), "{err}");
        // With nothing derived at all, the first decision that changed its
        // table is named.
        run.derived.clear();
        let err = DerivedRelations::of(&s, &run).unwrap_err().to_string();
        assert!(
            err.starts_with("orders.attributes: decided simplify_or_repack"),
            "{err}"
        );
    }
}
