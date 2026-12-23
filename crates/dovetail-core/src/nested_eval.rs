//! nested_eval - score what unpicking proposed against a nested answer key.
//!
//! [`score_nested`] reads an [`UnpickRun`] (the tables it proposed, the columns
//! it neatened) and the [`RoleModel`] the session then got, and compares them
//! with a set's [`NestedKey`] and its role [`AnswerKey`]. [`render_nested`]
//! writes the results as one Markdown table. Everything is sorted, so a
//! committed copy is a record and a change to the scorer shows as a diff.
//! Table names are compared lower-cased on both sides.
//!
//! The matching rules:
//!
//! - A proposed table is an extraction other than an envelope's, which
//!   replaces its table under its own name. It matches a key table when both
//!   unpick the same table from the same set of column paths; a key table
//!   with no paths is a landed table and is not counted. When several
//!   proposals match one key table, the one whose key is right wins, then the
//!   one whose role is right, then the name that sorts first; the rest are
//!   extra.
//! - A key table the answer unpicks from another of its unpicked tables, or
//!   points at one, means the proposal matched to that table, under whatever
//!   name it has in the session. Parents are matched first; when nothing
//!   matched the parent, nothing can match a table unpicked from it. An
//!   envelope the answer unpicks under its own name is the landed table.
//! - A key matches when, after the parent pointer, the proposed key has as
//!   many columns, and the place column (the proposal's
//!   [`Extraction::position_column`], `position` in the answer) is in the
//!   same places. Other names are not compared: the scorer cannot expect the
//!   answer's. A parent with no key in the answer counts as one pointer
//!   column, as the proposal's `parent_row`.
//! - A pointer is right when the extraction reaches the key entry's target
//!   table (its parent, or a [`crate::unpick::Target`]) and the model holds
//!   an accepted relationship from that proposed column to the target table.
//!   A user only gets a join from an accepted edge. Each key pointer uses a
//!   distinct proposed pointing column, so two pointers at one table need two
//!   columns.
//! - A role matches when the model's call for the proposed table's name is
//!   the answer's role for the key table.
//! - A kept column is retained when no extraction of its table that matched
//!   no key table consumes it or a path beneath it; one that was is
//!   over-split. A key may keep a struct and expect a table from beneath it.
//!   An envelope's paths are not checked: the key's table names are the
//!   session's, so an envelope's table is the one its rows replaced, and a
//!   kept column of it is a column of those rows, never the landed column the
//!   envelope read.
//! - A simplified column is right when the run decided that column as
//!   `simplify_or_repack` of the kind the key names.

use std::collections::{BTreeMap, BTreeSet};

use crate::nested_key::{NestedKey, NestedTable};
use crate::relate::EdgeStatus;
use crate::role_eval::PrecisionRecall;
use crate::role_key::AnswerKey;
use crate::roles::RoleModel;
use crate::unpick::{Action, ExtractKind, Extraction, PARENT_ROW};
use crate::unpick_run::UnpickRun;

/// How many times precision counts against recall in [`NestedResult::tables_f`].
pub const TABLE_PRECISION_WEIGHT: f64 = 2.0;

/// The heading the eval record's nested section starts at: the last section
/// of `tests/role-corpus/RESULTS.md`, which the corpus baseline keeps when it
/// rewrites the section before it.
pub const NESTED_HEADING: &str = "# Nested baseline";

/// The place column in an answer's key.
const POSITION: &str = "position";

/// One set's score. Pairs are `(right, of)`.
#[derive(Debug, Clone, PartialEq)]
pub struct NestedResult {
    pub set: String,
    /// Extracted tables, matched by (unpicked table, set of paths).
    pub tables: PrecisionRecall,
    /// F-beta of `tables` with beta squared `1 / TABLE_PRECISION_WEIGHT`;
    /// 1.0 when nothing was proposed or expected.
    pub tables_f: f64,
    /// Kept columns still nested, of all kept.
    pub kept_retained: (usize, usize),
    pub simplified_right: (usize, usize),
    /// Over matched tables.
    pub keys_right: (usize, usize),
    /// Over matched tables' `points_at`: right when the extraction reaches
    /// the target table and the model accepted a relationship from a proposed
    /// column to it, each key pointer using a distinct column.
    pub pointers_right: (usize, usize),
    /// Over matched tables.
    pub roles_right: (usize, usize),
    /// Proposed tables in no key, sorted.
    pub extra_tables: Vec<String>,
    /// Key tables nothing proposed matched, sorted.
    pub missed_tables: Vec<String>,
    /// Kept columns that were extracted, as `table.column`, sorted.
    pub over_split: Vec<String>,
}

/// A proposed table: its name in the session and what it was extracted as.
struct Proposed<'a> {
    name: &'a str,
    extraction: &'a Extraction,
}

fn path_set(paths: &[String]) -> BTreeSet<String> {
    paths.iter().cloned().collect()
}

