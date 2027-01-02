//! Unpicking applied to a session: the nested orders fixture rewritten into
//! its answer with no hand-written decisions, envelopes, keyless parents,
//! taken names, rejections, a second round, a sampled session, and the
//! derived SQL run against the file alone.

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use duckdb::Connection;

use dovetail_core::evidence::{Session, SessionTyping};
use dovetail_core::finetype_ext::{TypingRequest, TypingSource};
use dovetail_core::nested_key::load_nested_key;
use dovetail_core::nested_type::{parse_type, NestedType};
use dovetail_core::packages::SourceTable;
use dovetail_core::relate::{EdgeStatus, Unpicked};
use dovetail_core::role_key::load_answer_key;
use dovetail_core::roles::{run_path_with, run_session};
use dovetail_core::unpick::{Action, ExtractKind, SimplifyKind, PARENT_ROW};
use dovetail_core::unpick_run::{apply, UnpickOptions, UnpickRun, FAILED, HEADER_COLUMN};
use dovetail_core::unpick_sql::RowNumbering;

fn quote(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn fixture(file: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/role-fixtures/nested-orders")
        .join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// A DuckDB file in `dir` named `name`, built by `sql`.
fn file_db(dir: &Path, name: &str, sql: &str) -> PathBuf {
    let path = dir.join(name);
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(sql)
        .unwrap_or_else(|e| panic!("{sql}\n{e}"));
    path
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(&format!("SELECT count(*) FROM ({sql})"), [], |r| r.get(0))
        .unwrap_or_else(|e| panic!("{sql}\n{e}"))
}

/// The column names and types of `relation`, in order.
fn described(conn: &Connection, relation: &str) -> Vec<(String, String)> {
    let mut stmt = conn
        .prepare(&format!("DESCRIBE SELECT * FROM {relation}"))
        .unwrap_or_else(|e| panic!("{relation}\n{e}"));
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

fn names(conn: &Connection, relation: &str) -> Vec<String> {
    described(conn, relation)
        .into_iter()
        .map(|(n, _)| n)
        .collect()
}

/// `got` and `want` hold the same rows, as many of each.
fn assert_same(conn: &Connection, got: &str, want: &str) {
    for (a, b) in [(got, want), (want, got)] {
        let extra = count(conn, &format!("({a}) EXCEPT ALL ({b})"));
        assert_eq!(extra, 0, "rows of\n{a}\nnot in\n{b}");
    }
    assert_eq!(count(conn, got), count(conn, want), "row counts\n{got}");
}

/// The relations of the session's `src.main`, sorted.
fn src_tables(s: &Session) -> Vec<String> {
    let mut stmt = s
        .conn()
        .prepare(
            "SELECT DISTINCT table_name FROM information_schema.columns
             WHERE table_catalog = 'src' AND table_schema = 'main' ORDER BY 1",
        )
        .unwrap();
    let rows = stmt.query_map([], |r| r.get(0)).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

fn src(table: &str) -> String {
    format!("src.main.{}", quote(table))
}

fn decision<'a>(
    run: &'a UnpickRun,
    table: &str,
    path: &str,
) -> &'a dovetail_core::unpick::Decision {
    run.decisions
        .iter()
        .find(|d| d.table == table && d.column_path == path)
        .unwrap_or_else(|| panic!("no decision for {table}.{path}: {:?}", run.decisions))
}

/// The orders fixture written to a file, attached for unpicking.
fn orders_session(dir: &Path, extra: &str) -> (Session, PathBuf) {
    let path = file_db(
        dir,
        "orders.duckdb",
        &format!("{}\n{extra}", fixture("build.sql")),
    );
    (
        Session::attach_unpicked(&path, TypingRequest::Floor).unwrap(),
        path,
    )
}

#[test]
fn the_orders_fixture_unpicks_into_its_answer() {
    let dir = tempfile::tempdir().unwrap();
    let (mut s, _) = orders_session(dir.path(), "");
    let answer = file_db(
        dir.path(),
        "answer.duckdb",
        &format!("{}\n{}", fixture("build.sql"), fixture("answer.sql")),
    );
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let model = run_session(&s).unwrap();

    assert_eq!(
        src_tables(&s),
        [
            "customers",
            "orders",
            "orders_line_items",
            "orders_related_skus",
            "products"
        ]
    );
    let derived: Vec<&str> = run.derived.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(
        derived,
        ["orders", "orders_line_items", "orders_related_skus"]
    );
    assert!(s.is_derived("orders_line_items") && !s.is_derived("customers"));

    // The parent: two lists gone, three columns neatened, two kept as loaded.
    let conn = s.conn();
    let orders = described(conn, &src("orders"));
    let loaded = described(conn, "\"full\".main.orders");
    let type_of = |cols: &[(String, String)], name: &str| {
        cols.iter()
            .find(|(n, _)| n == name)
            .map(|(_, t)| t.clone())
            .unwrap_or_else(|| panic!("no column {name} in {cols:?}"))
    };
    let column_names: Vec<&str> = orders.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        column_names,
        [
            "order_id",
            "customer_id",
            "placed_at",
            "shipping_address",
            "tags",
            "attributes",
            "billing_contacts",
            "note"
        ]
    );
    match parse_type(&type_of(&orders, "attributes")).unwrap() {
        NestedType::Struct(fields) => {
            let keys: BTreeSet<&str> = fields.iter().map(|(n, _)| n.as_str()).collect();
            assert_eq!(
                keys,
                BTreeSet::from(["channel", "colour", "gift", "promo", "size", "source"])
            );
        }
        other => panic!("attributes is {other:?}"),
    }
    assert!(matches!(
        parse_type(&type_of(&orders, "billing_contacts")).unwrap(),
        NestedType::Struct(_)
    ));
    assert_eq!(type_of(&orders, "note"), "VARCHAR");
    for kept in ["shipping_address", "tags"] {
        assert_eq!(type_of(&orders, kept), type_of(&loaded, kept), "{kept}");
    }

    // Every derived table holds the answer's rows.
    conn.execute_batch(&format!(
        "ATTACH '{}' AS answer (READ_ONLY)",
        answer.display()
    ))
    .unwrap();
    for table in ["orders_line_items", "orders_related_skus"] {
        assert_eq!(
            names(conn, &src(table)),
            names(conn, &format!("answer.main.{table}")),
            "{table}"
        );
        assert_same(
            conn,
            &format!("SELECT * FROM {}", src(table)),
            &format!("SELECT * FROM answer.main.{table}"),
        );
    }
    assert_eq!(
        count(conn, &format!("SELECT * FROM {}", src("orders_line_items"))),
        626
    );
    // The repacked struct's fields are sorted and the answer's are not, so
    // orders is compared field by field.
    let flat = "SELECT order_id, customer_id, placed_at, shipping_address, tags,
                       attributes.colour, attributes.size, attributes.gift, attributes.channel,
                       attributes.promo, attributes.source, billing_contacts, note FROM ";
    assert_same(
        conn,
        &format!("{flat} {}", src("orders")),
        &format!("{flat} answer.main.orders"),
    );

    // Roles and joins over the result, against the answer key: each derived
    // table's role and primary key, and every pointer it names measured.
    let key_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/role-fixtures/nested-orders/answer-key.json");
    let roles = load_answer_key(&key_path).unwrap();
    let nested = load_nested_key(&key_path).unwrap();
    for (table, expected) in &roles.tables {
        let call = model
            .tables
            .iter()
            .find(|t| &t.table == table)
            .unwrap_or_else(|| panic!("no role for {table}"));
        assert_eq!(call.role, expected.role, "{table}: {:?}", call.evidence);
        assert_eq!(call.primary_key, nested.tables[table].key, "{table}");
    }
    let edge = |ct: &str, cc: &str, pt: &str, pc: &str| {
        model
            .edges
            .iter()
            .find(|e| {
                (e.child.table.as_str(), e.child.column.as_str()) == (ct, cc)
                    && (e.parent.table.as_str(), e.parent.column.as_str()) == (pt, pc)
            })
            .unwrap_or_else(|| panic!("{ct}.{cc} -> {pt}.{pc} was not measured"))
    };
    for (table, t) in &nested.tables {
        for p in &t.points_at {
            let e = edge(table, &p.column, &p.table, &nested.tables[&p.table].key[0]);
            assert_eq!(
                e.status,
                EdgeStatus::Accepted,
                "{table}.{}: {}",
                p.column,
                e.reason
            );
        }
    }
    // What unpicking knew carries each derived table's pointers: the parent
    // pointer by construction, the target by its own term.
    let parent = edge("orders_related_skus", "order_id", "orders", "order_id");
    assert_eq!(parent.evidence.unpicked, Some(Unpicked::Parent));
    assert_eq!(parent.confidence, 1.0);
    let target = edge("orders_related_skus", "related_sku", "products", "sku");
    assert_eq!(target.evidence.unpicked, Some(Unpicked::Target));
    assert!(target
        .reason
        .ends_with("unpicked from a list of products.sku values"));
    // An edge between the explorer's own tables carries nothing of it.
    let own = edge("orders", "customer_id", "customers", "customer_id");
    assert_eq!(own.evidence.unpicked, None);
    // Kept and neatened columns have their text leaves typed by the floor.
    assert_eq!(run.typing, "floor");
    let emails = run
        .nested_types
        .get(&("orders".to_string(), "billing_contacts".to_string()))
        .unwrap_or_else(|| panic!("{:?}", run.nested_types));
    assert_eq!(
        emails.get("email").map(String::as_str),
        Some("identity.person.email")
    );
    assert!(run.nested_types.keys().all(|(t, c)| t == "orders"
        && ["shipping_address", "tags", "attributes", "billing_contacts"].contains(&c.as_str())));
    // The evidence of the run is in the session.
    let rows: i64 = conn
        .query_row(
            "SELECT count(*) FROM memory.main.nested_evidence",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 7);
}

/// The retail fixture, flat, as a file.
fn retail_db(dir: &Path) -> PathBuf {
    file_db(dir, "retail.duckdb", &common::retail_build_sql())
}

#[test]
fn a_flat_database_is_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = retail_db(dir.path());
    let mut s = Session::attach_unpicked(&path, TypingRequest::Floor).unwrap();
    let before = src_tables(&s);
    assert_eq!(
        apply(&mut s, &UnpickOptions::default()).unwrap(),
        UnpickRun::default()
    );
    assert_eq!(src_tables(&s), before);
    assert!(before.iter().all(|t| !s.is_derived(t)));

    let with = run_path_with(&path, TypingRequest::Floor, true).unwrap();
    let without = run_path_with(&path, TypingRequest::Floor, false).unwrap();
    assert_eq!(with.unpick, UnpickRun::default());
    assert_eq!(with.render_summary(), without.render_summary());
    assert_eq!(
        serde_json::to_string(&with.relate.descriptor).unwrap(),
        serde_json::to_string(&without.relate.descriptor).unwrap()
    );
    assert!(with.render_summary().lines().count() > 10);
}

