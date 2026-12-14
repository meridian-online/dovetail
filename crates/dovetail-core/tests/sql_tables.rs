//! The tables dovetail's DuckDB extension returns, read over the retail role
//! fixture and the nested orders fixture: each has the run's rows, and they
//! say what unpicking, `relate` and the role scoring decided.

mod common;

use std::path::{Path, PathBuf};

use dovetail_core::finetype_ext::TypingRequest;
use dovetail_core::roles::{run_path, run_path_with};
use dovetail_core::sql_tables::{Analysis, Cell, SqlTable, SqlType, FUNCTIONS};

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
        // The retail tables hold no nested column, so nothing is unpicked.
        if *name != "dovetail_unpick" {
            assert!(!t.rows.is_empty(), "{name} has no rows");
        }
        assert_cells_fit(name, &t);
    }
    assert!(analysis.table("dovetail_nothing").is_none());
}

/// Every row of `t` has one cell per column, each of its column's type.
fn assert_cells_fit(name: &str, t: &SqlTable) {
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

#[test]
fn enrich_table_matches_columns_and_types() {
    use dovetail_core::sql_tables::{enrich_table_for_path, SqlType};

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
    let db = dir.path().join("work.duckdb");
    duckdb::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "CREATE TABLE jobs (occ VARCHAR);
             INSERT INTO jobs VALUES ('11-1011'), ('13-2011');",
        )
        .unwrap();

    let t = enrich_table_for_path(&db, lake.to_str().unwrap(), TypingRequest::Floor).unwrap();
    assert_eq!(t.rows.len(), 1);
    for row in &t.rows {
        assert_eq!(row.len(), t.columns.len());
        for (cell, (col, ty)) in row.iter().zip(&t.columns) {
            let fits = matches!(
                (cell, ty),
                (Cell::Null, _)
                    | (Cell::Varchar(_), SqlType::Varchar)
                    | (Cell::Bigint(_), SqlType::Bigint)
                    | (Cell::Double(_), SqlType::Double)
                    | (Cell::Boolean(_), SqlType::Boolean)
                    | (Cell::VarcharList(_), SqlType::VarcharList)
            );
            assert!(fits, "dovetail_enrich.{col}: {cell:?} is not {ty:?}");
        }
    }
    assert_eq!(text(&t.rows[0][column(&t, "target_table")]), "bls.soc_2018");
    assert_eq!(text(&t.rows[0][column(&t, "status")]), "confirmed");
}

fn names(t: &SqlTable) -> Vec<&str> {
    t.columns.iter().map(|(n, _)| *n).collect()
}

/// A read-only connection to the DuckDB file at `db`.
fn open_file(db: &Path) -> duckdb::Connection {
    duckdb::Connection::open_with_flags(
        db,
        duckdb::Config::default()
            .access_mode(duckdb::AccessMode::ReadOnly)
            .unwrap(),
    )
    .unwrap()
}

fn count(conn: &duckdb::Connection, sql: &str) -> i64 {
    conn.query_row(&format!("SELECT count(*) FROM ({sql})"), [], |r| r.get(0))
        .unwrap_or_else(|e| panic!("{sql}\n{e}"))
}

/// `got` and `want` hold the same rows, as many of each.
fn assert_same_rows(conn: &duckdb::Connection, got: &str, want: &str) {
    for (a, b) in [(got, want), (want, got)] {
        assert_eq!(
            count(conn, &format!("({a}) EXCEPT ALL ({b})")),
            0,
            "rows of\n{a}\nnot in\n{b}"
        );
    }
    assert_eq!(count(conn, got), count(conn, want));
}

