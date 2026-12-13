//! dovetail's DuckDB extension loads into the DuckDB dovetail pins, and each of
//! its table functions returns exactly the rows `sql_tables` gives for the same
//! database. Build it with `scripts/build-extension.sh` and point
//! `DOVETAIL_EXTENSION` at the file it prints to run these.

mod common;

use std::path::{Path, PathBuf};

use dovetail_core::finetype_ext::TypingRequest;
use dovetail_core::sql_tables::{Analysis, Cell, FUNCTIONS};
use duckdb::types::Value;

fn extension() -> Option<PathBuf> {
    let Some(path) = std::env::var_os("DOVETAIL_EXTENSION").map(PathBuf::from) else {
        eprintln!("skipped: set DOVETAIL_EXTENSION to the file scripts/build-extension.sh prints");
        return None;
    };
    assert!(
        path.is_file(),
        "DOVETAIL_EXTENSION names {}, which is not a file",
        path.display()
    );
    Some(path)
}

fn retail_db(dir: &Path) -> PathBuf {
    let sql = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/role-fixtures/retail/build.sql"),
    )
    .unwrap();
    let path = dir.join("retail.duckdb");
    duckdb::Connection::open(&path)
        .unwrap()
        .execute_batch(&sql)
        .unwrap();
    path
}

fn loaded(extension: &Path) -> duckdb::Connection {
    let config = duckdb::Config::default()
        .allow_unsigned_extensions()
        .unwrap();
    let conn = duckdb::Connection::open_in_memory_with_flags(config).unwrap();
    conn.execute_batch(&format!(
        "LOAD '{}'",
        extension.display().to_string().replace('\'', "''")
    ))
    .unwrap();
    conn
}

fn cell(v: Value) -> Cell {
    match v {
        Value::Null => Cell::Null,
        Value::Text(s) => Cell::Varchar(s),
        Value::BigInt(n) => Cell::Bigint(n),
        Value::Double(x) => Cell::Double(x),
        Value::Boolean(b) => Cell::Boolean(b),
        Value::List(items) => Cell::VarcharList(
            items
                .into_iter()
                .map(|i| match i {
                    Value::Text(s) => s,
                    other => panic!("a list item is not text: {other:?}"),
                })
                .collect(),
        ),
        other => panic!("no cell for {other:?}"),
    }
}

#[test]
fn each_function_returns_the_rows_dovetail_computes() {
    let Some(extension) = extension() else { return };
    let dir = tempfile::tempdir().unwrap();
    let conn = loaded(&extension);
    // A flat database, and one whose nested columns are unpicked.
    let retail = retail_db(dir.path());
    let orders = common::nested_orders_db(dir.path());
    for db in [retail, orders] {
        assert_rows_match(&conn, &db);
    }
}

/// Each function over `db` returns exactly the rows `sql_tables` computes.
fn assert_rows_match(conn: &duckdb::Connection, db: &Path) {
    let analysis = Analysis::run(db, TypingRequest::Best).unwrap();
    let path = db.display().to_string().replace('\'', "''");
    for name in FUNCTIONS {
        let expected = analysis.table(name).unwrap();
        let mut stmt = conn
            .prepare(&format!("SELECT * FROM {name}('{path}')"))
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        let mut got: Vec<Vec<Cell>> = Vec::new();
        while let Some(row) = rows.next().unwrap() {
            got.push(
                (0..expected.columns.len())
                    .map(|i| cell(row.get::<_, Value>(i).unwrap()))
                    .collect(),
            );
        }
        let names: Vec<String> = stmt.column_names();
        let want: Vec<String> = expected
            .columns
            .iter()
            .map(|(n, _)| n.to_string())
            .collect();
        assert_eq!(names, want, "{name}'s columns over {path}");
        assert_eq!(got, expected.rows, "{name}'s rows over {path}");
    }
}

#[test]
fn a_missing_file_is_an_error_naming_it() {
    let Some(extension) = extension() else { return };
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.duckdb");
    let conn = loaded(&extension);
    let err = conn
        .execute_batch(&format!(
            "SELECT * FROM dovetail_roles('{}')",
            missing.display()
        ))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("dovetail_roles") && err.contains("missing.duckdb"),
        "{err}"
    );
    let err = conn
        .execute_batch("SELECT * FROM dovetail_roles(NULL)")
        .unwrap_err()
        .to_string();
    assert!(err.contains("the path is NULL"), "{err}");
}

