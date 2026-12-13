//! The nested orders fixture: its answer key is consistent with itself and
//! with the SQL that builds the answer's tables, and holds on the data that
//! `build.sql` makes.

use std::path::{Path, PathBuf};

use dovetail_core::nested_key::load_nested_key;

mod common;

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/role-fixtures/nested-orders")
}

fn read(name: &str) -> String {
    std::fs::read_to_string(fixture_dir().join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

#[test]
fn the_orders_key_is_consistent() {
    let problems = common::nested::key_consistency_problems(
        "nested-orders",
        &fixture_dir().join("answer-key.json"),
        &read("answer.sql"),
    );
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn the_orders_key_holds_on_its_data() {
    let key = load_nested_key(&fixture_dir().join("answer-key.json")).unwrap();
    let conn = duckdb::Connection::open_in_memory().expect("an in-memory DuckDB");
    conn.execute_batch(&read("build.sql")).expect("build.sql");
    conn.execute_batch(&read("answer.sql")).expect("answer.sql");
    let problems = common::nested::key_data_problems("nested-orders", &conn, &key, 1.0);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn the_bundled_engine_has_json_and_parquet_built_in() {
    let conn = duckdb::Connection::open_in_memory().expect("an in-memory DuckDB");
    let loaded: i64 = conn
        .query_row(
            "SELECT count(*) FROM duckdb_extensions() \
             WHERE extension_name IN ('json', 'parquet') AND loaded",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(loaded, 2, "json and parquet are compiled in and loaded");
    let a: String = conn
        .query_row(
            "SELECT json_extract_string('{\"a\": \"x\"}', '$.a')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(a, "x");
}