#[test]
fn unpick_table_over_the_orders_fixture() {
    let dir = tempfile::tempdir().unwrap();
    let db = common::nested_orders_db(dir.path());
    let analysis = Analysis::run(&db, TypingRequest::Floor).unwrap();
    let t = analysis.unpick_table();
    assert_eq!(
        names(&t),
        [
            "table_name",
            "column_path",
            "duckdb_type",
            "action",
            "proposed_table",
            "kind",
            "score",
            "extract_score",
            "simplify_score",
            "keep_score",
            "evidence",
            "sql",
            "typing",
        ]
    );
    assert_eq!(t.columns[10].1, SqlType::VarcharList);
    assert_cells_fit("dovetail_unpick", &t);

    // One row per nested column of orders, sorted by path.
    let paths: Vec<(&str, &str)> = t.rows.iter().map(|r| (text(&r[0]), text(&r[1]))).collect();
    assert_eq!(
        paths,
        [
            ("orders", "attributes"),
            ("orders", "billing_contacts"),
            ("orders", "line_items"),
            ("orders", "note"),
            ("orders", "related_skus"),
            ("orders", "shipping_address"),
            ("orders", "tags"),
        ]
    );

    let row = |path: &str| {
        t.rows
            .iter()
            .find(|r| text(&r[1]) == path)
            .unwrap_or_else(|| panic!("no row for {path}"))
    };
    let at = |path: &str, col: &str| row(path)[column(&t, col)].clone();
    let line_items = row("line_items");
    assert_eq!(text(&line_items[column(&t, "action")]), "extract_table");
    assert_eq!(
        text(&line_items[column(&t, "proposed_table")]),
        "orders_line_items"
    );
    assert_eq!(text(&line_items[column(&t, "kind")]), "list_of_records");
    assert_eq!(at("line_items", "score"), at("line_items", "extract_score"));
    assert_eq!(text(&line_items[column(&t, "typing")]), "floor");
    match &line_items[column(&t, "evidence")] {
        Cell::VarcharList(e) => assert!(!e.is_empty()),
        other => panic!("evidence is {other:?}"),
    }

    // The proposed table's SQL runs against the file alone and gives the
    // fixture's line items.
    let conn = open_file(&db);
    let sql = text(&line_items[column(&t, "sql")]).to_string();
    assert_same_rows(
        &conn,
        &format!("SELECT * FROM ({sql})"),
        "SELECT order_id, CAST(position AS INTEGER) AS position, item.sku AS sku,
                item.qty AS qty, item.unit_price AS unit_price
         FROM (SELECT order_id, generate_subscripts(line_items, 1) AS position,
                      unnest(line_items) AS item FROM orders)",
    );
    assert_eq!(count(&conn, &sql), 626);

    // A neatened column's SQL is its expression, which reads the file's
    // table; a kept column has no SQL and no proposed table.
    for path in ["attributes", "billing_contacts", "note"] {
        assert_eq!(text(&at(path, "action")), "simplify_or_repack", "{path}");
        assert_eq!(at(path, "proposed_table"), Cell::Null, "{path}");
        assert_eq!(at(path, "score"), at(path, "simplify_score"), "{path}");
        let expr = text(&at(path, "sql")).to_string();
        assert_eq!(count(&conn, &format!("SELECT {expr} FROM orders")), 200);
    }
    assert_eq!(
        conn.query_row(
            &format!(
                "SELECT {} FROM orders WHERE order_id = 1",
                text(&at("note", "sql"))
            ),
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "Note for order 1"
    );
    for path in ["shipping_address", "tags"] {
        assert_eq!(text(&at(path, "action")), "keep_nested", "{path}");
        assert_eq!(at(path, "proposed_table"), Cell::Null, "{path}");
        assert_eq!(at(path, "sql"), Cell::Null, "{path}");
        assert_eq!(at(path, "score"), at(path, "keep_score"), "{path}");
    }
    assert_eq!(text(&at("tags", "kind")), "list");
    assert_eq!(text(&at("shipping_address", "kind")), "struct");
}

#[test]
fn columns_and_relate_mark_derived_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db = common::nested_orders_db(dir.path());
    let analysis = Analysis::run(&db, TypingRequest::Floor).unwrap();

    let columns = analysis.columns_table();
    assert_eq!(
        *columns.columns.last().unwrap(),
        ("derived", SqlType::Boolean)
    );
    let derived = column(&columns, "derived");
    let flag = |table: &str, col: &str| {
        let r = columns
            .rows
            .iter()
            .find(|r| text(&r[0]) == table && text(&r[1]) == col)
            .unwrap_or_else(|| panic!("no column {table}.{col}"));
        r[derived].clone()
    };
    let items = rows_where(&columns, "table_name", "orders_line_items");
    assert!(!items.is_empty());
    assert!(items.iter().all(|r| r[derived] == Cell::Boolean(true)));
    let customers = rows_where(&columns, "table_name", "customers");
    assert!(!customers.is_empty());
    assert!(customers.iter().all(|r| r[derived] == Cell::Boolean(false)));
    // The rewritten orders is not as the file holds it, so every one of its
    // rows is derived, a column it kept as it was included.
    assert_eq!(flag("orders", "customer_id"), Cell::Boolean(true));
    assert_eq!(flag("orders", "note"), Cell::Boolean(true));

    let relate = analysis.relate_table();
    assert_eq!(
        *relate.columns.last().unwrap(),
        ("derived", SqlType::Boolean)
    );
    let derived = column(&relate, "derived");
    let edge = |ct: &str, cc: &str, pt: &str| {
        relate
            .rows
            .iter()
            .find(|r| text(&r[0]) == ct && text(&r[1]) == cc && text(&r[2]) == pt)
            .unwrap_or_else(|| panic!("no edge {ct}.{cc} -> {pt}"))
    };
    let out_of_items = rows_where(&relate, "child_table", "orders_line_items");
    assert!(!out_of_items.is_empty());
    assert!(out_of_items
        .iter()
        .all(|r| r[derived] == Cell::Boolean(true)));
    // A join with the rewritten orders at one end is derived too.
    let own = edge("orders", "customer_id", "customers");
    assert_eq!(own[derived], Cell::Boolean(true));
    assert_eq!(text(&own[column(&relate, "status")]), "accepted");
    let between_files = relate
        .rows
        .iter()
        .filter(|r| {
            ["customers", "products"].contains(&text(&r[0]))
                && ["customers", "products"].contains(&text(&r[2]))
        })
        .collect::<Vec<_>>();
    assert!(between_files
        .iter()
        .all(|r| r[derived] == Cell::Boolean(false)));

    // What unpicking knew of an edge is in its reason.
    let reason = column(&relate, "reason");
    let parent = edge("orders_related_skus", "order_id", "orders");
    assert!(text(&parent[reason]).starts_with("unpicked from orders"));
    let target = edge("orders_related_skus", "related_sku", "products");
    assert!(text(&target[reason]).ends_with("unpicked from a list of products.sku values"));
    assert!(!text(&own[reason]).contains("unpicked"));
}