/// One row: a little metadata and one long list of results.
const ENVELOPE: &str = "CREATE TABLE t AS SELECT
         CAST({'total': 60} AS STRUCT(total INTEGER)) AS meta,
         CAST(list_transform(range(60), lambda i: {'id': i, 'name': 'n' || i})
              AS STRUCT(id INTEGER, name VARCHAR)[]) AS results;";

#[test]
fn a_one_row_envelope_becomes_its_rows() {
    let mut s = Session::from_sql(ENVELOPE, TypingRequest::Floor).unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let d = decision(&run, "t", "results");
    assert_eq!(d.action, Action::ExtractTable, "{:?}", d.evidence);
    assert_eq!(d.extraction.as_ref().unwrap().kind, ExtractKind::Envelope);
    // The folded column is decided where it lives after the rewrite.
    assert_eq!(
        decision(&run, "t", "header.meta").action,
        Action::KeepNested
    );
    let conn = s.conn();
    assert_eq!(names(conn, &src("t")), ["id", "name", HEADER_COLUMN]);
    assert_eq!(count(conn, &format!("SELECT * FROM {}", src("t"))), 60);
    assert_same(
        conn,
        &format!("SELECT id, name, header.meta.total FROM {}", src("t")),
        "SELECT CAST(i AS INTEGER), 'n' || i, 60 FROM range(60) r(i)",
    );
    assert_eq!(src_tables(&s), ["t"]);
}

/// Each `(table, path)` decided once in `run`.
fn assert_each_path_decided_once(run: &UnpickRun) {
    let mut seen = BTreeSet::new();
    for d in &run.decisions {
        assert!(
            seen.insert((d.table.clone(), d.column_path.clone())),
            "{}.{} is decided twice: {:#?}",
            d.table,
            d.column_path,
            run.decisions
        );
    }
}

/// An envelope whose elements have a field named as an outer column (`meta`)
/// or as the envelope's own list (`items`): the folded outer column is
/// decided where it lives after the rewrite, under the header, and the
/// element's field where it lives, each once.
#[test]
fn an_element_field_named_as_an_outer_column_is_decided_apart() {
    let mut s = Session::from_sql(
        "CREATE TABLE t AS SELECT {'total': 60, 'page': 1} AS meta,
             list_transform(range(60), lambda i: {
                 'id': i, 'meta': {'tag': 'a' || (i % 4), 'lang': 'en'}}) AS results;",
        TypingRequest::Floor,
    )
    .unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    assert_each_path_decided_once(&run);
    let d = decision(&run, "t", "results");
    assert_eq!(d.extraction.as_ref().unwrap().kind, ExtractKind::Envelope);
    let folded = decision(&run, "t", "header.meta");
    assert!(
        folded
            .evidence
            .iter()
            .any(|e| e.starts_with("folded into header")),
        "{:?}",
        folded.evidence
    );
    let element = decision(&run, "t", "meta");
    assert!(
        !element.evidence.iter().any(|e| e.contains("folded into")),
        "{:?}",
        element.evidence
    );
    assert_eq!(names(s.conn(), &src("t")), ["id", "meta", HEADER_COLUMN]);
    assert_consistent(&s, &run);
}

#[test]
fn an_element_field_named_as_the_envelopes_list_is_decided_apart() {
    let mut s = Session::from_sql(
        "CREATE TABLE t AS SELECT 'v1' AS version,
             list_transform(range(40), lambda i: {
                 'id': i,
                 'items': list_transform(range(1 + i % 3), lambda j: {
                     'sku': 's' || j, 'qty': CAST(j AS INTEGER), 'note': 'n' || (i % 5)})})
                 AS items;",
        TypingRequest::Floor,
    )
    .unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    assert_each_path_decided_once(&run);
    let envelopes: Vec<&dovetail_core::unpick::Decision> = run
        .decisions
        .iter()
        .filter(|d| {
            d.extraction
                .as_ref()
                .is_some_and(|x| x.kind == ExtractKind::Envelope)
        })
        .collect();
    assert_eq!(envelopes.len(), 1, "{:#?}", run.decisions);
    assert_eq!(envelopes[0].table, "t");
    assert_eq!(envelopes[0].column_path, "items");
    // The element's own list takes another name in the unwrapped table, and
    // is decided, and here extracted, under it.
    let element = decision(&run, "t", "items_2");
    assert_eq!(
        element.action,
        Action::ExtractTable,
        "{:?}",
        element.evidence
    );
    let x = element.extraction.as_ref().unwrap();
    assert_eq!(x.paths, ["items_2"]);
    let elements: i64 = (0..40).map(|i| 1 + i % 3).sum();
    assert_eq!(
        count(s.conn(), &format!("SELECT * FROM {}", src(&x.name))),
        elements
    );
    assert_eq!(names(s.conn(), &src("t")), ["id", HEADER_COLUMN]);
    assert_consistent(&s, &run);
}

#[test]
fn an_element_field_named_header_gives_way_to_the_header() {
    let mut s = Session::from_sql(
        "CREATE TABLE t AS SELECT 'v1' AS version,
             list_transform(range(40), lambda i: {'header': 'h' || i, 'n': i}) AS items;",
        TypingRequest::Floor,
    )
    .unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let d = decision(&run, "t", "items");
    assert_eq!(d.extraction.as_ref().unwrap().kind, ExtractKind::Envelope);
    let conn = s.conn();
    assert_eq!(names(conn, &src("t")), ["header_2", "n", HEADER_COLUMN]);
    assert_same(
        conn,
        &format!("SELECT header_2, n, header.version FROM {}", src("t")),
        "SELECT 'h' || i, i, 'v1' FROM range(40) r(i)",
    );
}

#[test]
fn a_long_list_of_plain_values_on_one_row_is_no_envelope() {
    let mut s = Session::from_sql(
        "CREATE TABLE model_info AS SELECT 'v1' AS name,
             list_transform(range(384), lambda i: i * 0.5) AS weights;",
        TypingRequest::Floor,
    )
    .unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let d = decision(&run, "model_info", "weights");
    assert_eq!(d.action, Action::KeepNested, "{:?}", d.evidence);
    assert!(d.extraction.is_none());
    let conn = s.conn();
    assert_eq!(names(conn, &src("model_info")), ["name", "weights"]);
    assert_eq!(
        count(conn, &format!("SELECT * FROM {}", src("model_info"))),
        1
    );
}

/// A key that repeats in one late row of a list longer than the element
/// sample is caught on every row before the list is repacked.
#[test]
fn a_key_repeated_beyond_the_element_sample_keeps_the_list() {
    let mut s = Session::from_sql(
        "CREATE TABLE items AS SELECT CAST(i AS INTEGER) AS item_id,
             CASE WHEN i = 199999
                  THEN [{'key': 'colour', 'value': 'red'}, {'key': 'colour', 'value': 'blue'}]
                  ELSE [{'key': 'colour', 'value': 'red'}, {'key': 'size', 'value': 'L'}] END
                 AS attributes
         FROM range(200000) r(i);",
        TypingRequest::Floor,
    )
    .unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let d = decision(&run, "items", "attributes");
    assert_eq!(d.action, Action::KeepNested, "{:?}", d.evidence);
    assert_eq!(
        d.evidence[0],
        "keep nested: a key repeats within the list on 1 row, so repacking would lose values"
    );
    assert!(
        !d.evidence.iter().any(|e| e.contains("repeats up to")),
        "the element sample saw the repeat, so this tests nothing: {:?}",
        d.evidence
    );
    assert_eq!(names(s.conn(), &src("items")), ["item_id", "attributes"]);
}

/// A list of records keys its table by the field filled on every element and
/// unique, not by an earlier field whose few values are distinct.
#[test]
fn a_sparse_distinct_field_does_not_key_a_table() {
    let mut s = Session::from_sql(
        "CREATE TABLE orders AS SELECT CAST(i AS INTEGER) AS order_id,
             list_transform(range(3), lambda j: {
                 'note': CASE WHEN j = 0 AND i % 4 = 0 THEN 'note ' || i END,
                 'id': CAST(i * 10 + j AS INTEGER),
                 'qty': CAST(j + 1 AS INTEGER)}) AS lines
         FROM range(40) r(i);",
        TypingRequest::Floor,
    )
    .unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let d = decision(&run, "orders", "lines");
    assert_eq!(d.action, Action::ExtractTable, "{:?}", d.evidence);
    let x = d.extraction.as_ref().unwrap();
    assert_eq!(x.key, ["id"], "{:?}", d.evidence);
}

/// A map of maps, `{region: {product: record}}`: the inner map, found in the
/// second round inside the first round's table, is made with an item column
/// of its own beside the parent's key, and its SQL, key and name agree.
#[test]
fn a_map_of_maps_extracts_both_levels() {
    let mut s = Session::from_sql(
        "CREATE TABLE stores AS SELECT CAST(i AS INTEGER) AS store_id,
             CAST(map_from_entries(list_transform(range(6), lambda r: {
                 'key': 'region_' || ((i + r) % 9),
                 'value': map_from_entries(list_transform(range(4), lambda p: {
                     'key': 'product_' || ((i * 3 + r + p) % 17),
                     'value': {'units': CAST(i + r + p AS INTEGER),
                               'revenue': CAST((i + r + p) * 2.5 AS DOUBLE),
                               'returned': CAST((i + p) % 3 AS INTEGER)}}))}))
              AS MAP(VARCHAR, MAP(VARCHAR, STRUCT(units INTEGER, revenue DOUBLE, returned INTEGER))))
              AS sales
         FROM range(60) r(i);",
        TypingRequest::Floor,
    )
    .unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let d = decision(&run, "stores_sales", "value");
    assert_eq!(d.action, Action::ExtractTable, "{:?}", d.evidence);
    let x = d.extraction.as_ref().unwrap();
    assert_eq!(x.key, ["store_id", "key", "key_2"]);
    assert_eq!(x.item_column.as_deref(), Some("key_2"));
    let conn = s.conn();
    let table = src("stores_sales_value");
    assert_eq!(
        names(conn, &table),
        ["store_id", "key", "key_2", "units", "revenue", "returned"]
    );
    assert_eq!(count(conn, &format!("SELECT * FROM {table}")), 60 * 6 * 4);
    assert_eq!(
        count(
            conn,
            &format!("SELECT DISTINCT store_id, key, key_2 FROM {table}")
        ),
        60 * 6 * 4
    );
}

