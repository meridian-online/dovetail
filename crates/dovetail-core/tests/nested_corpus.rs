//! The nested sets of the role corpus: each answer key checked against itself
//! and against the reference SQL that builds its tables, and, when the data is
//! fetched, against the data.
//!
//! `nested_keys_are_consistent` needs no data and runs everywhere.
//! `nested_keys_hold_on_the_data` needs the files `scripts/fetch-role-corpus.sh
//! <set>` fetches into `DOVETAIL_CORPUS`; it skips a set without them and says
//! why. It builds every table with the key's SQL and checks the SQL builds
//! exactly the key's tables, each key is unique and filled, each pointer finds
//! its parent, and each kept and simplified column is there. The shared checks
//! live in `common::nested`.

use std::path::{Path, PathBuf};

use dovetail_core::nested_key::{load_nested_key, NestedKey};

mod common;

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
        problems.extend(common::nested::key_consistency_problems(&stem, &path, &sql));
        for (name, t) in &key.tables {
            if t.unpicks.is_none() {
                problems.push(format!("{stem}.{name}: no `unpicks`"));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn nested_keys_hold_on_the_data() {
    let Some(corpus) = std::env::var_os("DOVETAIL_CORPUS").map(PathBuf::from) else {
        eprintln!(
            "skipping: DOVETAIL_CORPUS is not set; fetch with scripts/fetch-role-corpus.sh <set>"
        );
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
        conn.execute_batch(&format!("SET file_search_path = '{search_path}';"))
            .expect("set the search path");
        conn.execute_batch(&sql)
            .unwrap_or_else(|e| panic!("{stem}.sql: {e}"));
        problems.extend(common::nested::key_data_problems(
            &stem,
            &conn,
            &key,
            MIN_POINTER_SHARE,
        ));
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