/// The table functions and `run_path` take one way in: over a nested
/// database both unpick, and say the same.
#[test]
fn the_nested_tables_are_run_paths() {
    let dir = tempfile::tempdir().unwrap();
    let db = common::nested_orders_db(dir.path());
    let analysis = Analysis::run(&db, TypingRequest::Floor).unwrap();
    let model = run_path(&db, TypingRequest::Floor).unwrap();
    let roles: Vec<(String, Cell)> = analysis
        .roles_table()
        .rows
        .iter()
        .map(|r| (text(&r[0]).to_string(), r[1].clone()))
        .collect();
    let expected: Vec<(String, Cell)> = model
        .tables
        .iter()
        .map(|c| {
            (
                c.table.clone(),
                Cell::Varchar(dovetail_core::sql_tables::role_name(c.role).into()),
            )
        })
        .collect();
    assert_eq!(roles, expected);
    assert!(roles.iter().any(|(t, _)| t == "orders_line_items"));
    assert_eq!(analysis.model.unpick, model.unpick);
    assert_eq!(analysis.relate_table().rows.len(), model.relate.edges.len());
}

#[test]
fn the_retail_tables_gain_only_the_derived_column() {
    let dir = tempfile::tempdir().unwrap();
    let db = retail_db(dir.path());
    let analysis = Analysis::run(&db, TypingRequest::Floor).unwrap();
    let flat = Analysis::run_with(&db, TypingRequest::Floor, false).unwrap();
    let model = run_path_with(&db, TypingRequest::Floor, false).unwrap();

    let columns = analysis.columns_table();
    assert_eq!(
        names(&columns),
        [
            "table_name",
            "column_name",
            "duckdb_type",
            "row_count",
            "non_null",
            "distinct_values",
            "finetype",
            "audit_name",
            "typing",
            "derived",
        ]
    );
    let relate = analysis.relate_table();
    assert_eq!(
        names(&relate),
        [
            "child_table",
            "child_column",
            "parent_table",
            "parent_column",
            "status",
            "confidence",
            "name_similarity",
            "semantic_similarity",
            "value_overlap",
            "parent_key_likeness",
            "child_finetype",
            "parent_finetype",
            "semantic_mismatch",
            "orphan_rows",
            "child_rows",
            "parent_unique",
            "reason",
            "derived",
        ]
    );
    for t in [&columns, &relate] {
        assert!(t
            .rows
            .iter()
            .all(|r| *r.last().unwrap() == Cell::Boolean(false)));
    }
    // Every other cell is what a run that never unpicks gives.
    for name in FUNCTIONS {
        assert_eq!(analysis.table(name), flat.table(name), "{name}");
    }
    assert_eq!(relate.rows.len(), model.relate.edges.len());
    for (row, e) in relate.rows.iter().zip(&model.relate.edges) {
        assert_eq!(text(&row[0]), e.child.table);
        assert_eq!(text(&row[16]), e.reason);
    }
    assert_eq!(columns.rows.len(), analysis.columns.len());
    assert!(analysis.unpick_table().rows.is_empty());
    assert!(analysis.table("dovetail_unpick").unwrap().rows.is_empty());
}