/// Whether the proposal's key agrees with the answer's.
fn key_right(key: &BTreeMap<String, NestedTable>, t: &NestedTable, e: &Extraction) -> bool {
    let own = e.pointer_columns();
    let parent_cols = t
        .unpicks
        .as_ref()
        .and_then(|u| key.get(&u.table.to_lowercase()))
        .map_or(own.len(), |parent| match parent.key.len() {
            0 if own == [PARENT_ROW] => 1,
            n => n,
        });
    if t.key.len() < parent_cols || e.key.len() < own.len() {
        return false;
    }
    let place = e.position_column();
    let (want, got) = (&t.key[parent_cols..], &e.key[own.len()..]);
    want.len() == got.len()
        && want
            .iter()
            .zip(got)
            .all(|(w, g)| (w == POSITION) == (*g == place))
}

fn role_right(model: &RoleModel, roles: &AnswerKey, key_name: &str, p: &Proposed) -> bool {
    let want = roles.tables.get(&key_name.to_lowercase()).map(|r| r.role);
    let got = model
        .tables
        .iter()
        .find(|c| c.table.to_lowercase() == p.name.to_lowercase())
        .map(|c| c.role);
    want.is_some() && want == got
}

/// How many of `t`'s pointers are right: each needs its own proposed column
/// that the extraction reaches at the target table and the model accepted.
/// `session` gives the session's names of the key's unpicked tables.
fn pointers_right(
    model: &RoleModel,
    session: &SessionNames,
    t: &NestedTable,
    p: &Proposed,
) -> usize {
    let e = p.extraction;
    let mut reached: Vec<(String, String)> = e
        .pointer_columns()
        .into_iter()
        .map(|c| (c, e.parent.to_lowercase()))
        .collect();
    reached.extend(
        e.targets
            .iter()
            .map(|x| (x.column.clone(), x.table.to_lowercase())),
    );
    let mut free: Vec<(String, String)> = reached
        .into_iter()
        .filter(|(column, table)| {
            model.edges.iter().any(|edge| {
                edge.status == EdgeStatus::Accepted
                    && edge.child.table.to_lowercase() == p.name.to_lowercase()
                    && edge.child.column == *column
                    && edge.parent.table.to_lowercase() == *table
            })
        })
        .collect();
    let mut right = 0;
    for ptr in &t.points_at {
        let Some(target) = session_name(session, &ptr.table) else {
            continue;
        };
        if let Some(i) = free.iter().position(|(_, table)| *table == target) {
            free.remove(i);
            right += 1;
        }
    }
    right
}

/// The session's name for each of the key's unpicked tables scored so far,
/// lower-cased: the matched proposal's, or `None` when nothing matched it.
type SessionNames = BTreeMap<String, Option<String>>;

/// The session's name for the key's `table`: a landed table keeps its own.
fn session_name(session: &SessionNames, table: &str) -> Option<String> {
    let table = table.to_lowercase();
    match session.get(&table) {
        Some(name) => name.clone(),
        None => Some(table),
    }
}