/// Combined siblings inside combined siblings: both tables name their source
/// list, and the inner one's column takes a name of its own beside the
/// outer one's `kind`.
#[test]
fn combined_siblings_inside_combined_siblings_name_their_lists_apart() {
    let mut s = Session::from_sql(
        "CREATE TABLE packages AS SELECT CAST(i AS INTEGER) AS package_id,
             list_transform(range(1 + i % 3), lambda j: {
                 'name': 'b' || i || '_' || j, 'version': 'v' || j, 'size': CAST(j AS INTEGER),
                 'pre_steps': list_transform(range(1 + j % 2), lambda k: {
                     'cmd': 'c' || k, 'args': 'a' || k, 'timeout': CAST(k AS INTEGER)}),
                 'post_steps': list_transform(range(2), lambda k: {
                     'cmd': 'p' || k, 'args': 'q' || k, 'timeout': CAST(k + 1 AS INTEGER)})})
                 AS build_dependencies,
             list_transform(range(1 + (i + 1) % 3), lambda j: {
                 'name': 'r' || i || '_' || j, 'version': 'w' || j, 'size': CAST(j + 2 AS INTEGER),
                 'pre_steps': list_transform(range(1 + j % 2), lambda k: {
                     'cmd': 'd' || k, 'args': 'e' || k, 'timeout': CAST(k AS INTEGER)}),
                 'post_steps': list_transform(range(2), lambda k: {
                     'cmd': 'f' || k, 'args': 'g' || k, 'timeout': CAST(k + 3 AS INTEGER)})})
                 AS runtime_dependencies
         FROM range(60) r(i);",
        TypingRequest::Floor,
    )
    .unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let d = decision(&run, "packages_dependency", "pre_steps");
    assert_eq!(d.action, Action::ExtractTable, "{:?}", d.evidence);
    let x = d.extraction.as_ref().unwrap();
    assert_eq!(x.kind, ExtractKind::CombinedSiblings);
    assert_eq!(x.source_column.as_deref(), Some("kind_2"));
    assert_eq!(
        x.key,
        ["package_id", "kind", "position", "kind_2", "position_2"]
    );
    assert!(
        d.evidence.iter().any(|e| e
            .contains("kind_2 naming the list, since the table already adds a column named kind;")),
        "{:?}",
        d.evidence
    );
    assert!(
        d.evidence.iter().any(|e| e.ends_with(
            "its positions are named position_2, since the table already adds a column named position"
        )),
        "{:?}",
        d.evidence
    );
    let conn = s.conn();
    let table = src("packages_dependency_step");
    assert_eq!(
        names(conn, &table),
        [
            "package_id",
            "kind",
            "position",
            "kind_2",
            "position_2",
            "cmd",
            "args",
            "timeout"
        ]
    );
    assert_eq!(
        count(
            conn,
            &format!(
                "SELECT DISTINCT kind_2 FROM {table} WHERE kind_2 IN ('pre_steps', 'post_steps')"
            )
        ),
        2
    );
}

/// A list of keys inside a table unpicking made, whose item column would be
/// one of that table's key columns: the item takes its plural, as in a first
/// round, and its key and target name it.
#[test]
fn a_list_of_keys_named_as_its_parents_key_column_is_renamed() {
    let mut s = Session::from_sql(
        "CREATE TABLE kinds AS SELECT 'k' || i AS kind, 'label ' || i AS label FROM range(12) r(i);
         CREATE TABLE packages AS SELECT CAST(i AS INTEGER) AS package_id,
             list_transform(range(1 + i % 3), lambda j: {
                 'name': 'b' || i || '_' || j, 'version': 'v' || j, 'size': CAST(j AS INTEGER),
                 'kinds': list_transform(range(1 + (i + j) % 3), lambda k: 'k' || ((i + j + k) % 12))})
                 AS build_dependencies,
             list_transform(range(1 + (i + 1) % 3), lambda j: {
                 'name': 'r' || i || '_' || j, 'version': 'w' || j, 'size': CAST(j + 2 AS INTEGER),
                 'kinds': list_transform(range(1 + j % 2), lambda k: 'k' || ((i + k) % 12))})
                 AS runtime_dependencies
         FROM range(60) r(i);",
        TypingRequest::Floor,
    )
    .unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let d = decision(&run, "packages_dependency", "kinds");
    assert_eq!(d.action, Action::ExtractTable, "{:?}", d.evidence);
    let x = d.extraction.as_ref().unwrap();
    assert_eq!(x.item_column.as_deref(), Some("kinds"), "{:?}", d.evidence);
    assert_eq!(x.key, ["package_id", "kind", "position", "kinds"]);
    assert!(
        x.targets
            .iter()
            .all(|t| t.column == "kinds" && t.table == "kinds"),
        "{:?}",
        x.targets
    );
    let conn = s.conn();
    let table = src(&x.name);
    assert!(names(conn, &table).contains(&"kinds".to_string()));
    assert_eq!(
        count(
            conn,
            &format!(
                "SELECT * FROM {table} t JOIN {} k ON t.kinds = k.kind",
                src("kinds")
            )
        ),
        count(conn, &format!("SELECT * FROM {table}"))
    );
}

/// A `JSON[]` list of keys zipped with a sibling lands its keys as text, as
/// a list of keys alone does, so the pointer is measured and found.
#[test]
fn a_zipped_json_list_of_keys_lands_as_text_and_joins() {
    let mut s = Session::from_sql(
        "CREATE TABLE products AS SELECT 'sku' || i AS sku, 'p' || i AS title FROM range(30) r(i);
         CREATE TABLE orders AS SELECT CAST(i AS INTEGER) AS order_id,
             list_transform(range(1 + i % 4), lambda j: to_json('sku' || ((i + j) % 30))) AS skus,
             list_transform(range(1 + i % 4), lambda j: CAST(j + 1 AS INTEGER)) AS quantities
         FROM range(60) r(i);",
        TypingRequest::Floor,
    )
    .unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let d = decision(&run, "orders", "skus");
    assert_eq!(d.action, Action::ExtractTable, "{:?}", d.evidence);
    let x = d.extraction.as_ref().unwrap();
    assert_eq!(x.kind, ExtractKind::ZippedArrays, "{:?}", d.evidence);
    let target = x
        .targets
        .iter()
        .find(|t| t.table == "products")
        .unwrap_or_else(|| panic!("{:?}", x.targets));
    let conn = s.conn();
    let types: std::collections::BTreeMap<String, String> =
        described(conn, &src(&x.name)).into_iter().collect();
    assert_eq!(types[&target.column], "VARCHAR", "{types:?}");
    let model = run_session(&s).unwrap();
    let edge = model
        .edges
        .iter()
        .find(|e| {
            e.child.table == x.name
                && e.child.column == target.column
                && e.parent.table == "products"
                && e.parent.column == "sku"
        })
        .unwrap_or_else(|| {
            panic!(
                "{}.{} -> products.sku was not measured",
                x.name, target.column
            )
        });
    assert_eq!(edge.status, EdgeStatus::Accepted, "{}", edge.reason);
}

/// Aligned lists of plain values with no anchor zip into a table that points
/// at the table's own key, keyed or not.
#[test]
fn anchorless_aligned_value_lists_zip_on_the_tables_key() {
    for (keyed, pointer) in [(true, "question_id"), (false, PARENT_ROW)] {
        let id = if keyed {
            "'q' || i AS question_id,"
        } else {
            ""
        };
        let mut s = Session::from_sql(
            &format!(
                "CREATE TABLE question AS SELECT {id}
                     list_transform(range(1 + i % 4), lambda j: CAST(i * 7 + j AS INTEGER))
                         AS answer_start,
                     list_transform(range(1 + i % 4), lambda j: 'text ' || i || '_' || j)
                         AS answer_text
                 FROM range(60) r(i);"
            ),
            TypingRequest::Floor,
        )
        .unwrap();
        let run = apply(&mut s, &UnpickOptions::default()).unwrap();
        for path in ["answer_start", "answer_text"] {
            let d = decision(&run, "question", path);
            assert_eq!(
                d.action,
                Action::ExtractTable,
                "{keyed} {path}: {:?}",
                d.evidence
            );
            let x = d.extraction.as_ref().unwrap();
            assert_eq!(x.kind, ExtractKind::ZippedArrays);
            if keyed {
                assert_eq!(x.parent_key, ["question_id"]);
            } else {
                assert!(x.parent_key.is_empty());
            }
            assert_eq!(x.key, [pointer, "position"]);
        }
        let x = decision(&run, "question", "answer_start")
            .extraction
            .clone()
            .unwrap();
        let total: i64 = (0..60).map(|i| 1 + i % 4).sum();
        assert_eq!(
            count(s.conn(), &format!("SELECT * FROM {}", src(&x.name))),
            total
        );
    }
}

/// What every table unpicking made must hold after a rewrite, whatever its
/// kind and round: each column its key, pointers and targets name is a
/// column of the built table; no column is named twice in its key; a target
/// is never one of its parent pointers nor its position column; and the
/// shape the session records names the same columns, its parent pointers at
/// columns the parent has.
fn assert_consistent(s: &Session, run: &UnpickRun) {
    let lower = |v: &[String]| -> Vec<String> { v.iter().map(|c| c.to_lowercase()).collect() };
    for t in &run.derived {
        let Some(x) = &t.extraction else { continue };
        // An envelope replaces its table and points at nothing.
        if x.kind == ExtractKind::Envelope {
            continue;
        }
        let built = lower(&names(s.conn(), &src(&t.name)));
        let has = |c: &str| built.contains(&c.to_lowercase());
        let key = lower(&x.key);
        let distinct: BTreeSet<&String> = key.iter().collect();
        assert_eq!(
            distinct.len(),
            key.len(),
            "{}: key {:?} repeats a column",
            t.name,
            x.key
        );
        let pointers = x.pointer_columns();
        for c in x.key.iter().chain(&pointers) {
            assert!(has(c), "{}: {c} is not a column of {built:?}", t.name);
        }
        for target in &x.targets {
            assert!(
                has(&target.column),
                "{}: target {} is not a column of {built:?}",
                t.name,
                target.column
            );
            assert!(
                !pointers
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case(&target.column)),
                "{}: target {} is a parent pointer",
                t.name,
                target.column
            );
            assert!(
                !target.column.eq_ignore_ascii_case(&x.position_column()),
                "{}: target {} is the position column",
                t.name,
                target.column
            );
        }
        if let Some(item) = &x.item_column {
            assert!(
                has(item),
                "{}: item {item} is not a column of {built:?}",
                t.name
            );
        }
        if let Some(source) = &x.source_column {
            assert!(
                has(source),
                "{}: source {source} is not a column of {built:?}",
                t.name
            );
        }
        let shape = s
            .derived_shape(&t.name)
            .unwrap_or_else(|| panic!("{} has no recorded shape", t.name));
        for p in &shape.pointers {
            assert!(
                has(&p.child.column),
                "{}: shape names {}",
                t.name,
                p.child.column
            );
            if p.to_parent {
                assert!(
                    pointers
                        .iter()
                        .any(|c| c.eq_ignore_ascii_case(&p.child.column)),
                    "{}: {} is recorded as a parent pointer",
                    t.name,
                    p.child.column
                );
                let parent = lower(&names(s.conn(), &src(&p.parent.table)));
                assert!(
                    parent.contains(&p.parent.column.to_lowercase()),
                    "{}: parent column {}",
                    t.name,
                    p.parent.column
                );
            } else {
                assert!(
                    x.targets
                        .iter()
                        .any(|tg| tg.column.eq_ignore_ascii_case(&p.child.column)),
                    "{}: {} is recorded as a target",
                    t.name,
                    p.child.column
                );
            }
        }
    }
}