/// A keyless file table with a list: its child points by `parent_row`, the
/// table's row id in the file.
const KEYLESS: &str = "CREATE TABLE events AS SELECT
        i % 5 AS id, 'kind ' || (i % 3) AS label,
        list_transform(range(1 + i % 3), lambda j: {'sku': 's' || (j % 2), 'qty': j % 2, 'note': 'n' || i})
            AS items
    FROM range(40) r(i);";

#[test]
fn a_join_on_parent_row_says_how_the_rows_are_numbered() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("events.duckdb");
    duckdb::Connection::open(&db)
        .unwrap()
        .execute_batch(KEYLESS)
        .unwrap();
    let analysis = Analysis::run(&db, TypingRequest::Floor).unwrap();
    let ddl = analysis
        .derived
        .constraint_ddl(&analysis.model.relate.edges);
    let join = ddl
        .lines()
        .find(|l| l.contains("events_items.parent_row -> events.parent_row"))
        .unwrap_or_else(|| panic!("no parent_row join in\n{ddl}"));
    assert!(join.starts_with("-- "), "{join}");
    assert!(
        join.contains("is the row id of events in the file"),
        "{join}"
    );
    assert!(!ddl.contains("ALTER TABLE \"events_items\""), "{ddl}");

    // The printed view runs against the file, and its parent_row is the
    // file table's row id.
    let conn = duckdb::Connection::open(&db).unwrap();
    conn.execute_batch(&analysis.derived.views_sql()).unwrap();
    let items = count(&conn, "SELECT * FROM events_items");
    assert_eq!(items, count(&conn, "SELECT unnest(items) FROM events"));
    assert_eq!(
        count(
            &conn,
            "SELECT * FROM events_items c
             JOIN (SELECT rowid AS parent_row, * FROM events) p USING (parent_row)
             WHERE CAST(substr(c.note, 2) AS INTEGER) % 5 = p.id"
        ),
        items
    );
}

/// When the nested leaves could not be typed, the decisions say so.
#[test]
fn untyped_leaves_show_on_every_decision() {
    let dir = tempfile::tempdir().unwrap();
    let db = common::nested_orders_db(dir.path());
    let mut analysis = Analysis::run(&db, TypingRequest::Floor).unwrap();
    analysis.model.unpick.leaves_not_typed = Some("no types".into());
    let t = analysis.unpick_table();
    let typing = column(&t, "typing");
    // Seven decisions, then the warning's status row.
    assert_eq!(t.rows.len(), 8);
    assert!(t.rows[..7].iter().all(|r| text(&r[typing]) == "untyped"));
    assert_eq!(text(&t.rows[7][column(&t, "action")]), "failed");
    assert_eq!(
        t.rows[7][column(&t, "evidence")],
        Cell::VarcharList(vec![
            "the nested columns' text leaves were not typed: no types".to_string()
        ])
    );
}

