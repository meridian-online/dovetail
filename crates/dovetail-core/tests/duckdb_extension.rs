//! dovetail's DuckDB extension loads into the DuckDB dovetail pins, and each of
//! its table functions returns exactly the rows `sql_tables` gives for the same
//! database. Build it with `scripts/build-extension.sh` and point
//! `DOVETAIL_EXTENSION` at the file it prints to run these.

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
    let db = retail_db(dir.path());
    let conn = loaded(&extension);
    let analysis = Analysis::run(&db, TypingRequest::Best).unwrap();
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
        assert_eq!(names, want, "{name}'s columns");
        assert_eq!(got, expected.rows, "{name}'s rows");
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