/// Second-round shapes inside a map-keys table keyed `[store_id, key]`.
fn stores(value: &str, value_type: &str, extra: &str) -> Session {
    Session::from_sql(
        &format!(
            "{extra}
             CREATE TABLE stores AS SELECT CAST(i AS INTEGER) AS store_id,
                 CAST(map_from_entries(list_transform(range(5), lambda r: {{
                     'key': 'region_' || ((i + r) % 9),
                     'value': {value}}})) AS MAP(VARCHAR, {value_type})) AS sales
             FROM range(60) r(i);"
        ),
        TypingRequest::Floor,
    )
    .unwrap()
}

/// A zipped list whose anchor's items would take a key column's name (`keys`
/// beside `reasons` in a table keyed `[store_id, key]`) names them once: the
/// item column, the target and the SQL agree, and a `JSON[]` anchor lands
/// as text.
#[test]
fn a_zipped_anchor_named_as_a_key_column_names_its_items_once() {
    for json in [false, true] {
        let item = if json {
            "to_json('code' || ((i + r + k) % 12))"
        } else {
            "'code' || ((i + r + k) % 12)"
        };
        let element = if json { "JSON" } else { "VARCHAR" };
        let mut s = stores(
            &format!(
                "{{'keys': list_transform(range(1 + (i + r) % 4), lambda k: {item}),
                   'reasons': list_transform(range(1 + (i + r) % 4), lambda k: 'why ' || k)}}"
            ),
            &format!("STRUCT(keys {element}[], reasons VARCHAR[])"),
            "CREATE TABLE codes AS SELECT 'code' || i AS key, 'label' || i AS label FROM range(12) r(i);",
        );
        let run = apply(&mut s, &UnpickOptions::default()).unwrap();
        let d = decision(&run, "stores_sales", "keys");
        assert_eq!(d.action, Action::ExtractTable, "{json}: {:?}", d.evidence);
        let x = d.extraction.as_ref().unwrap();
        assert_eq!(x.kind, ExtractKind::ZippedArrays, "{:?}", d.evidence);
        assert_eq!(x.item_column.as_deref(), Some("keys"), "{:?}", d.evidence);
        assert_eq!(
            x.targets
                .iter()
                .map(|t| t.column.as_str())
                .collect::<Vec<_>>(),
            ["keys"]
        );
        let renames = d.evidence.iter().filter(|e| e.contains("named")).count();
        assert_eq!(renames, 1, "{:?}", d.evidence);
        let types: std::collections::BTreeMap<String, String> =
            described(s.conn(), &src(&x.name)).into_iter().collect();
        assert_eq!(types["keys"], "VARCHAR", "{json}: {types:?}");
        assert_consistent(&s, &run);
        let shape = s.derived_shape(&x.name).unwrap();
        assert!(
            shape
                .pointers
                .iter()
                .any(|p| !p.to_parent && p.child.column == "keys"),
            "{:?}",
            shape.pointers
        );
    }
}

/// A record field named as one of the parent's key columns is renamed in a
/// second-round table, as in a first, and is neither key nor pointer, even
/// when it points at a table or is unique in its parent.
#[test]
fn a_record_field_named_as_a_key_column_is_neither_key_nor_pointer() {
    let codes =
        "CREATE TABLE codes AS SELECT 'code' || i AS key, 'label' || i AS label FROM range(12) r(i);";
    for (field, points) in [
        ("'code' || ((i + r + k) % 12)", true),
        ("'line_' || k", false),
    ] {
        let mut s = stores(
            &format!(
                "{{'lines': list_transform(range(1 + (i + r) % 4), lambda k: {{
                     'key': {field}, 'qty': CAST(k % 2 + 1 AS INTEGER), 'note': 'n' || (k % 3)}})}}"
            ),
            "STRUCT(lines STRUCT(key VARCHAR, qty INTEGER, note VARCHAR)[])",
            codes,
        );
        let run = apply(&mut s, &UnpickOptions::default()).unwrap();
        let d = decision(&run, "stores_sales", "lines");
        assert_eq!(d.action, Action::ExtractTable, "{points}: {:?}", d.evidence);
        let x = d.extraction.as_ref().unwrap();
        assert_eq!(
            x.key,
            ["store_id", "key", "position"],
            "{points}: {:?}",
            d.evidence
        );
        assert!(x.targets.is_empty(), "{points}: {:?}", x.targets);
        assert!(
            d.evidence
                .iter()
                .any(|e| e.contains("its field key has the name of a column the table adds")),
            "{:?}",
            d.evidence
        );
        let built = names(s.conn(), &src(&x.name));
        assert_eq!(
            built,
            ["store_id", "key", "position", "key_2", "qty", "note"]
        );
        assert_consistent(&s, &run);
    }
}

/// Lines keyed `[order_id, position]` holding aligned lists, one of them
/// named `position_2` and pointing at `positions`.
const POSITION_2S: &str = "CREATE TABLE positions AS SELECT CAST(1000 + i * 10 AS INTEGER) AS position_id
     FROM range(3) r(i);
 CREATE TABLE orders AS SELECT CAST(i AS INTEGER) AS order_id,
     list_transform(range(1 + i % 4), lambda j: {
         'sku': 'sku' || ((i + j % 2) % 30), 'qty': CAST(j % 2 + 1 AS INTEGER),
         'position_2': list_transform(range(1 + (i + j) % 3), lambda k: CAST(1000 + k * 10 AS INTEGER)),
         'weights': list_transform(range(1 + (i + j) % 3), lambda k: k * 0.5)})
         AS line_items
 FROM range(60) r(i);";

/// A zip under a key holding `position` keys by `position_2`, and says so; a
/// list whose items would be named `position_2` takes another name, so its
/// target names the column its items land in.
#[test]
fn a_zip_under_a_position_key_names_its_position_and_items_apart() {
    let mut s = Session::from_sql(POSITION_2S, TypingRequest::Floor).unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let d = decision(&run, "orders_line_items", "position_2");
    assert_eq!(d.action, Action::ExtractTable, "{:#?}", run.decisions);
    let x = d.extraction.as_ref().unwrap();
    assert_eq!(x.kind, ExtractKind::ZippedArrays, "{:?}", d.evidence);
    assert_eq!(
        x.key,
        ["order_id", "position", "position_2"],
        "{:?}",
        d.evidence
    );
    assert_eq!(
        x.item_column.as_deref(),
        Some("position_2_item"),
        "{:?}",
        d.evidence
    );
    assert_eq!(
        x.targets
            .iter()
            .map(|t| (t.column.as_str(), t.table.as_str()))
            .collect::<Vec<_>>(),
        [("position_2_item", "positions")]
    );
    let built = names(s.conn(), &src(&x.name));
    assert_eq!(
        built,
        [
            "order_id",
            "position",
            "position_2",
            "position_2_item",
            "weight"
        ]
    );
    assert!(
        d.evidence.iter().any(|e| e
            .contains("named position_2, since the table already adds a column named position")),
        "{:?}",
        d.evidence
    );
    assert_consistent(&s, &run);
}

/// The invariant over every shape the suite builds for the purpose, first
/// round and second.
#[test]
fn every_made_table_names_only_columns_it_has() {
    let builds: Vec<String> = vec![
        fixture("build.sql"),
        SECOND_ROUND.to_string(),
        "CREATE TABLE stores AS SELECT CAST(i AS INTEGER) AS store_id,
             CAST(map_from_entries(list_transform(range(6), lambda r: {
                 'key': 'region_' || ((i + r) % 9),
                 'value': map_from_entries(list_transform(range(4), lambda p: {
                     'key': 'product_' || ((i * 3 + r + p) % 17),
                     'value': {'units': CAST(i + r + p AS INTEGER), 'revenue': CAST(i AS DOUBLE),
                               'returned': CAST((i + p) % 3 AS INTEGER)}}))}))
              AS MAP(VARCHAR, MAP(VARCHAR, STRUCT(units INTEGER, revenue DOUBLE, returned INTEGER))))
              AS sales
         FROM range(60) r(i);"
            .to_string(),
        "CREATE TABLE kinds AS SELECT 'k' || i AS kind FROM range(12) r(i);
         CREATE TABLE packages AS SELECT CAST(i AS INTEGER) AS package_id,
             list_transform(range(1 + i % 3), lambda j: {
                 'name': 'b' || i || '_' || j, 'version': 'v' || j, 'size': CAST(j AS INTEGER),
                 'kinds': list_transform(range(1 + (i + j) % 3), lambda k: 'k' || ((i + j + k) % 12)),
                 'pre_steps': list_transform(range(1 + j % 2), lambda k: {
                     'cmd': 'c' || k, 'args': 'a' || k, 'timeout': CAST(k AS INTEGER)}),
                 'post_steps': list_transform(range(2), lambda k: {
                     'cmd': 'p' || k, 'args': 'q' || k, 'timeout': CAST(k + 1 AS INTEGER)})})
                 AS build_dependencies,
             list_transform(range(1 + (i + 1) % 3), lambda j: {
                 'name': 'r' || i || '_' || j, 'version': 'w' || j, 'size': CAST(j + 2 AS INTEGER),
                 'kinds': list_transform(range(1 + j % 2), lambda k: 'k' || ((i + k) % 12)),
                 'pre_steps': list_transform(range(1 + j % 2), lambda k: {
                     'cmd': 'd' || k, 'args': 'e' || k, 'timeout': CAST(k AS INTEGER)}),
                 'post_steps': list_transform(range(2), lambda k: {
                     'cmd': 'f' || k, 'args': 'g' || k, 'timeout': CAST(k + 3 AS INTEGER)})})
                 AS runtime_dependencies
         FROM range(60) r(i);"
            .to_string(),
        "CREATE TABLE codes AS SELECT 'code' || i AS key FROM range(12) r(i);
         CREATE TABLE stores AS SELECT CAST(i AS INTEGER) AS store_id,
             CAST(map_from_entries(list_transform(range(5), lambda r: {
                 'key': 'region_' || ((i + r) % 9),
                 'value': {'keys': list_transform(range(1 + (i + r) % 4), lambda k: to_json('code' || ((i + r + k) % 12))),
                           'reasons': list_transform(range(1 + (i + r) % 4), lambda k: 'why ' || k),
                           'lines': list_transform(range(1 + (i + r) % 3), lambda k: {
                               'key': 'code' || ((i + k) % 12), 'store_id': CAST(k AS INTEGER),
                               'qty': CAST(k + 1 AS INTEGER)}),
                           'tags': list_transform(range(1 + r % 3), lambda k: 'code' || k)}}))
              AS MAP(VARCHAR, STRUCT(keys JSON[], reasons VARCHAR[],
                  lines STRUCT(key VARCHAR, store_id INTEGER, qty INTEGER)[], tags VARCHAR[]))) AS sales
         FROM range(60) r(i);"
            .to_string(),
        "CREATE TABLE products AS SELECT 'sku' || i AS sku FROM range(30) r(i);
         CREATE TABLE orders AS SELECT CAST(i AS INTEGER) AS order_id,
             list_transform(range(1 + i % 4), lambda j: to_json('sku' || ((i + j) % 30))) AS skus,
             list_transform(range(1 + i % 4), lambda j: CAST(j + 1 AS INTEGER)) AS quantities,
             list_transform(range(1 + i % 3), lambda j: CAST(i * 7 + j AS INTEGER)) AS answer_start,
             list_transform(range(1 + i % 3), lambda j: 'text ' || j) AS answer_text
         FROM range(60) r(i);"
            .to_string(),
        POSITION_2S.to_string(),
    ];
    for (n, sql) in builds.iter().enumerate() {
        let mut s = Session::from_sql(sql, TypingRequest::Floor).unwrap();
        let run = apply(&mut s, &UnpickOptions::default()).unwrap();
        assert!(run.failed.is_none(), "build {n}: {:?}", run.failed);
        let failed: Vec<String> = run
            .decisions
            .iter()
            .filter(|d| d.guard == Some(FAILED))
            .map(|d| format!("{}.{}: {}", d.table, d.column_path, d.evidence[0]))
            .collect();
        assert!(failed.is_empty(), "build {n}: {failed:?}");
        assert!(
            run.derived.iter().any(|t| t.extraction.is_some()),
            "build {n} made nothing"
        );
        assert_consistent(&s, &run);
    }
}