/// Score `run` and `model` against `key` and `roles`. The key's landed
/// tables have the session's names; its unpicked tables may have others.
pub fn score_nested(
    run: &UnpickRun,
    model: &RoleModel,
    key: &NestedKey,
    roles: &AnswerKey,
) -> NestedResult {
    let proposed: Vec<Proposed> = run
        .derived
        .iter()
        .filter_map(|d| {
            let e = d.extraction.as_ref()?;
            (e.kind != ExtractKind::Envelope).then_some(Proposed {
                name: d.name.as_str(),
                extraction: e,
            })
        })
        .collect();

    // What the key expects: its extracted tables, by (table, paths).
    let expected: BTreeMap<(String, BTreeSet<String>), &str> = key
        .tables
        .iter()
        .filter_map(|(name, t)| {
            let u = t.unpicks.as_ref().filter(|u| !u.paths.is_empty())?;
            Some(((u.table.to_lowercase(), path_set(&u.paths)), name.as_str()))
        })
        .collect();

    // Group the proposals by what they unpick; the best of a group matches.
    let mut groups: BTreeMap<(String, BTreeSet<String>), Vec<&Proposed>> = BTreeMap::new();
    for p in &proposed {
        let id = (
            p.extraction.parent.to_lowercase(),
            path_set(&p.extraction.paths),
        );
        groups.entry(id).or_default().push(p);
    }

    // Match parents before the tables unpicked from them, whose proposals
    // name the parent's proposal rather than the key's table.
    let unpicked: BTreeSet<String> = expected.values().map(|n| n.to_lowercase()).collect();
    let mut session = SessionNames::new();
    let mut matched: Vec<(&str, &Proposed)> = Vec::new();
    let mut extra_tables: Vec<String> = Vec::new();
    let mut missed_tables: Vec<String> = Vec::new();
    let mut waiting: Vec<_> = expected.into_iter().collect();
    while !waiting.is_empty() {
        let (ready, later): (Vec<_>, Vec<_>) =
            waiting.into_iter().partition(|((from, _), name)| {
                !unpicked.contains(from)
                    || *from == name.to_lowercase()
                    || session.contains_key(from)
            });
        waiting = later;
        if ready.is_empty() {
            // Tables unpicked from one another in a circle: none has a parent.
            missed_tables.extend(waiting.drain(..).map(|(_, name)| name.to_string()));
        }
        for ((from, paths), name) in ready {
            let group = session_name(&session, &from).and_then(|at| groups.remove(&(at, paths)));
            let Some(mut group) = group else {
                missed_tables.push(name.to_string());
                // An envelope's rows replaced its table under its own name,
                // so a table unpicked from it still finds it there.
                let own = name.to_lowercase();
                let landed = (from == own).then_some(from);
                session.insert(own, landed);
                continue;
            };
            let t = &key.tables[name];
            group.sort_by_key(|p| {
                (
                    !key_right(&key.tables, t, p.extraction),
                    !role_right(model, roles, name, p),
                    p.name.to_lowercase(),
                )
            });
            session.insert(name.to_lowercase(), Some(group[0].name.to_lowercase()));
            matched.push((name, group[0]));
            extra_tables.extend(group[1..].iter().map(|p| p.name.to_string()));
        }
    }
    extra_tables.extend(groups.values().flatten().map(|p| p.name.to_string()));
    extra_tables.sort();
    missed_tables.sort();

    let tables = PrecisionRecall {
        true_pos: matched.len(),
        false_pos: extra_tables.len(),
        false_neg: missed_tables.len(),
    };

    // Kept columns: retained unless an extraction the key does not expect
    // consumes them. A key may keep a struct and expect a table from a path
    // beneath it (a kept `bottle`, and a table from `bottle.stable.files`).
    let matched_names: BTreeSet<&str> = matched.iter().map(|(_, p)| p.name).collect();
    let consumed = |table: &str, column: &str| {
        let table = table.to_lowercase();
        let below = format!("{column}.");
        proposed.iter().any(|p| {
            !matched_names.contains(p.name)
                && p.extraction.parent.to_lowercase() == table
                && p.extraction
                    .paths
                    .iter()
                    .any(|path| path == column || path.starts_with(&below))
        })
    };
    let mut over_split: Vec<String> = key
        .kept_nested
        .iter()
        .filter(|k| consumed(&k.table, &k.column))
        .map(|k| format!("{}.{}", k.table.to_lowercase(), k.column))
        .collect();
    over_split.sort();
    let kept_retained = (
        key.kept_nested.len() - over_split.len(),
        key.kept_nested.len(),
    );

    let simplified_right = (
        key.simplified
            .iter()
            .filter(|s| {
                run.decisions.iter().any(|d| {
                    d.table.to_lowercase() == s.table.to_lowercase()
                        && d.column_path == s.column
                        && d.action == Action::SimplifyOrRepack
                        && d.simplify.is_some_and(|k| k.as_str() == s.action)
                })
            })
            .count(),
        key.simplified.len(),
    );

    let mut keys = (0, 0);
    let mut pointers = (0, 0);
    let mut role_hits = (0, 0);
    for (name, p) in &matched {
        let t = &key.tables[*name];
        keys.1 += 1;
        keys.0 += usize::from(key_right(&key.tables, t, p.extraction));
        pointers.1 += t.points_at.len();
        pointers.0 += pointers_right(model, &session, t, p);
        role_hits.1 += 1;
        role_hits.0 += usize::from(role_right(model, roles, name, p));
    }

    NestedResult {
        set: key.name.clone(),
        tables_f: f_beta(&tables),
        tables,
        kept_retained,
        simplified_right,
        keys_right: keys,
        pointers_right: pointers,
        roles_right: role_hits,
        extra_tables,
        missed_tables,
        over_split,
    }
}

/// F-beta with beta squared `1 / TABLE_PRECISION_WEIGHT`: 1.0 when there is
/// nothing to call and nothing called, 0.0 when precision and recall are zero.
fn f_beta(pr: &PrecisionRecall) -> f64 {
    if pr.true_pos + pr.false_pos + pr.false_neg == 0 {
        return 1.0;
    }
    let ratio = |n: usize, d: usize| if d == 0 { 0.0 } else { n as f64 / d as f64 };
    let p = ratio(pr.true_pos, pr.true_pos + pr.false_pos);
    let r = ratio(pr.true_pos, pr.true_pos + pr.false_neg);
    let b2 = 1.0 / TABLE_PRECISION_WEIGHT;
    let denom = b2 * p + r;
    if denom == 0.0 {
        0.0
    } else {
        (1.0 + b2) * p * r / denom
    }
}

fn ratio(n: usize, d: usize) -> String {
    if d == 0 {
        "-".to_string()
    } else {
        format!("{:.2}", n as f64 / d as f64)
    }
}

fn pair((n, d): (usize, usize)) -> String {
    format!("{n}/{d}")
}

fn names(list: &[String]) -> String {
    if list.is_empty() {
        "-".to_string()
    } else {
        list.join(", ")
    }
}