/// When unpicking errors outright, the run relates the tables as they
/// landed: no decision, and every other table as a run that never unpicks.
#[test]
fn a_failed_unpicking_falls_back_to_the_tables_as_they_landed() {
    use dovetail_core::roles::Attached;
    use dovetail_core::unpick_run::{Fault, UnpickOptions};
    let dir = tempfile::tempdir().unwrap();
    let db = common::nested_orders_db(dir.path());
    let opts = UnpickOptions {
        fault: Some(Fault::Fail),
        ..UnpickOptions::default()
    };
    let attached = Attached::open_with(&db, TypingRequest::Floor, true, &opts).unwrap();
    let fallen = Analysis::from_attached(attached).unwrap();
    let flat = Analysis::run_with(&db, TypingRequest::Floor, false).unwrap();
    assert!(flat.unpick_table().rows.is_empty());
    for name in FUNCTIONS {
        if *name != "dovetail_unpick" {
            assert_eq!(fallen.table(name), flat.table(name), "{name}");
        }
    }
    // One status row says unpicking failed, and why.
    let t = fallen.unpick_table();
    assert_cells_fit("dovetail_unpick", &t);
    assert_eq!(t.rows.len(), 1);
    let row = &t.rows[0];
    assert_eq!(text(&row[column(&t, "action")]), "failed");
    match &row[column(&t, "evidence")] {
        Cell::VarcharList(e) => {
            assert_eq!(e.len(), 1);
            assert!(
                e[0].starts_with("unpicking failed, so the tables are related as they landed: ")
            );
        }
        other => panic!("evidence is {other:?}"),
    }
    for (i, cell) in row.iter().enumerate() {
        if ![column(&t, "action"), column(&t, "evidence")].contains(&i) {
            assert_eq!(*cell, Cell::Null, "{}", t.columns[i].0);
        }
    }
    let warnings = fallen.model.unpick.warnings();
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].starts_with("unpicking failed, so the tables are related as they landed: "));
    assert!(fallen
        .model
        .render_summary()
        .contains("\nNested columns:\nwarning: unpicking failed"));

    // A run that stops short makes nothing and says why.
    let opts = UnpickOptions {
        fault: Some(Fault::Stop),
        ..UnpickOptions::default()
    };
    let attached = Attached::open_with(&db, TypingRequest::Floor, true, &opts).unwrap();
    let stopped = Analysis::from_attached(attached).unwrap();
    let t = stopped.unpick_table();
    assert_eq!(t.rows.len(), 1);
    assert_eq!(text(&t.rows[0][column(&t, "action")]), "failed");
    assert_eq!(
        t.rows[0][column(&t, "evidence")],
        Cell::VarcharList(stopped.model.unpick.warnings())
    );
    assert!(stopped.model.unpick.failed.is_some());
    assert!(stopped
        .model
        .render_summary()
        .contains("warning: unpicking stopped short"));

    // A run that stops short after deciding keeps its decisions, then says
    // why in a status row.
    let opts = UnpickOptions {
        fault: Some(Fault::StopLater),
        ..UnpickOptions::default()
    };
    let attached = Attached::open_with(&db, TypingRequest::Floor, true, &opts).unwrap();
    let later = Analysis::from_attached(attached).unwrap();
    let decided = later.model.unpick.decisions.len();
    assert!(decided > 0);
    let warnings = later.model.unpick.warnings();
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0].starts_with("unpicking stopped short"),
        "{warnings:?}"
    );
    let t = later.unpick_table();
    assert_cells_fit("dovetail_unpick", &t);
    assert_eq!(t.rows.len(), decided + 1);
    let action = column(&t, "action");
    assert!(t.rows[..decided]
        .iter()
        .all(|r| text(&r[action]) != "failed"));
    let status = &t.rows[decided];
    assert_eq!(text(&status[action]), "failed");
    assert_eq!(
        status[column(&t, "evidence")],
        Cell::VarcharList(warnings.clone())
    );
    for (i, cell) in status.iter().enumerate() {
        if ![action, column(&t, "evidence")].contains(&i) {
            assert_eq!(*cell, Cell::Null, "{}", t.columns[i].0);
        }
    }
}