/// A field beyond the key and the value filled only past the element sample
/// is found on every row before the repack is written, and keeps the list.
#[test]
fn an_extra_field_filled_beyond_the_element_sample_keeps_the_list() {
    let mut s = Session::from_sql(
        "CREATE TABLE items AS SELECT CAST(i AS INTEGER) AS item_id,
             [{'key': 'colour', 'value': 'red', 'type': CAST(NULL AS VARCHAR)},
              {'key': 'size', 'value': 'L',
               'type': CASE WHEN i = 150000 THEN 'text' END}] AS attributes
         FROM range(200000) r(i);",
        TypingRequest::Floor,
    )
    .unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let d = decision(&run, "items", "attributes");
    assert_eq!(d.action, Action::KeepNested, "{:?}", d.evidence);
    assert_eq!(
        d.evidence[0],
        "keep nested: beyond the key and the value, type is filled on 1 row, which repacking would drop"
    );
    assert!(
        !d.evidence
            .iter()
            .any(|e| e.contains("which a repack would drop")),
        "the element sample saw the field, so this tests nothing: {:?}",
        d.evidence
    );
    assert_eq!(names(s.conn(), &src("items")), ["item_id", "attributes"]);
}

/// A key-value list whose third field is filled would lose it in a repack,
/// so it is kept; one whose third field is always empty is repacked.
#[test]
fn a_filled_extra_field_keeps_a_key_value_list() {
    let build = |kind: &str| {
        format!(
            "CREATE TABLE items AS SELECT CAST(i AS INTEGER) AS item_id,
                 [{{'name': 'colour', 'value': 'red', 'type': {kind}}},
                  {{'name': 'size', 'value': 'L', 'type': {kind}}}] AS properties
             FROM range(40) r(i);"
        )
    };
    let mut s = Session::from_sql(&build("'string'"), TypingRequest::Floor).unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let d = decision(&run, "items", "properties");
    assert_eq!(d.action, Action::KeepNested, "{:?}", d.evidence);
    assert!(
        d.evidence
            .iter()
            .any(|e| e.contains("type is filled, which a repack would drop")),
        "{:?}",
        d.evidence
    );

    let mut s = Session::from_sql(&build("CAST(NULL AS VARCHAR)"), TypingRequest::Floor).unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let d = decision(&run, "items", "properties");
    assert_eq!(d.action, Action::SimplifyOrRepack, "{:?}", d.evidence);
}

#[test]
fn a_small_parent_of_two_rows_is_not_an_envelope() {
    let mut s = Session::from_sql(
        "CREATE TABLE teams AS SELECT CAST(i AS INTEGER) AS team_id,
             list_transform(range(30), lambda j: {
                 'name': 'p' || i || '_' || j, 'shirt': j, 'role': 'r' || (j % 4)})
                 AS players
         FROM range(2) r(i);",
        TypingRequest::Floor,
    )
    .unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let d = decision(&run, "teams", "players");
    assert_eq!(d.action, Action::ExtractTable, "{:?}", d.evidence);
    assert_ne!(d.extraction.as_ref().unwrap().kind, ExtractKind::Envelope);
    let conn = s.conn();
    assert_eq!(names(conn, &src("teams")), ["team_id"]);
    assert_eq!(count(conn, &format!("SELECT * FROM {}", src("teams"))), 2);
    assert_eq!(
        count(conn, &format!("SELECT * FROM {}", src("teams_players"))),
        60
    );
}

#[test]
fn a_map_of_lists_envelope_unpacks_both_levels() {
    let mut s = Session::from_sql(
        "CREATE TABLE f AS SELECT DATE '2024-05-01' AS generated_at,
             CAST(map_from_entries(list_transform(range(30), lambda i: {
                 'key': 'f' || i,
                 'value': list_transform(range(1 + i % 2), lambda j: {
                     'formula': 'f' || i, 'count': CAST(j AS VARCHAR)})}))
              AS MAP(VARCHAR, STRUCT(formula VARCHAR, count VARCHAR)[])) AS formulae;",
        TypingRequest::Floor,
    )
    .unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let d = decision(&run, "f", "formulae");
    assert_eq!(d.extraction.as_ref().unwrap().kind, ExtractKind::Envelope);
    let conn = s.conn();
    assert_eq!(
        names(conn, &src("f")),
        ["key", "formula", "count", HEADER_COLUMN]
    );
    assert_same(
        conn,
        &format!(
            "SELECT \"key\", formula, count, header.generated_at FROM {}",
            src("f")
        ),
        "SELECT 'f' || i, 'f' || i, CAST(j AS VARCHAR), DATE '2024-05-01'
         FROM range(30) a(i), range(2) b(j) WHERE j < 1 + i % 2",
    );
    assert_eq!(count(conn, &format!("SELECT * FROM {}", src("f"))), 45);
}

/// A key of a map of lists whose list is empty or NULL gives no row, and
/// the envelope's decision names it.
#[test]
fn a_map_of_lists_envelope_names_the_keys_it_has_no_rows_for() {
    let mut s = Session::from_sql(
        "CREATE TABLE f AS SELECT
             CAST(map_from_entries(list_transform(range(30), lambda i: {
                 'key': 'f' || i,
                 'value': CASE WHEN i = 3 THEN NULL
                     ELSE list_transform(range(CASE WHEN i = 7 THEN 0 ELSE 2 END),
                          lambda j: {'formula': 'f' || i, 'count': CAST(j AS VARCHAR)}) END}))
              AS MAP(VARCHAR, STRUCT(formula VARCHAR, count VARCHAR)[])) AS formulae;",
        TypingRequest::Floor,
    )
    .unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let d = decision(&run, "f", "formulae");
    assert_eq!(d.extraction.as_ref().unwrap().kind, ExtractKind::Envelope);
    assert!(
        d.evidence.contains(
            &"2 keys of formulae hold an empty or NULL list, so no row here: f3, f7".to_string()
        ),
        "{:?}",
        d.evidence
    );
    assert_eq!(count(s.conn(), &format!("SELECT * FROM {}", src("f"))), 56);
}

/// A table whose every column repeats, so it has no key, holding a list of
/// records none of whose fields is unique within its list.
const KEYLESS: &str = "CREATE TABLE events AS SELECT
        i % 5 AS id, 'kind ' || (i % 3) AS label,
        list_transform(range(1 + i % 3), lambda j: {'sku': 's' || (j % 2), 'qty': j % 2, 'note': 'n' || i})
            AS items
    FROM range(40) r(i);";

/// What `src.unpick_base` holds: each relation's name and kind.
fn bases(s: &Session) -> Vec<String> {
    let mut stmt = s
        .conn()
        .prepare(
            "SELECT table_name || ':' || table_type FROM information_schema.tables \
             WHERE table_catalog = 'src' AND table_schema = 'unpick_base' ORDER BY 1",
        )
        .unwrap();
    let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

#[test]
fn a_keyless_file_table_is_numbered_by_its_rowid_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let path = file_db(dir.path(), "events.duckdb", KEYLESS);
    let mut s = Session::attach_unpicked(&path, TypingRequest::Floor).unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let x = decision(&run, "events", "items")
        .extraction
        .clone()
        .unwrap();
    assert_eq!(x.key, [PARENT_ROW, "position"]);
    // The numbering is the file's row id, and each table reading it says so.
    let numbering = |name: &str| {
        run.derived
            .iter()
            .find(|d| d.name == name)
            .unwrap()
            .numbering
    };
    assert_eq!(numbering("events"), Some(RowNumbering::Rowid));
    assert_eq!(numbering("events_items"), Some(RowNumbering::Rowid));
    // Nothing of the file is copied: the base is a view over it.
    assert_eq!(bases(&s), ["events:VIEW"]);
    let conn = s.conn();
    // parent_row is the file table's rowid.
    assert_same(
        conn,
        &format!("SELECT parent_row, id, label FROM {}", src("events")),
        "SELECT rowid, id, label FROM \"full\".main.events",
    );
    // Parent and children agree on it: each child row's note names the
    // source row, whose id and label its parent row carries.
    let items: i64 = conn
        .query_row("SELECT sum(1 + i % 3) FROM range(40) r(i)", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        count(
            conn,
            &format!(
                "SELECT * FROM {} c JOIN {} p USING (parent_row)
                 WHERE CAST(substr(c.note, 2) AS INTEGER) % 5 = p.id
                   AND 'kind ' || (CAST(substr(c.note, 2) AS INTEGER) % 3) = p.label",
                src("events_items"),
                src("events")
            )
        ),
        items
    );
}

#[test]
fn a_sampled_keyless_table_keeps_the_file_numbering() {
    let dir = tempfile::tempdir().unwrap();
    let path = file_db(
        dir.path(),
        "events.duckdb",
        &KEYLESS.replace("range(40)", "range(400)"),
    );
    let tables = [SourceTable {
        name: "events".into(),
        relation: "events".into(),
        source_file: None,
        source_part: None,
        fields: Vec::new(),
    }];
    let mut s = Session::over(
        &path,
        &tables,
        Some(50),
        SessionTyping::Request(TypingRequest::Floor),
    )
    .unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    assert_eq!(
        decision(&run, "events", "items").action,
        Action::ExtractTable
    );
    let conn = s.conn();
    assert_eq!(count(conn, &format!("SELECT * FROM {}", src("events"))), 50);
    // The sample's numbers are the file's: each sampled row is the file row
    // of that rowid, in the session and in its full relation alike.
    let full = s.full_relation("events").unwrap().to_string();
    let file = "SELECT rowid AS parent_row, id, label, items FROM \"full\".main.events";
    assert_eq!(
        count(
            conn,
            &format!(
                "SELECT parent_row, id, label FROM {} \
                 EXCEPT ALL SELECT parent_row, id, label FROM ({file})",
                src("events")
            )
        ),
        0
    );
    assert_same(
        conn,
        &format!("SELECT parent_row, id, label FROM {full}"),
        "SELECT rowid, id, label FROM \"full\".main.events",
    );
    // The children's full relation numbers its rows as the file does.
    let children = s.full_relation("events_items").unwrap().to_string();
    assert_eq!(
        count(
            conn,
            &format!(
                "SELECT * FROM {children} c JOIN ({file}) f USING (parent_row)
                 WHERE CAST(substr(c.note, 2) AS INTEGER) % 5 <> f.id"
            )
        ),
        0
    );
}

