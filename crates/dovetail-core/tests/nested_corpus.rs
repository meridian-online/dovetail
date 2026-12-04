//! The nested sets of the role corpus: each answer key checked against itself
//! and against the reference SQL that builds its tables, and, when the data is
//! fetched, against the data.
//!
//! `nested_keys_are_consistent` needs no data and runs everywhere.
//! `nested_keys_hold_on_the_data` needs the files `scripts/fetch-role-corpus.sh
//! brewtrend` fetches into `DOVETAIL_CORPUS`; without them it says why and
//! skips. It builds every table with the key's SQL and checks the SQL builds
//! exactly the key's tables, each key is unique and filled, each pointer finds
//! its parent, and each kept column is there. The json extension is installed
//! from DuckDB's repository on the first run, since dovetail's build does not
//! compile it in.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use dovetail_core::nested_key::{consistency_problems, created_tables, load_nested_key, NestedKey};
use dovetail_core::role_key::load_answer_key;

/// The share of a pointer's rows whose value must be a key of its parent.
/// Homebrew's lists name a few packages that are aliases (openssl for
/// openssl@3), live in another tap, or have been removed, so not every one is
/// found.
const MIN_POINTER_SHARE: f64 = 0.9;

fn nested_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/role-corpus/nested")
        .canonicalize()
        .expect("the nested corpus directory")
}

/// Each nested set's stem, its key, and its SQL.
fn nested_sets() -> Vec<(String, NestedKey, String)> {
    let dir = nested_dir();
    let mut sets = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("read the nested directory") {
        let path = entry.expect("directory entry").path();
        if path.extension().is_some_and(|x| x == "json") {
            let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
            let key = load_nested_key(&path).unwrap_or_else(|e| panic!("{e}"));
            let sql = std::fs::read_to_string(dir.join(format!("{stem}.sql")))
                .unwrap_or_else(|e| panic!("{stem}.sql: {e}"));
            sets.push((stem, key, sql));
        }
    }
    sets.sort_by(|a, b| a.0.cmp(&b.0));
    assert!(
        !sets.is_empty(),
        "no nested answer keys in {}",
        dir.display()
    );
    sets
}

#[test]
fn nested_keys_are_consistent() {
    let mut problems = Vec::new();
    for (stem, key, sql) in nested_sets() {
        let path = nested_dir().join(format!("{stem}.json"));
        let roles = load_answer_key(&path).unwrap_or_else(|e| panic!("{e}"));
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
        for p in consistency_problems(&key, &role_tables, &created_tables(&sql)) {
            problems.push(format!("{stem}: {p}"));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn nested_keys_hold_on_the_data() {
    let Some(corpus) = std::env::var_os("DOVETAIL_CORPUS").map(PathBuf::from) else {
        eprintln!("skipping: DOVETAIL_CORPUS is not set; fetch with scripts/fetch-role-corpus.sh brewtrend");
        return;
    };
    let mut problems = Vec::new();
    for (stem, key, sql) in nested_sets() {
        let data = corpus.join(&stem);
        let missing: Vec<&String> = key
            .tables
            .values()
            .flat_map(|t| &t.from)
            .filter(|f| !data.join(f).is_file())
            .collect();
        if !missing.is_empty() {
            eprintln!("skipping {stem}: {} lacks {missing:?}", data.display());
            continue;
        }
        let conn = duckdb::Connection::open_in_memory().expect("an in-memory DuckDB");
        let search_path = data.to_string_lossy().replace('\'', "''");
        conn.execute_batch(&format!(
            "INSTALL json; LOAD json; SET file_search_path = '{search_path}';"
        ))
        .expect("load the json extension");
        conn.execute_batch(&sql)
            .unwrap_or_else(|e| panic!("{stem}.sql: {e}"));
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
                "{stem}.sql builds {:?} beyond the key and lacks {:?}",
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
                if share < MIN_POINTER_SHARE {
                    problems.push(format!(
                        "{stem}.{name}.{} -> {}: only {found} of {pointed} rows find their parent",
                        p.column, p.table
                    ));
                }
            }
        }
        for k in &key.kept_nested {
            let n: i64 = conn
                .query_row(
                    "SELECT count(*) FROM duckdb_columns() WHERE table_name = ? AND column_name = ?",
                    [&k.table, &k.column],
                    |r| r.get(0),
                )
                .expect("read the catalogue");
            if n != 1 {
                problems.push(format!(
                    "{stem}: kept `{}.{}` is not a column",
                    k.table, k.column
                ));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

fn quote(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}