/// A file the process has open is refused: reading it would release the
/// DuckDB lock the process holds on it.
#[test]
fn a_file_this_process_has_open_is_refused() {
    let Some(extension) = extension() else { return };
    let dir = tempfile::tempdir().unwrap();
    let db = retail_db(dir.path());
    let holder = duckdb::Connection::open(&db).unwrap();
    let conn = loaded(&extension);
    let err = conn
        .execute_batch(&format!("SELECT * FROM dovetail_roles('{}')", db.display()))
        .unwrap_err()
        .to_string();
    assert!(err.contains("is open in this process"), "{err}");
    drop(holder);
    conn.execute_batch(&format!("SELECT * FROM dovetail_roles('{}')", db.display()))
        .unwrap();
}

/// With FineType's release and model named, the extension types columns with
/// FineType's profile, as dovetail-core does.
#[test]
fn the_extension_types_with_finetype_when_it_is_named() {
    let Some(extension) = extension() else { return };
    if std::env::var_os("DOVETAIL_FINETYPE_EXTENSION").is_none() {
        eprintln!("skipped: DOVETAIL_FINETYPE_EXTENSION is not set");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = retail_db(dir.path());
    let conn = loaded(&extension);
    let typing: String = conn
        .query_row(
            &format!(
                "SELECT any_value(typing) FROM dovetail_columns('{}')",
                db.display()
            ),
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(typing.starts_with("profiled by finetype "), "{typing}");
}

#[test]
fn enrich_function_returns_the_rows_dovetail_computes() {
    use dovetail_core::sql_tables::enrich_table_for_path;

    let Some(extension) = extension() else { return };
    let dir = tempfile::tempdir().unwrap();
    let lake = dir.path().join("open.duckdb");
    duckdb::Connection::open(&lake)
        .unwrap()
        .execute_batch(
            "CREATE SCHEMA meta;
             CREATE TABLE meta.descriptors (table_name VARCHAR, descriptor JSON);
             CREATE TABLE meta.fields (
                 table_name VARCHAR, column_name VARCHAR, ordinal INTEGER,
                 type VARCHAR, finetype_label VARCHAR, description VARCHAR,
                 constraints JSON, is_key BOOLEAN
             );
             CREATE SCHEMA bls;
             CREATE TABLE bls.soc_2018 (code VARCHAR, title VARCHAR);
             INSERT INTO bls.soc_2018 VALUES ('11-1011', 'Chief Executives'), ('13-2011', 'Accountants');
             INSERT INTO meta.descriptors VALUES (
                 'bls.soc_2018',
                 '{\"title\":\"SOC 2018\",\"resources\":[{\"name\":\"soc_2018\",\"schema\":{\"primaryKey\":\"code\"}}]}'::JSON
             );
             INSERT INTO meta.fields VALUES
                 ('bls.soc_2018', 'code', 0, 'string', 'representation.identifier.numeric_code', 'Code', '{\"pattern\":\"^[0-9]{2}-[0-9]{4}$\",\"minLength\":7,\"maxLength\":7}'::JSON, true),
                 ('bls.soc_2018', 'title', 1, 'string', 'representation.text.plain_text', 'Title', '{}'::JSON, false);",
        )
        .unwrap();
    let db = dir.path().join("jobs.duckdb");
    duckdb::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "CREATE TABLE jobs (occ VARCHAR);
             INSERT INTO jobs VALUES ('11-1011'), ('13-2011');",
        )
        .unwrap();

    let expected = enrich_table_for_path(&db, lake.to_str().unwrap(), TypingRequest::Best).unwrap();
    let conn = loaded(&extension);
    let db_sql = db.display().to_string().replace('\'', "''");
    let lake_sql = lake.display().to_string().replace('\'', "''");
    let mut stmt = conn
        .prepare(&format!(
            "SELECT * FROM dovetail_enrich('{db_sql}', '{lake_sql}')"
        ))
        .unwrap();
    let mut rows = stmt.query([]).unwrap();
    let mut got: Vec<Vec<Cell>> = Vec::new();
    while let Some(row) = rows.next().unwrap() {
        got.push(
            (0..expected.columns.len())
                .map(|i| cell(row.get::<_, Value>(i).unwrap()))
                .collect(),
        );
    }
    let names: Vec<String> = stmt.column_names();
    let want: Vec<String> = expected
        .columns
        .iter()
        .map(|(n, _)| n.to_string())
        .collect();
    assert_eq!(names, want);
    assert_eq!(got, expected.rows);
}