fn source(name: &str) -> SourceTable {
    SourceTable {
        name: name.into(),
        relation: name.into(),
        source_file: None,
        source_part: None,
        fields: Vec::new(),
    }
}

/// How many relations `memory.sample_rows` holds.
fn sample_maps(s: &Session) -> i64 {
    s.conn()
        .query_row(
            "SELECT count(*) FROM duckdb_tables() \
             WHERE database_name = 'memory' AND schema_name = 'sample_rows'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn a_column_named_rowid_is_no_row_id() {
    let dir = tempfile::tempdir().unwrap();
    // `rowid` here is the explorer's own column, and it repeats.
    let build = KEYLESS
        .replace("i % 5 AS id,", "i % 5 AS id, i % 7 AS rowid,")
        .replace("range(40)", "range(400)");
    let path = file_db(dir.path(), "events.duckdb", &build);
    let mut s = Session::attach_unpicked(&path, TypingRequest::Floor).unwrap();
    apply(&mut s, &UnpickOptions::default()).unwrap();
    // Copied and numbered once, not read by a rowid it does not have.
    assert_eq!(bases(&s), ["events:BASE TABLE"]);
    let conn = s.conn();
    assert_eq!(
        count(
            conn,
            &format!("SELECT DISTINCT parent_row FROM {}", src("events"))
        ),
        400
    );
    // Each child row still joins the row it came from.
    let items: i64 = conn
        .query_row("SELECT sum(1 + i % 3) FROM range(400) r(i)", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        count(
            conn,
            &format!(
                "SELECT * FROM {} c JOIN {} p USING (parent_row)
                 WHERE CAST(substr(c.note, 2) AS INTEGER) % 7 = p.rowid",
                src("events_items"),
                src("events")
            )
        ),
        items
    );
    // Sampled, it is drawn by the plain sample, with no map of places.
    let s = Session::over(
        &path,
        &[source("events")],
        Some(50),
        SessionTyping::Request(TypingRequest::Floor),
    )
    .unwrap();
    assert_eq!(sample_maps(&s), 0);
}

#[test]
fn a_flat_sampled_session_is_sampled_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let path = file_db(
        dir.path(),
        "flat.duckdb",
        "CREATE TABLE t AS SELECT i AS id, 'n' || i AS name FROM range(500) r(i);",
    );
    let s = Session::over(
        &path,
        &[source("t")],
        Some(50),
        SessionTyping::Request(TypingRequest::Floor),
    )
    .unwrap();
    assert_eq!(sample_maps(&s), 0);
    assert_eq!(count(s.conn(), &format!("SELECT * FROM {}", src("t"))), 50);
}

#[test]
fn lineage_columns_stay_out_of_derived_sql() {
    let dir = tempfile::tempdir().unwrap();
    let build = KEYLESS.replace(
        "i % 5 AS id,",
        "'f.json' AS __source_file, i AS __source_row, i % 5 AS id,",
    );
    let path = file_db(dir.path(), "events.duckdb", &build);
    let mut s = Session::over(
        &path,
        &[source("events")],
        None,
        SessionTyping::Request(TypingRequest::Floor),
    )
    .unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let file = read_only(&path);
    for d in &run.derived {
        let sql = run.sql_for(&d.name, &|t| quote(t)).unwrap();
        let session = src(&d.name);
        assert_eq!(names(&file, &format!("({sql})")), names(s.conn(), &session));
        assert!(!names(s.conn(), &session)
            .iter()
            .any(|c| c.starts_with("__source")));
        assert_eq!(
            fingerprint(&file, &sql),
            fingerprint(s.conn(), &format!("SELECT * FROM {session}")),
            "{}",
            d.name
        );
        let full = s.full_relation(&d.name).unwrap().to_string();
        assert_eq!(
            names(s.conn(), &full),
            names(s.conn(), &session),
            "{}",
            d.name
        );
    }
}

/// The no-rowid fallback: a session built in memory has no file table to
/// number by, so its keyless parent is copied, numbered once.
#[test]
fn a_keyless_parent_gives_its_children_parent_row() {
    let mut s = Session::from_sql(KEYLESS, TypingRequest::Floor).unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    assert_eq!(bases(&s), ["events:BASE TABLE"]);
    let d = decision(&run, "events", "items");
    assert_eq!(d.action, Action::ExtractTable, "{:?}", d.evidence);
    let x = d.extraction.as_ref().unwrap();
    assert_eq!(x.key, [PARENT_ROW, "position"]);
    assert!(x.parent_key.is_empty());
    // relate takes the parent_row pointer as known, and accepts it as made.
    let child = |t: &str| dovetail_core::relate::ColumnRef {
        table: t.into(),
        column: PARENT_ROW.into(),
    };
    let (from, to) = (child("events_items"), child("events"));
    assert!(s
        .known_pointers()
        .iter()
        .any(|p| p.to_parent && p.child == from && p.parent == to));
    assert_eq!(
        s.known_edges().get(&(from.clone(), to.clone())),
        Some(&Unpicked::Parent)
    );
    let model = run_session(&s).unwrap();
    let edge = model
        .edges
        .iter()
        .find(|e| e.child == from && e.parent == to)
        .expect("the parent_row pointer is measured");
    assert_eq!(edge.evidence.unpicked, Some(Unpicked::Parent));
    assert_eq!(edge.status, EdgeStatus::Accepted, "{}", edge.reason);
    let conn = s.conn();
    assert_eq!(names(conn, &src("events")), [PARENT_ROW, "id", "label"]);
    assert_eq!(
        names(conn, &src("events_items")),
        [PARENT_ROW, "position", "sku", "qty", "note"]
    );
    // One numbering: each child row finds the parent row it came from.
    assert_same(
        conn,
        &format!(
            "SELECT c.parent_row, c.position, c.sku, c.qty, c.note
             FROM {} c JOIN {} p USING (parent_row)",
            src("events_items"),
            src("events")
        ),
        &format!(
            "SELECT parent_row, position, sku, qty, note FROM {}",
            src("events_items")
        ),
    );
    let items: i64 = conn
        .query_row("SELECT sum(1 + i % 3) FROM range(40) r(i)", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        count(conn, &format!("SELECT * FROM {}", src("events_items"))),
        items
    );
    assert_eq!(
        count(
            conn,
            &format!("SELECT DISTINCT parent_row FROM {}", src("events"))
        ),
        40
    );
    // Each child row is joined to the very row it came from: its note names
    // the source row, whose id and label the parent carries.
    assert_eq!(
        count(
            conn,
            &format!(
                "SELECT * FROM {} c JOIN {} p USING (parent_row)
                 WHERE CAST(substr(c.note, 2) AS INTEGER) % 5 = p.id
                   AND 'kind ' || (CAST(substr(c.note, 2) AS INTEGER) % 3) = p.label",
                src("events_items"),
                src("events")
            )
        ),
        items
    );
}

#[test]
fn a_table_whose_rewrite_fails_is_kept_and_the_rest_go_on() {
    // `events` has no key and already a column named parent_row, so its rows
    // cannot be numbered under that name: its rewrite fails. `orders` is
    // unpicked as usual. A `TextStruct` on `events` (`title`) whose unwrap is
    // cancelled by the table failure keeps its inline child `title.i` marked
    // kept (not dropped).
    let mut s = Session::from_sql(
        &format!(
            "{}
             CREATE TABLE events AS SELECT i % 5 AS parent_row, 'kind ' || (i % 3) AS label,
                 {{'#text': 'Title ' || i, 'i': ['ital1', 'ital2']}} AS title,
                 list_transform(range(1 + i % 3), lambda j:
                     {{'sku': 's' || (j % 2), 'qty': j % 2, 'note': 'n' || i}}) AS items
             FROM range(40) r(i);",
            SECOND_ROUND
        ),
        TypingRequest::Floor,
    )
    .unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let d = decision(&run, "events", "items");
    assert_eq!(d.action, Action::KeepNested);
    assert_eq!(d.guard, Some(FAILED));
    assert!(
        d.evidence[0].starts_with(
            "keep nested: its rewrite failed (events already has a column named parent_row"
        ),
        "{:?}",
        d.evidence
    );
    let title = decision(&run, "events", "title");
    assert_eq!(title.action, Action::KeepNested);
    assert_eq!(title.guard, Some(FAILED));
    let title_i = decision(&run, "events", "title.i");
    assert_eq!(title_i.action, Action::KeepNested);
    assert_eq!(
        title_i.kept_as,
        Some(dovetail_core::nested_key::KeptAs::List),
        "cancelled unwrap must leave child marked kept: {title_i:?}"
    );
    assert!(
        title_i.evidence.iter().all(|e| !e.contains("dropped when")),
        "{:?}",
        title_i.evidence
    );
    assert!(!s.is_derived("events"));
    assert!(names(s.conn(), &src("events")).contains(&"items".to_string()));
    assert!(s.is_derived("orders_line_items"));
}

#[test]
fn a_type_too_deep_to_parse_is_carried_through_as_it_is() {
    // Seventy structs, one inside the next: deeper than the parser reads.
    let deep = format!("{}INTEGER{}", "STRUCT(a ".repeat(70), ")".repeat(70));
    let mut s = Session::from_sql(
        &format!(
            "CREATE TABLE orders AS SELECT CAST(i AS INTEGER) AS order_id,
                 CAST(NULL AS {deep}) AS deep,
                 list_transform(range(1 + i % 3), lambda j: {{
                     'sku': 's' || (j % 2), 'qty': j % 2, 'note': 'n' || i}}) AS line_items
             FROM range(40) r(i);"
        ),
        TypingRequest::Floor,
    )
    .unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    assert!(run.decisions.iter().all(|d| d.column_path != "deep"));
    assert_eq!(
        decision(&run, "orders", "line_items").action,
        Action::ExtractTable
    );
    let conn = s.conn();
    assert_eq!(names(conn, &src("orders")), ["order_id", "deep"]);
    assert!(s.is_derived("orders_line_items"));
}

#[test]
fn a_run_whose_record_cannot_be_written_is_still_returned() {
    let mut s = Session::from_sql(KEYLESS, TypingRequest::Floor).unwrap();
    // A view where the record goes: the table cannot replace it.
    s.conn()
        .execute_batch("CREATE VIEW memory.main.nested_evidence AS SELECT 1 AS x")
        .unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    assert!(run.evidence_not_written.is_some(), "{run:?}");
    assert!(s.is_derived("events_items"));
}

