//! The checks every nested answer key must pass, whether its tables are built
//! from fetched data (the role corpus) or from a fixture's own SQL.

use std::collections::BTreeSet;
use std::path::Path;

use dovetail_core::nested_key::{consistency_problems, created_tables, load_nested_key, NestedKey};
use dovetail_core::role_key::load_answer_key;

/// What is wrong with the key at `key_path` read against `sql`, the script
/// that builds its tables, needing no data. `stem` names the set in each
/// problem.
pub fn key_consistency_problems(stem: &str, key_path: &Path, sql: &str) -> Vec<String> {
    let key = load_nested_key(key_path).unwrap_or_else(|e| panic!("{e}"));
    let roles = load_answer_key(key_path).unwrap_or_else(|e| panic!("{e}"));
    let mut problems = Vec::new();
    if key.name != stem {
        problems.push(format!("{stem}.json: named `{}`", key.name));
    }
    let role_tables: BTreeSet<String> = roles.tables.keys().cloned().collect();
    for c in &roles.combinations {
        if !role_tables.contains(&c.name) {
            problems.push(format!("{stem}: combination `{}`: no such table", c.name));
        }
    }
    for f in &roles.folds {
        if !role_tables.contains(&f.reference) || !role_tables.contains(&f.into) {
            problems.push(format!(
                "{stem}: fold of `{}` into `{}`: no such table",
                f.reference, f.into
            ));
        }
    }
    for p in consistency_problems(&key, &role_tables, &created_tables(sql)) {
        problems.push(format!("{stem}: {p}"));
    }
    problems
}

/// What is wrong with `key` measured on the tables `conn` holds: it holds
/// exactly the key's tables, each key is unique and filled, each pointer finds
/// its parent on at least `min_pointer_share` of its rows, and each kept and
/// simplified column exists.
pub fn key_data_problems(
    stem: &str,
    conn: &duckdb::Connection,
    key: &NestedKey,
    min_pointer_share: f64,
) -> Vec<String> {
    let mut problems = Vec::new();
    let mut stmt = conn
        .prepare("SELECT lower(table_name) FROM duckdb_tables() WHERE NOT temporary")
        .expect("read the catalogue");
    let built: BTreeSet<String> = stmt
        .query_map([], |r| r.get(0))
        .expect("read the catalogue")
        .collect::<Result<_, _>>()
        .expect("read the catalogue");
    let listed: BTreeSet<String> = key.tables.keys().cloned().collect();
    if built != listed {
        problems.push(format!(
            "{stem}: the SQL builds {:?} beyond the key and lacks {:?}",
            built.difference(&listed).collect::<Vec<_>>(),
            listed.difference(&built).collect::<Vec<_>>()
        ));
    }

    for (name, t) in &key.tables {
        let cols = t
            .key
            .iter()
            .map(|c| quote(c))
            .collect::<Vec<_>>()
            .join(", ");
        let filled = t
            .key
            .iter()
            .map(|c| format!("{} IS NOT NULL", quote(c)))
            .collect::<Vec<_>>()
            .join(" AND ");
        let (rows, distinct, unfilled): (i64, i64, i64) = conn
            .query_row(
                &format!(
                    "SELECT count(*), (SELECT count(*) FROM (SELECT DISTINCT {cols} FROM {t})), \
                     count(*) FILTER (WHERE NOT ({filled})) FROM {t}",
                    t = quote(name)
                ),
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap_or_else(|e| panic!("{stem}.{name}: {e}"));
        eprintln!("{stem}.{name}: {rows} rows");
        if rows == 0 {
            problems.push(format!("{stem}.{name}: no rows"));
        }
        if distinct != rows {
            problems.push(format!(
                "{stem}.{name}: key ({cols}) has {distinct} distinct values over {rows} rows"
            ));
        }
        if unfilled > 0 {
            problems.push(format!(
                "{stem}.{name}: {unfilled} rows with part of the key empty"
            ));
        }
        for p in &t.points_at {
            let parent_key = &key.tables[&p.table].key[0];
            let (pointed, found): (i64, i64) = conn
                .query_row(
                    &format!(
                        "SELECT count(c.{col}), count(p.{pk}) FROM {t} c \
                         LEFT JOIN (SELECT DISTINCT {pk} FROM {parent}) p ON c.{col} = p.{pk}",
                        col = quote(&p.column),
                        pk = quote(parent_key),
                        t = quote(name),
                        parent = quote(&p.table)
                    ),
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap_or_else(|e| panic!("{stem}.{name}.{}: {e}", p.column));
            let share = if pointed == 0 {
                0.0
            } else {
                found as f64 / pointed as f64
            };
            eprintln!(
                "{stem}.{name}.{} -> {}: {found}/{pointed} found ({:.1}%)",
                p.column,
                p.table,
                share * 100.0
            );
            if share < min_pointer_share {
                problems.push(format!(
                    "{stem}.{name}.{} -> {}: only {found} of {pointed} rows find their parent",
                    p.column, p.table
                ));
            }
        }
    }
    let columns = kept_and_simplified(key);
    for (table, column, what) in columns {
        let n: i64 = conn
            .query_row(
                "SELECT count(*) FROM duckdb_columns() WHERE table_name = ? AND column_name = ?",
                [&table, &column],
                |r| r.get(0),
            )
            .expect("read the catalogue");
        if n != 1 {
            problems.push(format!("{stem}: {what} `{table}.{column}` is not a column"));
        }
    }
    problems
}

fn kept_and_simplified(key: &NestedKey) -> Vec<(String, String, &'static str)> {
    let kept = key
        .kept_nested
        .iter()
        .map(|k| (k.table.clone(), k.column.clone(), "kept"));
    let simplified = key
        .simplified
        .iter()
        .map(|s| (s.table.clone(), s.column.clone(), "simplified"));
    kept.chain(simplified).collect()
}

fn quote(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}
