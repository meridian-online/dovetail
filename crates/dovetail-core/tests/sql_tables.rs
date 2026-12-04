//! The tables dovetail's DuckDB extension returns, read over the retail role
//! fixture: each has the run's rows, and they say what `relate` and the role
//! scoring decided.

use std::path::{Path, PathBuf};

use dovetail_core::finetype_ext::TypingRequest;
use dovetail_core::roles::run_path;
use dovetail_core::sql_tables::{Analysis, Cell, SqlTable, FUNCTIONS};

fn retail_db(dir: &Path) -> PathBuf {
    let sql = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/role-fixtures/retail/build.sql"),
    )
    .unwrap();
    let path = dir.join("retail.duckdb");
    let conn = duckdb::Connection::open(&path).unwrap();
    conn.execute_batch(&sql).unwrap();
    path
}

fn column(t: &SqlTable, name: &str) -> usize {
    t.columns
        .iter()
        .position(|(n, _)| *n == name)
        .unwrap_or_else(|| panic!("no column {name}"))
}

fn text(c: &Cell) -> &str {
    match c {
        Cell::Varchar(s) => s,
        other => panic!("not text: {other:?}"),
    }
}

/// The rows whose column `key` is `value`.
fn rows_where<'a>(t: &'a SqlTable, key: &str, value: &str) -> Vec<&'a Vec<Cell>> {
    let i = column(t, key);
    t.rows.iter().filter(|r| text(&r[i]) == value).collect()
}

#[test]
fn every_row_has_one_cell_per_column_of_its_type() {
    let dir = tempfile::tempdir().unwrap();
    let analysis = Analysis::run(&retail_db(dir.path()), TypingRequest::Floor).unwrap();
    for name in FUNCTIONS {
        let t = analysis.table(name).unwrap();
        assert!(!t.rows.is_empty(), "{name} has no rows");
        for row in &t.rows {
            assert_eq!(row.len(), t.columns.len(), "{name}");
            for (cell, (col, ty)) in row.iter().zip(&t.columns) {
                use dovetail_core::sql_tables::SqlType::*;
                let fits = matches!(
                    (cell, ty),
                    (Cell::Null, _)
                        | (Cell::Varchar(_), Varchar)
                        | (Cell::Bigint(_), Bigint)
                        | (Cell::Double(_), Double)
                        | (Cell::Boolean(_), Boolean)
                        | (Cell::VarcharList(_), VarcharList)
                );
                assert!(fits, "{name}.{col}: {cell:?} is not {ty:?}");
            }
        }
    }
    assert!(analysis.table("dovetail_nothing").is_none());
}

#[test]
fn the_tables_say_what_the_run_decided() {
    let dir = tempfile::tempdir().unwrap();
    let db = retail_db(dir.path());
    let analysis = Analysis::run(&db, TypingRequest::Floor).unwrap();
    let model = run_path(&db, TypingRequest::Floor).unwrap();

    // One row per measured column, and one per dataset the roles were scored on.
    let columns = analysis.columns_table();
    assert_eq!(columns.rows.len(), analysis.columns.len());
    assert_eq!(rows_where(&columns, "table_name", "customers").len(), {
        analysis
            .columns
            .iter()
            .filter(|c| c.table == "customers")
            .count()
    });

    let roles = analysis.roles_table();
    let role = column(&roles, "role");
    let called: Vec<(String, String)> = roles
        .rows
        .iter()
        .map(|r| (text(&r[0]).to_string(), text(&r[role]).to_string()))
        .collect();
    let expected: Vec<(String, String)> = model
        .tables
        .iter()
        .map(|c| {
            (
                c.table.clone(),
                serde_json::to_value(c.role)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_string(),
            )
        })
        .collect();
    assert_eq!(called, expected, "the roles are run_path's");
    assert!(called.contains(&("customers".into(), "entity".into())));
    assert!(called.contains(&("transactions".into(), "event".into())));

    // The chosen role's score is its own column's score.
    let score = column(&roles, "score");
    let entity = column(&roles, "entity");
    let customers = &rows_where(&roles, "table_name", "customers")[0];
    assert_eq!(customers[score], customers[entity]);

    let relate = analysis.relate_table();
    assert_eq!(relate.rows.len(), model.relate.edges.len());
    let accepted: Vec<&Vec<Cell>> = rows_where(&relate, "status", "accepted");
    assert!(accepted.iter().any(|r| {
        text(&r[0]) == "transactions"
            && text(&r[1]) == "customer_id"
            && text(&r[2]) == "customers"
            && text(&r[3]) == "customer_id"
    }));

    let folds = analysis.folds_table();
    assert_eq!(folds.rows.len(), model.folds.len());
    assert_eq!(rows_where(&folds, "reference", "categories").len(), 1);

    let combos = analysis.combinations_table();
    let suppliers = &rows_where(&combos, "name", "suppliers")[0];
    assert_eq!(text(&suppliers[column(&combos, "kind")]), "partition");
    assert_eq!(
        suppliers[column(&combos, "parts")],
        Cell::VarcharList(vec!["suppliers_north".into(), "suppliers_south".into()])
    );
}