#[test]
fn a_taken_name_gets_a_suffix() {
    let dir = tempfile::tempdir().unwrap();
    let (mut s, _) = orders_session(
        dir.path(),
        "CREATE TABLE orders_line_items AS SELECT 'kept' AS stand_in;",
    );
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let x = decision(&run, "orders", "line_items")
        .extraction
        .clone()
        .unwrap();
    assert_eq!(x.name, "orders_line_items_2");
    assert!(decision(&run, "orders", "line_items")
        .evidence
        .iter()
        .any(|e| e.contains("orders_line_items already exists")));
    let conn = s.conn();
    assert_eq!(names(conn, &src("orders_line_items")), ["stand_in"]);
    assert_same(
        conn,
        &format!("SELECT * FROM {}", src("orders_line_items")),
        "SELECT 'kept'",
    );
    assert!(!s.is_derived("orders_line_items"));
    assert_eq!(
        count(
            conn,
            &format!("SELECT * FROM {}", src("orders_line_items_2"))
        ),
        626
    );
}

#[test]
fn two_tables_wanting_one_name_are_both_made() {
    // `depends_on.cask` and `conflicts_with.cask` both want `c_cask`.
    let dir = tempfile::tempdir().unwrap();
    let path = file_db(
        dir.path(),
        "casks.duckdb",
        "CREATE TABLE c AS SELECT
             'c' || i AS token,
             {'cask': list_transform(range(i % 3), lambda k: 'c' || ((i + k + 1) % 30))} AS depends_on,
             {'cask': list_transform(range(i % 2 + 1), lambda k: 'c' || ((i + k + 7) % 30))} AS conflicts_with
         FROM range(30) r(i);",
    );
    let mut s = Session::attach_unpicked(&path, TypingRequest::Floor).unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let made = |p: &str| {
        let d = decision(&run, "c", p);
        assert_eq!(d.action, Action::ExtractTable, "{p}: {:?}", d.evidence);
        let x = d.extraction.clone().unwrap();
        assert_eq!(x.paths, [p], "{p}");
        x.name
    };
    let mut names = [made("conflicts_with.cask"), made("depends_on.cask")];
    names.sort();
    assert_eq!(names, ["c_cask", "c_cask_2"]);
    let conn = s.conn();
    for (name, path) in [
        ("conflicts_with.cask", "conflicts_with"),
        ("depends_on.cask", "depends_on"),
    ] {
        let table = decision(&run, "c", name).extraction.clone().unwrap().name;
        assert_same(
            conn,
            &format!("SELECT c_token, cask FROM {}", src(&table)),
            &format!(
                "SELECT DISTINCT token, cask FROM
                    (SELECT t.token, unnest(t.{path}.cask) AS cask FROM src.unpick_base.c AS t)"
            ),
        );
    }
}

#[test]
fn a_rejected_extraction_stays_in_its_parent() {
    let dir = tempfile::tempdir().unwrap();
    let (mut s, _) = orders_session(dir.path(), "");
    let opts = UnpickOptions {
        rejected: vec![("orders".into(), "line_items".into())],
        ..UnpickOptions::default()
    };
    let run = apply(&mut s, &opts).unwrap();
    let d = decision(&run, "orders", "line_items");
    assert_eq!(d.action, Action::KeepNested);
    assert_eq!(d.guard, Some("rejected"));
    assert!(!src_tables(&s).contains(&"orders_line_items".to_string()));
    assert!(names(s.conn(), &src("orders")).contains(&"line_items".to_string()));
    // The rest is unpicked as before.
    assert!(src_tables(&s).contains(&"orders_related_skus".to_string()));
}

/// Orders whose line items each hold a list of discounts: three fields,
/// since a two-field list with no pointer is kept whole.
const SECOND_ROUND: &str = "CREATE TABLE orders AS SELECT CAST(i AS INTEGER) AS order_id,
         list_transform(range(1 + i % 3), lambda j: {
             'sku': 's' || (j % 2),
             'qty': CAST(1 + j % 2 AS INTEGER),
             'discounts': list_transform(range((i + j) % 4), lambda k: {
                 'code': 'D' || (k % 2), 'amount': CAST(k % 2 + 0.5 AS DECIMAL(9,2)),
                 'reason': 'r' || (k % 2)})}) AS line_items
     FROM range(1, 121) r(i);";