/// A Markdown table, one row per set sorted by name; `-` where nothing was
/// called or expected.
pub fn render_nested(results: &[NestedResult]) -> String {
    let mut sorted: Vec<&NestedResult> = results.iter().collect();
    sorted.sort_by(|a, b| a.set.cmp(&b.set));
    let mut s = String::new();
    s.push_str(
        "| set | tables P / R | F | kept retained | simplified | keys | pointers | roles | extra | missed | over-split |\n",
    );
    s.push_str("|---|---|---|---|---|---|---|---|---|---|---|\n");
    for r in sorted {
        let t = &r.tables;
        s.push_str(&format!(
            "| {} | {} / {} | {:.2} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            r.set,
            ratio(t.true_pos, t.true_pos + t.false_pos),
            ratio(t.true_pos, t.true_pos + t.false_neg),
            r.tables_f,
            pair(r.kept_retained),
            pair(r.simplified_right),
            pair(r.keys_right),
            pair(r.pointers_right),
            pair(r.roles_right),
            names(&r.extra_tables),
            names(&r.missed_tables),
            names(&r.over_split),
        ));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::finetype_ext::TypingSource;
    use crate::nested_key::{KeptAs, KeptNested, Pointer, Simplified, Unpicks};
    use crate::relate::{ColumnRef, Edge, Evidence, RelateRun, Verification};
    use crate::role_key::{ExpectedTable, Role};
    use crate::roles::RoleCall;
    use crate::unpick::{Decision, Scores, SimplifyKind, Target};
    use crate::unpick_run::DerivedTable;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn key_table(
        unpicks: Option<(&str, &[&str])>,
        key: &[&str],
        points: &[(&str, &str)],
    ) -> NestedTable {
        NestedTable {
            from: strings(&["f"]),
            path: "[*]".into(),
            key: strings(key),
            points_at: points
                .iter()
                .map(|(c, t)| Pointer {
                    column: c.to_string(),
                    table: t.to_string(),
                })
                .collect(),
            unpicks: unpicks.map(|(t, p)| Unpicks {
                table: t.into(),
                paths: strings(p),
            }),
        }
    }

    const ITEM_POINTS: &[(&str, &str)] = &[("order_id", "orders"), ("sku", "products")];

    /// Orders (landed), products (landed), items from `items`.
    fn key() -> NestedKey {
        NestedKey {
            name: "shop".into(),
            source: "s".into(),
            tables: BTreeMap::from([
                (
                    "orders".into(),
                    key_table(Some(("orders", &[])), &["order_id"], &[]),
                ),
                (
                    "products".into(),
                    key_table(Some(("products", &[])), &["sku"], &[]),
                ),
                (
                    "order_items".into(),
                    key_table(
                        Some(("orders", &["items"])),
                        &["order_id", "position"],
                        ITEM_POINTS,
                    ),
                ),
            ]),
            kept_nested: vec![KeptNested {
                table: "orders".into(),
                column: "tags".into(),
                kept_as: KeptAs::List,
                why: "plain".into(),
            }],
            simplified: vec![Simplified {
                table: "orders".into(),
                column: "note".into(),
                action: "unwrap_text".into(),
            }],
        }
    }

    fn roles() -> AnswerKey {
        let t = |role| ExpectedTable {
            role,
            why: String::new(),
        };
        AnswerKey {
            name: "shop".into(),
            tables: BTreeMap::from([
                ("orders".into(), t(Role::Event)),
                ("products".into(), t(Role::Entity)),
                ("order_items".into(), t(Role::Bridge)),
            ]),
            folds: Vec::new(),
            combinations: Vec::new(),
        }
    }

    fn extraction(name: &str, paths: &[&str], key: &[&str]) -> Extraction {
        Extraction {
            name: name.into(),
            kind: ExtractKind::ListOfRecords,
            parent: "orders".into(),
            paths: strings(paths),
            key: strings(key),
            parent_key: strings(&["order_id"]),
            pointers: Vec::new(),
            targets: vec![Target {
                column: "sku".into(),
                table: "products".into(),
                key: "sku".into(),
            }],
            item_column: None,
            source_column: None,
            filter: None,
        }
    }

    fn derived(e: Extraction) -> DerivedTable {
        DerivedTable {
            name: e.name.clone(),
            extraction: Some(e),
            sql: crate::unpick_sql::Template {
                text: String::new(),
            },
            numbering: None,
        }
    }

    fn decision(table: &str, path: &str, simplify: Option<SimplifyKind>) -> Decision {
        Decision {
            table: table.into(),
            column_path: path.into(),
            duckdb_type: "VARCHAR".into(),
            action: Action::SimplifyOrRepack,
            extraction: None,
            simplify,
            kept_as: None,
            scores: Scores {
                extract: 0.0,
                simplify: 1.0,
                keep: 0.0,
            },
            evidence: Vec::new(),
            guard: None,
        }
    }

    type EdgeSpec<'a> = (&'a str, &'a str, &'a str, EdgeStatus);

    fn edge(child: &str, column: &str, parent: &str, status: EdgeStatus) -> Edge {
        Edge {
            child: ColumnRef {
                table: child.into(),
                column: column.into(),
            },
            parent: ColumnRef {
                table: parent.into(),
                column: "id".into(),
            },
            evidence: Evidence {
                name_similarity: 0.0,
                semantic_similarity: 0.0,
                value_overlap: 1.0,
                parent_key_likeness: 1.0,
                child_semantic_type: None,
                parent_semantic_type: None,
                semantic_mismatch: false,
                child_distinct: 0,
                parent_distinct: 0,
                parent_total: 0,
                parent_duplicates: 0,
                parent_full_total: 0,
                unpicked: None,
            },
            verification: Verification {
                orphan_count: 0,
                child_total: 0,
                parent_unique: true,
            },
            confidence: 1.0,
            status,
            reason: String::new(),
        }
    }

    fn model(calls: &[(&str, Role)], edges: &[EdgeSpec]) -> RoleModel {
        RoleModel {
            typing: TypingSource::Packages,
            relate: RelateRun {
                edges: Vec::new(),
                descriptor: serde_json::Value::Null,
                measured: Vec::new(),
            },
            tables: calls
                .iter()
                .map(|(t, r)| RoleCall {
                    table: t.to_string(),
                    role: *r,
                    scores: Vec::new(),
                    evidence: Vec::new(),
                    primary_key: Vec::new(),
                    time_field: None,
                    audit_time_fields: Vec::new(),
                    typing: "floor".into(),
                })
                .collect(),
            folds: Vec::new(),
            combinations: Vec::new(),
            carried_keys: Vec::new(),
            edges: edges
                .iter()
                .map(|(c, col, p, s)| edge(c, col, p, *s))
                .collect(),
            unpick: UnpickRun::default(),
        }
    }

    /// The edges of `order_items`, both accepted.
    const ITEM_EDGES: &[EdgeSpec<'static>] = &[
        ("order_items", "order_id", "orders", EdgeStatus::Accepted),
        ("order_items", "sku", "products", EdgeStatus::Accepted),
    ];

    fn run(derived_tables: Vec<DerivedTable>) -> UnpickRun {
        UnpickRun {
            decisions: vec![decision("orders", "note", Some(SimplifyKind::UnwrapText))],
            derived: derived_tables,
            ..UnpickRun::default()
        }
    }

    fn items() -> DerivedTable {
        derived(extraction(
            "order_items",
            &["items"],
            &["order_id", "position"],
        ))
    }

    #[test]
    fn an_exact_run_scores_full() {
        // One key table is extracted and matched: key (order_id, position)
        // against (order_id, position) is right; both points_at entries are
        // reached (the parent, and a target) and accepted; the role agrees.
        let r = score_nested(
            &run(vec![items()]),
            &model(&[("order_items", Role::Bridge)], ITEM_EDGES),
            &key(),
            &roles(),
        );
        assert_eq!(
            (r.tables.true_pos, r.tables.false_pos, r.tables.false_neg),
            (1, 0, 0)
        );
        assert_eq!(r.tables_f, 1.0);
        assert_eq!(r.kept_retained, (1, 1));
        assert_eq!(r.simplified_right, (1, 1));
        assert_eq!(r.keys_right, (1, 1));
        assert_eq!(r.pointers_right, (2, 2));
        assert_eq!(r.roles_right, (1, 1));
        assert!(r.extra_tables.is_empty() && r.missed_tables.is_empty() && r.over_split.is_empty());
    }

    #[test]
    fn an_extra_table_costs_precision_twice() {
        // Matched 1 and one extra: P = 1/2, R = 1, beta^2 = 0.5, so
        // F = 1.5 * 0.5 * 1 / (0.5 * 0.5 + 1) = 0.75 / 1.25 = 0.6. One matched
        // and one missed instead is P = 1, R = 1/2: F = 0.75 / (0.5 + 0.5) = 0.75.
        let mut two = key();
        two.tables.insert(
            "order_notes".into(),
            key_table(Some(("orders", &["notes"])), &["order_id", "position"], &[]),
        );
        let m = model(&[("order_items", Role::Bridge)], ITEM_EDGES);
        let extra = score_nested(
            &run(vec![
                items(),
                derived(extraction("orders_tags", &["tags"], &["order_id", "tag"])),
            ]),
            &m,
            &key(),
            &roles(),
        );
        assert_eq!(extra.extra_tables, ["orders_tags"]);
        assert!((extra.tables_f - 0.6).abs() < 1e-12, "{}", extra.tables_f);
        let missed = score_nested(&run(vec![items()]), &m, &two, &roles());
        assert_eq!(missed.missed_tables, ["order_notes"]);
        assert!(
            (missed.tables_f - 0.75).abs() < 1e-12,
            "{}",
            missed.tables_f
        );
    }

    #[test]
    fn an_over_split_kept_column_is_named() {
        // `tags` is kept in the key; a table consuming `tags` is over-split
        // and, being in no key table, extra.
        let r = score_nested(
            &run(vec![
                items(),
                derived(extraction("orders_tags", &["tags"], &["order_id", "tag"])),
            ]),
            &model(&[("order_items", Role::Bridge)], ITEM_EDGES),
            &key(),
            &roles(),
        );
        assert_eq!(r.over_split, ["orders.tags"]);
        assert_eq!(r.kept_retained, (0, 1));
    }

    #[test]
    fn an_expected_table_beneath_a_kept_struct_is_not_over_split() {
        // The key keeps `shipping` as a struct and expects a table from
        // `shipping.parcels` beneath it: proposing that table matches and
        // retains `shipping`. Another table from beneath it is over-split.
        let mut k = key();
        k.kept_nested.push(KeptNested {
            table: "orders".into(),
            column: "shipping".into(),
            kept_as: KeptAs::Struct,
            why: "a named group".into(),
        });
        k.tables.insert(
            "order_parcels".into(),
            key_table(
                Some(("orders", &["shipping.parcels"])),
                &["order_id", "position"],
                &[],
            ),
        );
        let m = model(&[("order_items", Role::Bridge)], ITEM_EDGES);
        let parcels = derived(extraction(
            "orders_parcels",
            &["shipping.parcels"],
            &["order_id", "position"],
        ));
        let r = score_nested(&run(vec![items(), parcels.clone()]), &m, &k, &roles());
        assert!(r.over_split.is_empty(), "{:?}", r.over_split);
        assert_eq!(r.kept_retained, (2, 2));

        let stops = derived(extraction(
            "orders_stops",
            &["shipping.stops"],
            &["order_id", "position"],
        ));
        let r = score_nested(&run(vec![items(), parcels, stops]), &m, &k, &roles());
        assert_eq!(r.over_split, ["orders.shipping"]);
        assert_eq!(r.extra_tables, ["orders_stops"]);
    }

    #[test]
    fn a_partly_matched_combination_is_a_miss() {
        // The key combines `a` and `b` into one table; proposing `a` alone is
        // no match: one extra, two missed (this and the items table), none right.
        let mut k = key();
        k.tables.insert(
            "order_parts".into(),
            key_table(
                Some(("orders", &["a", "b"])),
                &["order_id", "position"],
                &[],
            ),
        );
        let r = score_nested(
            &run(vec![derived(extraction(
                "orders_a",
                &["a"],
                &["order_id", "position"],
            ))]),
            &model(&[], &[]),
            &k,
            &roles(),
        );
        assert_eq!(
            (r.tables.true_pos, r.tables.false_pos, r.tables.false_neg),
            (0, 1, 2)
        );
        assert_eq!(r.extra_tables, ["orders_a"]);
        assert_eq!(r.missed_tables, ["order_items", "order_parts"]);
        assert_eq!(r.tables_f, 0.0);
    }

    fn items_scored(key_cols: &[&str], answer_key: &[&str]) -> (usize, usize) {
        let mut k = key();
        k.tables.get_mut("order_items").unwrap().key = strings(answer_key);
        score_nested(
            &run(vec![derived(extraction(
                "order_items",
                &["items"],
                key_cols,
            ))]),
            &model(&[("order_items", Role::Bridge)], ITEM_EDGES),
            &k,
            &roles(),
        )
        .keys_right
    }

    #[test]
    fn a_wrong_key_scores_zero_of_one() {
        // Answer (order_id, position): after the pointer it wants the place
        // column. A name in that slot is wrong: 0 of 1.
        assert_eq!(
            items_scored(&["order_id", "sku"], &["order_id", "position"]),
            (0, 1)
        );
        // Answer (order_id, position, sku) wants the place at index 0 of the
        // rest; the proposal has it at index 1: wrong, 0 of 1.
        assert_eq!(
            items_scored(
                &["order_id", "sku", "position"],
                &["order_id", "position", "sku"]
            ),
            (0, 1)
        );
        // A name where the answer has a name is right whatever it is called.
        assert_eq!(
            items_scored(&["order_id", "sku"], &["order_id", "related_sku"]),
            (1, 1)
        );
    }

    #[test]
    fn a_second_round_table_is_keyed_by_its_own_place_column() {
        // Unpicked inside `order_items` (key order_id, position), the child's
        // pointers are order_id and position, so its place column is
        // `position_2`. Against an answer keyed by an item column it is not
        // right; against an answer whose place column is `position` it is.
        let mut e = extraction(
            "item_parts",
            &["parts"],
            &["order_id", "position", "position_2"],
        );
        e.parent = "order_items".into();
        e.parent_key = strings(&["order_id", "position"]);
        e.pointers = strings(&["order_id", "position"]);
        assert_eq!(e.position_column(), "position_2");
        let mut k = key();
        k.tables.insert(
            "item_parts".into(),
            key_table(
                Some(("order_items", &["parts"])),
                &["order_id", "position", "part"],
                &[],
            ),
        );
        let score = |k: &NestedKey| {
            let mut r = run(vec![items(), derived(e.clone())]);
            r.derived[1].extraction = Some(e.clone());
            score_nested(&r, &model(&[], &[]), k, &roles())
        };
        assert_eq!(score(&k).keys_right, (1, 2));
        k.tables.get_mut("item_parts").unwrap().key =
            strings(&["order_id", "position", "position"]);
        assert_eq!(score(&k).keys_right, (2, 2));
    }

    /// The key's `order_items` and, inside it, `item_parts`, which points at
    /// it; and proposals for both under the names dovetail would give them.
    fn two_levels() -> (NestedKey, DerivedTable, DerivedTable) {
        let mut k = key();
        k.tables.insert(
            "item_parts".into(),
            key_table(
                Some(("order_items", &["parts"])),
                &["order_id", "position", "position"],
                &[("order_id", "order_items")],
            ),
        );
        let parent = derived(extraction(
            "orders_items",
            &["items"],
            &["order_id", "position"],
        ));
        let mut e = extraction(
            "orders_items_parts",
            &["parts"],
            &["order_id", "position", "position_2"],
        );
        e.parent = "Orders_Items".into();
        e.parent_key = strings(&["order_id", "position"]);
        e.pointers = strings(&["order_id", "position"]);
        e.targets = Vec::new();
        (k, parent, derived(e))
    }

    #[test]
    fn a_table_unpicked_from_a_renamed_proposal_matches() {
        // The child's proposal names its parent `orders_items`, the key
        // `order_items`: both match, whichever was proposed first, and the
        // child's pointer at its parent is right under the session's name.
        let (k, parent, child) = two_levels();
        let mut a = roles();
        a.tables.insert(
            "item_parts".into(),
            ExpectedTable {
                role: Role::Bridge,
                why: String::new(),
            },
        );
        let m = model(
            &[
                ("orders_items", Role::Bridge),
                ("orders_items_parts", Role::Bridge),
            ],
            &[
                ("orders_items", "order_id", "orders", EdgeStatus::Accepted),
                ("orders_items", "sku", "products", EdgeStatus::Accepted),
                (
                    "orders_items_parts",
                    "order_id",
                    "orders_items",
                    EdgeStatus::Accepted,
                ),
            ],
        );
        for tables in [
            vec![parent.clone(), child.clone()],
            vec![child.clone(), parent.clone()],
        ] {
            let r = score_nested(&run(tables), &m, &k, &a);
            assert!(r.extra_tables.is_empty(), "{:?}", r.extra_tables);
            assert!(r.missed_tables.is_empty(), "{:?}", r.missed_tables);
            assert_eq!(r.tables.true_pos, 2);
            assert_eq!(r.keys_right, (2, 2));
            assert_eq!(r.pointers_right, (3, 3));
            assert_eq!(r.roles_right, (2, 2));
        }
    }

    #[test]
    fn a_table_unpicked_from_an_unmatched_proposal_is_missed() {
        // The parent is proposed from other paths, under the key's own name:
        // it is not the key's table, so neither is the one unpicked from it.
        let (k, _, mut child) = two_levels();
        let parent = derived(extraction(
            "order_items",
            &["other"],
            &["order_id", "position"],
        ));
        child.extraction.as_mut().unwrap().parent = "order_items".into();
        let r = score_nested(&run(vec![parent, child]), &model(&[], &[]), &k, &roles());
        assert_eq!(r.tables.true_pos, 0);
        assert_eq!(r.extra_tables, ["order_items", "orders_items_parts"]);
        assert_eq!(r.missed_tables, ["item_parts", "order_items"]);
    }

    #[test]
    fn a_table_the_key_unpicks_under_its_own_name_reads_the_landed_one() {
        let mut k = key();
        k.tables.insert(
            "installs".into(),
            key_table(
                Some(("installs", &["rows"])),
                &["order_id", "position"],
                &[],
            ),
        );
        let mut e = extraction("installs_rows", &["rows"], &["order_id", "position"]);
        e.parent = "installs".into();
        let r = score_nested(
            &run(vec![items(), derived(e)]),
            &model(&[], &[]),
            &k,
            &roles(),
        );
        assert_eq!(r.tables.true_pos, 2);
        assert!(r.missed_tables.is_empty(), "{:?}", r.missed_tables);
    }

    #[test]
    fn a_table_inside_an_envelope_matches_though_the_envelope_is_no_proposal() {
        // The envelope's rows replace `installs` under its own name and are
        // not a proposal, so the key's `installs` is missed; the table
        // unpicked from those rows, and its pointer at them, are still right.
        let mut k = key();
        k.tables.insert(
            "installs".into(),
            key_table(Some(("installs", &["rows"])), &["order_id"], &[]),
        );
        k.tables.insert(
            "install_parts".into(),
            key_table(
                Some(("installs", &["parts"])),
                &["order_id", "position"],
                &[("order_id", "installs")],
            ),
        );
        let mut envelope = extraction("installs", &["rows"], &["order_id"]);
        envelope.kind = ExtractKind::Envelope;
        envelope.parent = "installs".into();
        let mut parts = extraction("installs_parts", &["parts"], &["order_id", "position"]);
        parts.parent = "installs".into();
        parts.pointers = strings(&["order_id"]);
        parts.targets = Vec::new();
        let r = score_nested(
            &run(vec![derived(envelope), derived(parts)]),
            &model(
                &[],
                &[(
                    "installs_parts",
                    "order_id",
                    "installs",
                    EdgeStatus::Accepted,
                )],
            ),
            &k,
            &roles(),
        );
        assert!(r.extra_tables.is_empty(), "{:?}", r.extra_tables);
        assert_eq!(r.missed_tables, ["installs", "order_items"]);
        assert_eq!(r.tables.true_pos, 1);
        assert_eq!(r.pointers_right, (1, 1));
    }

    #[test]
    fn tables_unpicked_from_one_another_are_missed() {
        let mut k = key();
        for (name, from) in [("a", "b"), ("b", "a")] {
            k.tables.insert(
                name.into(),
                key_table(Some((from, &["x"])), &["order_id", "position"], &[]),
            );
        }
        let r = score_nested(&run(vec![items()]), &model(&[], &[]), &k, &roles());
        assert_eq!(r.missed_tables, ["a", "b"]);
    }

    #[test]
    fn an_unkeyed_parent_is_pointed_at_by_parent_row() {
        // The answer's `orders` has no key; the proposal points by
        // `parent_row`. One pointer column each, so (parent_row, position) is right.
        let mut k = key();
        k.tables.get_mut("orders").unwrap().key = Vec::new();
        k.tables.get_mut("order_items").unwrap().key = strings(&["parent_row", "position"]);
        let mut e = extraction("order_items", &["items"], &["parent_row", "position"]);
        e.parent_key = Vec::new();
        let r = score_nested(
            &run(vec![derived(e)]),
            &model(&[("order_items", Role::Bridge)], ITEM_EDGES),
            &k,
            &roles(),
        );
        assert_eq!(r.keys_right, (1, 1));
    }

    #[test]
    fn a_pointer_the_model_rejected_scores_zero() {
        // The extraction reaches products through `sku`, but the model rejected
        // that edge: the one key pointer is 0 of 1.
        let mut k = key();
        k.tables.get_mut("order_items").unwrap().points_at = vec![Pointer {
            column: "sku".into(),
            table: "products".into(),
        }];
        let r = score_nested(
            &run(vec![items()]),
            &model(
                &[("order_items", Role::Bridge)],
                &[
                    ("order_items", "order_id", "orders", EdgeStatus::Accepted),
                    ("order_items", "sku", "products", EdgeStatus::Rejected),
                ],
            ),
            &k,
            &roles(),
        );
        assert_eq!(r.pointers_right, (0, 1));
    }

    #[test]
    fn two_pointers_at_one_table_need_two_columns() {
        // The key has two pointers at products; the extraction has one column
        // reaching it. The first pointer takes it, the second finds none: 1 of 2.
        let mut k = key();
        k.tables.get_mut("order_items").unwrap().points_at = vec![
            Pointer {
                column: "sku".into(),
                table: "products".into(),
            },
            Pointer {
                column: "alt_sku".into(),
                table: "products".into(),
            },
        ];
        let r = score_nested(
            &run(vec![items()]),
            &model(&[("order_items", Role::Bridge)], ITEM_EDGES),
            &k,
            &roles(),
        );
        assert_eq!(r.pointers_right, (1, 2));
    }

    #[test]
    fn a_wrong_role_scores_zero_of_one() {
        let r = score_nested(
            &run(vec![items()]),
            &model(&[("order_items", Role::Event)], ITEM_EDGES),
            &key(),
            &roles(),
        );
        assert_eq!(r.roles_right, (0, 1));
    }

    #[test]
    fn of_two_proposals_for_one_key_table_the_better_matches() {
        // Two proposals unpick `items`. `a_items` has a wrong key, `b_items` a
        // right one: `b_items` matches although it sorts later, `a_items` is
        // extra. With both keys right, the name that sorts first wins.
        let m = model(
            &[("a_items", Role::Bridge), ("b_items", Role::Bridge)],
            &[
                ("a_items", "order_id", "orders", EdgeStatus::Accepted),
                ("a_items", "sku", "products", EdgeStatus::Accepted),
                ("b_items", "order_id", "orders", EdgeStatus::Accepted),
                ("b_items", "sku", "products", EdgeStatus::Accepted),
            ],
        );
        let wrong = derived(extraction("a_items", &["items"], &["order_id", "sku"]));
        let right = derived(extraction("b_items", &["items"], &["order_id", "position"]));
        let r = score_nested(&run(vec![wrong, right.clone()]), &m, &key(), &roles());
        assert_eq!(r.extra_tables, ["a_items"]);
        assert_eq!(r.keys_right, (1, 1));
        assert_eq!(
            (r.tables.true_pos, r.tables.false_pos, r.tables.false_neg),
            (1, 1, 0)
        );
        let also_right = derived(extraction("a_items", &["items"], &["order_id", "position"]));
        let r = score_nested(&run(vec![right, also_right]), &m, &key(), &roles());
        assert_eq!(r.extra_tables, ["b_items"]);
    }

    #[test]
    fn nothing_proposed_and_nothing_expected_is_perfect_and_renders_dashes() {
        let k = NestedKey {
            name: "flat".into(),
            source: "s".into(),
            tables: BTreeMap::new(),
            kept_nested: Vec::new(),
            simplified: Vec::new(),
        };
        let a = AnswerKey {
            name: "flat".into(),
            tables: BTreeMap::new(),
            folds: Vec::new(),
            combinations: Vec::new(),
        };
        let r = score_nested(&UnpickRun::default(), &model(&[], &[]), &k, &a);
        assert_eq!(r.tables_f, 1.0);
        assert_eq!(r.keys_right, (0, 0));
        let md = render_nested(&[r]);
        assert!(md.contains("| flat | - / - | 1.00 | 0/0 |"), "{md}");
    }

    #[test]
    fn rows_render_sorted_by_set() {
        let mut one = score_nested(
            &UnpickRun::default(),
            &model(&[], &[]),
            &NestedKey {
                name: "zeta".into(),
                source: "s".into(),
                tables: BTreeMap::new(),
                kept_nested: Vec::new(),
                simplified: Vec::new(),
            },
            &AnswerKey {
                name: "zeta".into(),
                tables: BTreeMap::new(),
                folds: Vec::new(),
                combinations: Vec::new(),
            },
        );
        let mut other = one.clone();
        other.set = "alpha".into();
        other.missed_tables = strings(&["t"]);
        other.tables.false_neg = 1;
        one.set = "zeta".into();
        let md = render_nested(&[one, other]);
        let lines: Vec<&str> = md.lines().collect();
        assert!(lines[2].starts_with("| alpha | - / 0.00 |"), "{md}");
        assert!(lines[3].starts_with("| zeta | - / - |"), "{md}");
        assert!(lines[2].contains("| t |"), "{md}");
    }
}
