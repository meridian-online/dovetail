//! nested_eval - score what unpicking proposed against a nested answer key.
//!
//! [`score_nested`] reads an [`UnpickRun`] (the tables it proposed, the columns
//! it neatened) and the [`RoleModel`] the session then got, and compares them
//! with a set's [`NestedKey`] and its role [`AnswerKey`]. [`render_nested`]
//! writes the results as one Markdown table. Everything is sorted, so a
//! committed copy is a record and a change to the scorer shows as a diff.
//!
//! The matching rules:
//!
//! - A proposed table is an extraction other than an envelope's, which
//!   replaces its table under its own name. It matches a key table when both
//!   unpick the same table (case-insensitively) from the same set of column
//!   paths; a key table with no paths is a landed table and is not counted.
//! - A key matches when, after the parent pointer, the proposed key has as
//!   many columns, and each is `position` exactly where the answer's is.
//!   Other names are not compared: the scorer cannot expect the answer's.
//! - A pointer matches by target table: the proposed table's parent, or any
//!   table one of its extraction's targets points at, is the key entry's
//!   `points_at` table. The model's accepted edges are not read.
//! - A role matches when the model's call for the proposed table's name is
//!   the answer's role for the key table.
//! - A kept column is retained when no extraction of its table consumes it or
//!   a path beneath it; one that was is over-split.
//! - A simplified column is right when the run decided that column as
//!   `simplify_or_repack` of the kind the key names.

use std::collections::{BTreeMap, BTreeSet};

use crate::nested_key::NestedKey;
use crate::role_eval::PrecisionRecall;
use crate::role_key::AnswerKey;
use crate::roles::RoleModel;
use crate::unpick::{Action, ExtractKind, Extraction};
use crate::unpick_run::UnpickRun;

/// How many times precision counts against recall in [`NestedResult::tables_f`].
pub const TABLE_PRECISION_WEIGHT: f64 = 2.0;

/// The name of a list's place column, which a key and a proposal both use.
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
    /// Over matched tables' `points_at`, by target table.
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

/// Score `run` and `model` against `key` and `roles`. The key's
/// `unpicks.table` names are the session's table names.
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

    let mut matched: Vec<(&str, &Proposed)> = Vec::new();
    let mut extra_tables = Vec::new();
    let mut called = BTreeSet::new();
    for p in &proposed {
        let id = (
            p.extraction.parent.to_lowercase(),
            path_set(&p.extraction.paths),
        );
        match expected.get(&id) {
            Some(&name) if called.insert(id) => matched.push((name, p)),
            // A second proposal for paths already matched is an extra.
            _ => extra_tables.push(p.name.to_string()),
        }
    }
    let matched_keys: BTreeSet<&str> = matched.iter().map(|(n, _)| *n).collect();
    let mut missed_tables: Vec<String> = expected
        .values()
        .filter(|n| !matched_keys.contains(**n))
        .map(|n| n.to_string())
        .collect();
    extra_tables.sort();
    missed_tables.sort();

    let tables = PrecisionRecall {
        true_pos: matched.len(),
        false_pos: extra_tables.len(),
        false_neg: missed_tables.len(),
    };

    // Kept columns: retained unless an extraction consumes them.
    let consumed = |table: &str, column: &str| {
        let table = table.to_lowercase();
        let below = format!("{column}.");
        proposed.iter().any(|p| {
            p.extraction.parent.to_lowercase() == table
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
        .map(|k| format!("{}.{}", k.table, k.column))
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
                    d.table.to_lowercase() == s.table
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
        let e = p.extraction;

        keys.1 += 1;
        let parent_cols = t
            .unpicks
            .as_ref()
            .and_then(|u| key.tables.get(&u.table))
            .map_or(e.pointer_columns().len(), |parent| parent.key.len());
        let own = e.pointer_columns().len();
        if t.key.len() >= parent_cols && e.key.len() >= own {
            let (want, got) = (&t.key[parent_cols..], &e.key[own..]);
            let same = want.len() == got.len()
                && want
                    .iter()
                    .zip(got)
                    .all(|(w, g)| (w == POSITION) == (g == POSITION));
            keys.0 += usize::from(same);
        }

        let mut reaches: BTreeSet<String> =
            e.targets.iter().map(|x| x.table.to_lowercase()).collect();
        reaches.insert(e.parent.to_lowercase());
        pointers.1 += t.points_at.len();
        pointers.0 += t
            .points_at
            .iter()
            .filter(|ptr| reaches.contains(&ptr.table))
            .count();

        role_hits.1 += 1;
        let want = roles.tables.get(*name).map(|r| r.role);
        let got = model
            .tables
            .iter()
            .find(|c| c.table.to_lowercase() == p.name.to_lowercase())
            .map(|c| c.role);
        role_hits.0 += usize::from(want.is_some() && want == got);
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
    use crate::nested_key::{KeptAs, KeptNested, NestedTable, Pointer, Simplified, Unpicks};
    use crate::relate::RelateRun;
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
                        &[("order_id", "orders"), ("sku", "products")],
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

    fn model(calls: &[(&str, Role)]) -> RoleModel {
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
            edges: Vec::new(),
            unpick: UnpickRun::default(),
        }
    }

    fn run(derived_tables: Vec<DerivedTable>) -> UnpickRun {
        UnpickRun {
            decisions: vec![decision("orders", "note", Some(SimplifyKind::UnwrapText))],
            derived: derived_tables,
            ..UnpickRun::default()
        }
    }

    #[test]
    fn an_exact_run_scores_full() {
        // One key table is extracted and matched: key (order_id, position)
        // against (order_id, position) is right; both points_at entries reach
        // orders (the parent) and products (a target); the bridge role agrees.
        let r = score_nested(
            &run(vec![derived(extraction(
                "order_items",
                &["items"],
                &["order_id", "position"],
            ))]),
            &model(&[("order_items", Role::Bridge)]),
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
        let extra = score_nested(
            &run(vec![
                derived(extraction(
                    "order_items",
                    &["items"],
                    &["order_id", "position"],
                )),
                derived(extraction("orders_tags", &["tags"], &["order_id", "tag"])),
            ]),
            &model(&[("order_items", Role::Bridge)]),
            &key(),
            &roles(),
        );
        assert_eq!(extra.extra_tables, ["orders_tags"]);
        assert!((extra.tables_f - 0.6).abs() < 1e-12, "{}", extra.tables_f);
        let missed = score_nested(
            &run(vec![derived(extraction(
                "order_items",
                &["items"],
                &["order_id", "position"],
            ))]),
            &model(&[("order_items", Role::Bridge)]),
            &two,
            &roles(),
        );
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
                derived(extraction(
                    "order_items",
                    &["items"],
                    &["order_id", "position"],
                )),
                derived(extraction("orders_tags", &["tags"], &["order_id", "tag"])),
            ]),
            &model(&[("order_items", Role::Bridge)]),
            &key(),
            &roles(),
        );
        assert_eq!(r.over_split, ["orders.tags"]);
        assert_eq!(r.kept_retained, (0, 1));
    }

    #[test]
    fn a_partly_matched_combination_is_a_miss() {
        // The key combines `a` and `b` into one table; proposing `a` alone is
        // no match: one extra, one missed, nothing right.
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
            &model(&[]),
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
        let r = score_nested(&UnpickRun::default(), &model(&[]), &k, &a);
        assert_eq!(r.tables_f, 1.0);
        assert_eq!(r.keys_right, (0, 0));
        let md = render_nested(&[r]);
        assert!(md.contains("| flat | - / - | 1.00 | 0/0 |"), "{md}");
    }
}