#[test]
fn a_second_round_looks_inside_a_new_table() {
    let mut s = Session::from_sql(SECOND_ROUND, TypingRequest::Floor).unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let d = decision(&run, "orders_line_items", "discounts");
    assert_eq!(d.action, Action::ExtractTable, "{:?}", d.evidence);
    let x = d.extraction.as_ref().unwrap();
    assert_eq!(x.name, "orders_line_items_discounts");
    assert_eq!(x.key, ["order_id", "position", "position_2"]);
    let conn = s.conn();
    assert_eq!(
        names(conn, &src("orders_line_items_discounts")),
        [
            "order_id",
            "position",
            "position_2",
            "code",
            "amount",
            "reason"
        ]
    );
    assert!(!names(conn, &src("orders_line_items")).contains(&"discounts".to_string()));
    let total: i64 = conn
        .query_row(
            "SELECT sum((i + j) % 4) FROM range(1, 121) a(i), range(3) b(j) WHERE j < 1 + i % 3",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let table = src("orders_line_items_discounts");
    assert_eq!(count(conn, &format!("SELECT * FROM {table}")), total);
    assert_eq!(
        count(
            conn,
            &format!("SELECT DISTINCT order_id, position, position_2 FROM {table}")
        ),
        total
    );
    // Each discount points at the line item it came from.
    assert_eq!(
        count(
            conn,
            &format!(
                "SELECT * FROM {table} d JOIN {} l USING (order_id, position)",
                src("orders_line_items")
            )
        ),
        total
    );
    let names: Vec<&str> = run.derived.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(
        names,
        ["orders", "orders_line_items", "orders_line_items_discounts"]
    );
}

#[test]
fn a_sampled_session_reads_full_parents_for_overlap() {
    let dir = tempfile::tempdir().unwrap();
    let path = file_db(
        dir.path(),
        "baskets.duckdb",
        "CREATE TABLE skus AS SELECT 'S' || lpad(CAST(i AS VARCHAR), 5, '0') AS sku
             FROM range(1, 5001) r(i);
         CREATE TABLE baskets AS SELECT CAST(i AS INTEGER) AS basket_id,
             list_transform(range(2 + i % 3), lambda j:
                 'S' || lpad(CAST(1 + (i * 7 + j * 977) % 5000 AS VARCHAR), 5, '0')) AS items
             FROM range(1, 5001) r(i);",
    );
    let tables: Vec<SourceTable> = ["baskets", "skus"]
        .iter()
        .map(|t| SourceTable {
            name: t.to_string(),
            relation: t.to_string(),
            source_file: None,
            source_part: None,
            fields: Vec::new(),
        })
        .collect();
    let mut s = Session::over(
        &path,
        &tables,
        Some(50),
        SessionTyping::Request(TypingRequest::Floor),
    )
    .unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let d = decision(&run, "baskets", "items");
    assert_eq!(d.action, Action::ExtractTable, "{:?}", d.evidence);
    let x = d.extraction.as_ref().unwrap();
    assert_eq!(x.kind, ExtractKind::ListOfKeys);
    assert_eq!(x.targets[0].table, "skus");
    let full: i64 = s
        .conn()
        .query_row(
            "SELECT count(*) FROM (SELECT DISTINCT basket_id, unnest(items) FROM \"full\".main.baskets)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(s.full_rows("baskets_items"), Some(full));
    assert_eq!(s.full_rows("baskets"), Some(5000));
    // The session's own relation holds the sample's rows only.
    assert!(count(s.conn(), &format!("SELECT * FROM {}", src("baskets_items"))) < full);
}

/// `sql` run on `conn`: its row count and a sum of its rows' hashes, which
/// two relations share only when they hold the same rows.
fn fingerprint(conn: &Connection, sql: &str) -> (i64, String) {
    conn.query_row(
        &format!(
            "SELECT count(*), CAST(coalesce(sum(CAST(hash(r) AS HUGEINT)), 0) AS VARCHAR) FROM ({sql}) r"
        ),
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap_or_else(|e| panic!("{sql}\n{e}"))
}

fn read_only(path: &Path) -> Connection {
    let config = duckdb::Config::default()
        .access_mode(duckdb::AccessMode::ReadOnly)
        .unwrap();
    Connection::open_with_flags(path, config).unwrap()
}

#[test]
fn derived_sql_runs_against_the_file_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (mut s, path) = orders_session(dir.path(), "");
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let file = read_only(&path);
    for d in &run.derived {
        let sql = run.sql_for(&d.name, &|t| quote(t)).unwrap();
        assert_eq!(d.sql.tables(), ["orders"], "{}", d.name);
        assert_eq!(
            fingerprint(&file, &sql),
            fingerprint(s.conn(), &format!("SELECT * FROM {}", src(&d.name))),
            "{}",
            d.name
        );
    }
    assert!(run.sql_for("customers", &|t| quote(t)).is_none());

    // A keyless file table is numbered by its rowid, so its tables' SQL
    // gives the very rows; so does a second round's table and an envelope.
    for (file_name, build, count) in [
        ("events.duckdb", KEYLESS, 2),
        ("rounds.duckdb", SECOND_ROUND, 3),
        ("envelope.duckdb", ENVELOPE, 1),
    ] {
        let at = file_db(dir.path(), file_name, build);
        let mut s = Session::attach_unpicked(&at, TypingRequest::Floor).unwrap();
        let run = apply(&mut s, &UnpickOptions::default()).unwrap();
        let file = read_only(&at);
        assert_eq!(run.derived.len(), count, "{file_name}");
        for d in &run.derived {
            let sql = run.sql_for(&d.name, &|t| quote(t)).unwrap();
            assert_eq!(
                fingerprint(&file, &sql),
                fingerprint(s.conn(), &format!("SELECT * FROM {}", src(&d.name))),
                "{file_name}: {}",
                d.name
            );
        }
    }
}

/// `s` when FineType's profile typed it, else `None` with a line saying the
/// test is skipped, which `DOVETAIL_REQUIRE_PROFILED` makes a failure.
fn profiled(s: Session) -> Option<Session> {
    if matches!(s.typing, TypingSource::Profiled { .. }) {
        return Some(s);
    }
    assert!(
        std::env::var_os("DOVETAIL_REQUIRE_PROFILED").is_none(),
        "DOVETAIL_REQUIRE_PROFILED is set but FineType's profile is unavailable: {:?}",
        s.typing
    );
    eprintln!(
        "skipping: FineType's profile is unavailable: {:?}",
        s.typing
    );
    None
}

/// The pinned release types leaves inside structs, lists and maps in place,
/// cities among them, which the floor leaves untyped.
#[test]
fn the_pinned_finetype_types_nested_leaves() {
    let build = "CREATE TABLE people AS SELECT i AS id,
            {'email': 'u' || i || '@example.com',
             'home': {'city': ['London', 'Paris', 'Berlin', 'Madrid', 'Rome', 'Vienna',
                               'Lisbon', 'Dublin', 'Oslo', 'Prague'][1 + i % 10],
                      'floor': i % 7},
             'visits': i} AS contact,
            MAP {'primary': 'https://example.com/p/' || i} AS links,
            ['a' || i || '@example.com', 'b' || i || '@example.org'] AS emails
        FROM range(200) r(i);";
    let Some(mut s) = profiled(Session::from_sql(build, TypingRequest::Best).unwrap()) else {
        return;
    };
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    assert_eq!(run.warnings(), Vec::<String>::new());
    assert_eq!(run.typing, "profiled");
    let leaf = |column: &str, path: &str| {
        run.nested_types
            .get(&("people".to_string(), column.to_string()))
            .and_then(|leaves| leaves.get(path))
            .map(String::as_str)
    };
    let all = &run.nested_types;
    assert_eq!(
        leaf("contact", "email"),
        Some("identity.person.email"),
        "{all:?}"
    );
    assert_eq!(
        leaf("contact", "home.city"),
        Some("geography.location.city"),
        "{all:?}"
    );
    assert_eq!(leaf("contact", "visits"), None, "only text leaves: {all:?}");
    assert_eq!(
        leaf("links", "[*].value"),
        Some("technology.internet.url"),
        "{all:?}"
    );
    assert!(leaf("links", "[*].key").is_some(), "{all:?}");
    assert_eq!(
        leaf("emails", "[*]"),
        Some("identity.person.email"),
        "{all:?} {:?}",
        run.decisions
    );
}

/// Labelling the values and keys by FineType's profile changes none of the
/// orders fixture's decisions.
#[test]
fn the_pinned_finetype_unpicks_the_orders_fixture_as_the_floor_does() {
    let build = fixture("build.sql");
    let Some(mut best) = profiled(Session::from_sql(&build, TypingRequest::Best).unwrap()) else {
        return;
    };
    let mut floor = Session::from_sql(&build, TypingRequest::Floor).unwrap();
    let decided = |s: &mut Session| {
        apply(s, &UnpickOptions::default())
            .unwrap()
            .decisions
            .into_iter()
            .map(|d| {
                (
                    d.table,
                    d.column_path,
                    d.action,
                    d.extraction.map(|x| x.name),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(decided(&mut best), decided(&mut floor));
}

/// A keyless table that is not the file's has no row id: it is numbered
/// afresh, and the tables reading that numbering say so.
#[test]
fn a_keyless_table_built_in_memory_is_numbered_afresh() {
    let mut s = Session::from_sql(KEYLESS, TypingRequest::Floor).unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let numbering = |name: &str| {
        run.derived
            .iter()
            .find(|d| d.name == name)
            .unwrap()
            .numbering
    };
    assert_eq!(numbering("events"), Some(RowNumbering::Afresh));
    assert_eq!(numbering("events_items"), Some(RowNumbering::Afresh));
}

/// A table with a key numbers nothing.
#[test]
fn a_keyed_parents_tables_number_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (mut s, _) = orders_session(dir.path(), "");
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    assert!(run.derived.iter().all(|d| d.numbering.is_none()));
}

/// Inline XML formatting tags (`<i>`, `<sub>`, `<math>`) beside `#text` never
/// become extra tables, neither inside a `TextStruct` (which still unwraps to
/// `#text`) nor in a second-round table extracted from a list of mixed-content
/// elements such as PubMed's `AbstractText`.
#[test]
fn inline_formatting_beside_text_does_not_become_extra_tables() {
    let sql = "
        CREATE TABLE articles AS
        SELECT
            i AS pmid,
            {
                '#text': 'Study of CO2 and x' || i,
                'i': [
                    {'#text': 'ital1', 'b': 'bold1', 'sup': '1'},
                    {'#text': 'ital2', 'b': 'bold2', 'sup': '2'}
                ],
                'sub': [
                    {'#text': '2', 'i': 'x', 'b': 'y'},
                    {'#text': '3', 'i': 'z', 'b': 'w'}
                ]
            } AS title,
            [
                {
                    '#text': 'Background for ' || i,
                    'label': 'BACKGROUND',
                    'i': [
                        {'#text': 'term1', 'b': 'b1', 'sup': 's1'},
                        {'#text': 'term2', 'b': 'b2', 'sup': 's2'}
                    ],
                    'math': [
                        {'mi': 'R', 'mn': '2', 'mo': '='},
                        {'mi': 'x', 'mn': '1', 'mo': '+'}
                    ]
                },
                {
                    '#text': 'Results for ' || i,
                    'label': 'RESULTS',
                    'i': [
                        {'#text': 'term3', 'b': 'b3', 'sup': 's3'},
                        {'#text': 'term4', 'b': 'b4', 'sup': 's4'}
                    ],
                    'math': [
                        {'mi': 'p', 'mn': '0.01', 'mo': '<'},
                        {'mi': 'n', 'mn': '50', 'mo': '='}
                    ]
                }
            ] AS abstracts
        FROM range(1, 31) t(i);
    ";
    let mut s = Session::from_sql(sql, TypingRequest::Floor).unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();

    let col_type = |cols: &[(String, String)], name: &str| -> String {
        cols.iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("no column {name} in {cols:?}"))
            .1
            .clone()
    };

    // `title` unwraps to `#text` (a VARCHAR in the rewritten table), and its
    // inline children are marked dropped with the unwrap rather than kept.
    let title = decision(&run, "articles", "title");
    assert_eq!(title.action, Action::SimplifyOrRepack);
    assert_eq!(title.simplify, Some(SimplifyKind::UnwrapText));
    let article_cols = described(s.conn(), &src("articles"));
    assert_eq!(col_type(&article_cols, "title"), "VARCHAR");
    for tag in ["title.i", "title.sub"] {
        let d = decision(&run, "articles", tag);
        assert_eq!(d.action, Action::KeepNested, "{tag}: {d:?}");
        assert_eq!(d.guard, Some("inline_markup"), "{tag}: {d:?}");
        assert_eq!(d.kept_as, None, "{tag} was dropped on unwrap: {d:?}");
        assert!(
            d.evidence[0].contains("dropped when title unwraps to #text"),
            "{tag}: {:?}",
            d.evidence
        );
    }

    // `abstracts` extracts as one real table, and its inline formatting tags
    // (`i`, `math`) genuinely stay nested as columns in round 2 rather than
    // spawning junk tables.
    let abstracts = decision(&run, "articles", "abstracts");
    assert_eq!(abstracts.action, Action::ExtractTable);
    let extracted_names: Vec<&str> = run
        .derived
        .iter()
        .filter(|d| d.extraction.is_some())
        .map(|d| d.name.as_str())
        .collect();
    assert_eq!(extracted_names, ["articles_abstracts"]);
    let abstract_cols = described(s.conn(), &src("articles_abstracts"));
    for tag in ["i", "math"] {
        let d = decision(&run, "articles_abstracts", tag);
        assert_eq!(d.action, Action::KeepNested, "{tag}: {d:?}");
        assert_eq!(d.guard, Some("inline_markup"), "{tag}: {d:?}");
        assert_eq!(
            d.kept_as,
            Some(dovetail_core::nested_key::KeptAs::List),
            "{tag}: {d:?}"
        );
        assert!(
            col_type(&abstract_cols, tag).ends_with("[]"),
            "{tag} should exist as a nested list column: {abstract_cols:?}"
        );
    }

    // Ossie model projection omits paths dropped on unwrap from `kept_nested`
    // while keeping top-level nested columns that exist in `articles_abstracts`.
    let dir = tempfile::tempdir().unwrap();
    let db_path = file_db(dir.path(), "pubmed.duckdb", sql);
    let (model, _) = dovetail_core::ossie::run_model(&dovetail_core::ossie::ModelRequest {
        db: db_path,
        packages: None,
        pass: dovetail_core::ossie::Verified::Sample,
        base: None,
        verify: None,
        name: "pubmed".into(),
        typing: TypingRequest::Floor,
        unpick: true,
    })
    .unwrap();
    let ds = |name: &str| {
        model
            .datasets
            .iter()
            .find(|d| d.name == name)
            .unwrap_or_else(|| panic!("no dataset {name}"))
    };
    let articles_ds = ds("articles");
    assert!(
        articles_ds.meta.kept_nested.is_empty(),
        "dropped unwrap_text children must not appear in kept_nested: {:?}",
        articles_ds.meta.kept_nested
    );
    assert!(
        articles_ds
            .meta
            .simplified_columns
            .iter()
            .any(|c| c.column == "title" && c.action == "unwrap_text"),
        "{:?}",
        articles_ds.meta.simplified_columns
    );
    let kept_abstract_cols: Vec<&str> = ds("articles_abstracts")
        .meta
        .kept_nested
        .iter()
        .map(|k| k.column.as_str())
        .collect();
    assert_eq!(kept_abstract_cols, ["i", "math"]);
}

/// A single-row XML document holding a `TextStruct` whose inline formatting
/// list has 20 or more entries (`>= ENVELOPE_MIN_RATIO`) must not be unwrapped
/// as an envelope: `body` still unwraps to `#text` and `body.i` is dropped with
/// the unwrap rather than extracted.
#[test]
fn inline_formatting_on_a_single_row_is_not_unwrapped_as_an_envelope() {
    let sql = "
        CREATE TABLE doc AS
        SELECT
            'doc-1' AS id,
            {
                '#text': 'A long document with many italicised terms',
                'i': list_transform(
                    range(1, 26),
                    lambda j: {'#text': 'term-' || j, 'b': 'b-' || j, 'sup': 's-' || j}
                )
            } AS body;
    ";
    let mut s = Session::from_sql(sql, TypingRequest::Floor).unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();

    // Still one row (never unwrapped as an envelope over `body.i`).
    assert_eq!(
        count(s.conn(), &format!("SELECT count(*) FROM {}", src("doc"))),
        1
    );
    let doc_cols = described(s.conn(), &src("doc"));
    assert_eq!(
        doc_cols
            .iter()
            .find(|(n, _)| n == "body")
            .map(|(_, t)| t.as_str()),
        Some("VARCHAR")
    );
    let body = decision(&run, "doc", "body");
    assert_eq!(body.action, Action::SimplifyOrRepack);
    assert_eq!(body.simplify, Some(SimplifyKind::UnwrapText));
    let inline = decision(&run, "doc", "body.i");
    assert_eq!(inline.action, Action::KeepNested, "{inline:?}");
    assert_eq!(inline.guard, Some("inline_markup"), "{inline:?}");
    assert_eq!(inline.kept_as, None, "{inline:?}");
    assert!(
        inline.evidence[0].contains("dropped when body unwraps to #text"),
        "{:?}",
        inline.evidence
    );
    assert!(
        run.derived.iter().all(|d| d.extraction.is_none()),
        "{:?}",
        run.derived
    );
}
