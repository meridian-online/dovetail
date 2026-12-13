//! The SQL that unpicks or neatens a nested column, run on the bundled DuckDB:
//! each statement's rows are compared with a hand-written equivalent, both ways
//! and with equal counts, and its column names with the ones expected.

use std::collections::BTreeMap;
use std::path::Path;

use duckdb::Connection;

use dovetail_core::evidence::Session;
use dovetail_core::finetype_ext::TypingRequest;
use dovetail_core::nested_evidence::{nested_evidence, table_keys};
use dovetail_core::nested_type::{parse_type, NestedType};
use dovetail_core::unpick::{
    propose, Action, Decision, ExtractKind, Extraction, Scores, SimplifyKind, PARENT_ROW,
};
use dovetail_core::unpick_sql::{
    extraction_sql, numbered_sql, parent_sql, repack_keys_sql, simplify_expr, Template,
};

fn quote(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn db(sql: &str) -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(sql)
        .unwrap_or_else(|e| panic!("{sql}\n{e}"));
    conn
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(&format!("SELECT count(*) FROM ({sql})"), [], |r| r.get(0))
        .unwrap_or_else(|e| panic!("{sql}\n{e}"))
}

fn names(conn: &Connection, sql: &str) -> Vec<String> {
    let mut stmt = conn
        .prepare(&format!("DESCRIBE {sql}"))
        .unwrap_or_else(|e| panic!("{sql}\n{e}"));
    let rows = stmt.query_map([], |r| r.get(0)).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

/// `got` and `want` hold the same rows, as many of each, under `columns`.
fn assert_same(conn: &Connection, got: &str, want: &str, columns: &[&str]) {
    assert_eq!(names(conn, got), columns, "columns of\n{got}");
    for (a, b) in [(got, want), (want, got)] {
        let extra = count(conn, &format!("({a}) EXCEPT ALL ({b})"));
        assert_eq!(extra, 0, "rows of\n{a}\nnot in\n{b}");
    }
    assert_eq!(count(conn, got), count(conn, want), "row counts\n{got}");
}

fn rendered(t: &Template) -> String {
    t.render(&|name| quote(name))
}

/// Each path's type, read from the table.
fn path_types(conn: &Connection, table: &str, paths: &[&str]) -> BTreeMap<String, NestedType> {
    paths
        .iter()
        .map(|p| {
            let expr = p.split('.').map(quote).collect::<Vec<_>>().join(".");
            let ty: String = conn
                .query_row(
                    &format!(
                        "SELECT column_type FROM (DESCRIBE SELECT {expr} FROM {})",
                        quote(table)
                    ),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            (p.to_string(), parse_type(&ty).unwrap())
        })
        .collect()
}

fn columns(conn: &Connection, table: &str) -> Vec<(String, NestedType)> {
    let mut stmt = conn.prepare(&format!("DESCRIBE {}", quote(table))).unwrap();
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .unwrap();
    rows.map(|r| {
        let (n, t) = r.unwrap();
        (n, parse_type(&t).unwrap())
    })
    .collect()
}

fn strings(xs: &[&str]) -> Vec<String> {
    xs.iter().map(|x| x.to_string()).collect()
}

fn extraction(kind: ExtractKind, parent: &str, paths: &[&str], key: &[&str]) -> Extraction {
    Extraction {
        name: format!("{parent}_x"),
        kind,
        parent: parent.into(),
        paths: strings(paths),
        key: strings(key),
        parent_key: Vec::new(),
        targets: Vec::new(),
        item_column: None,
        source_column: None,
        filter: None,
    }
}

fn decision(table: &str, path: &str, action: Action) -> Decision {
    Decision {
        table: table.into(),
        column_path: path.into(),
        duckdb_type: String::new(),
        action,
        extraction: None,
        simplify: None,
        kept_as: None,
        scores: Scores {
            extract: 0.0,
            simplify: 0.0,
            keep: 0.0,
        },
        evidence: Vec::new(),
        guard: None,
    }
}

fn extracted(x: Extraction, path: &str) -> Decision {
    let mut d = decision(&x.parent.clone(), path, Action::ExtractTable);
    d.extraction = Some(x);
    d
}

fn neatened(table: &str, path: &str, kind: SimplifyKind) -> Decision {
    let mut d = decision(table, path, Action::SimplifyOrRepack);
    d.simplify = Some(kind);
    d
}

fn child(conn: &Connection, x: &Extraction, parent_key: &[&str]) -> String {
    let paths: Vec<&str> = x.paths.iter().map(String::as_str).collect();
    let types = path_types(conn, &x.parent, &paths);
    rendered(&extraction_sql(x, &strings(parent_key), &types).unwrap())
}

fn parent(
    conn: &Connection,
    table: &str,
    decisions: &[Decision],
    keys: &BTreeMap<String, Vec<String>>,
) -> String {
    let cols = columns(conn, table);
    rendered(&parent_sql(table, &cols, decisions, false, keys).unwrap())
}

fn no_keys() -> BTreeMap<String, Vec<String>> {
    BTreeMap::new()
}

// --- One test per kind of table ----------------------------------------------

#[test]
fn list_of_keys_is_distinct_and_skips_null_and_empty_lists() {
    let conn = db("CREATE TABLE orders AS SELECT * FROM (VALUES
            (1, ['P1', 'P2', 'P1']), (2, NULL), (3, []), (4, ['P3', NULL]))
            v(order_id, related_skus);
        CREATE TABLE f AS SELECT * FROM (VALUES
            ('a', ['\"x\"'::JSON, '{\"y\": \">=1\"}'::JSON, '\"x\"'::JSON]), ('b', NULL))
            v(name, deps);");
    let mut x = extraction(
        ExtractKind::ListOfKeys,
        "orders",
        &["related_skus"],
        &["order_id", "related_sku"],
    );
    x.item_column = Some("related_sku".into());
    assert_same(
        &conn,
        &child(&conn, &x, &["order_id"]),
        "VALUES (1, 'P1'), (1, 'P2'), (4, 'P3')",
        &["order_id", "related_sku"],
    );

    // A JSON list maps each element to its string or its first key.
    let mut j = extraction(ExtractKind::ListOfKeys, "f", &["deps"], &["name", "dep"]);
    j.item_column = Some("dep".into());
    assert_same(
        &conn,
        &child(&conn, &j, &["name"]),
        "VALUES ('a', 'x'), ('a', 'y')",
        &["name", "dep"],
    );
}

#[test]
fn list_of_records_numbers_from_one_and_skips_null_and_empty_lists() {
    let conn = db("CREATE TABLE orders AS SELECT * FROM (VALUES
            (1, [{'sku': 'P1', 'qty': 2}, {'sku': 'P2', 'qty': 1}]),
            (2, NULL),
            (3, []),
            (4, [NULL, {'sku': 'P3', 'qty': 5}]),
            (5, [{'sku': 'P1', 'qty': 2}, {'sku': 'P1', 'qty': 2}]))
            v(order_id, line_items);
        CREATE TABLE m AS SELECT * FROM (VALUES (1, [MAP {'a': 1}, MAP {'b': 2}])) v(id, bags);");
    let x = extraction(
        ExtractKind::ListOfRecords,
        "orders",
        &["line_items"],
        &["order_id", "position"],
    );
    assert_same(
        &conn,
        &child(&conn, &x, &["order_id"]),
        "VALUES (1, 1, 'P1', 2), (1, 2, 'P2', 1), (4, 2, 'P3', 5), (5, 1, 'P1', 2), (5, 2, 'P1', 2)",
        &["order_id", "position", "sku", "qty"],
    );

    // A list of maps keeps each map whole in one column, named for the list.
    let m = extraction(
        ExtractKind::ListOfRecords,
        "m",
        &["bags"],
        &["id", "position"],
    );
    assert_same(
        &conn,
        &child(&conn, &m, &["id"]),
        "VALUES (1, 1, MAP {'a': 1}), (1, 2, MAP {'b': 2})",
        &["id", "position", "bag"],
    );
}

#[test]
fn map_keys_spread_a_struct_value() {
    let conn = db("CREATE TABLE f AS SELECT * FROM (VALUES
            ('a', MAP {'arm64': {'url': 'u1', 'sha': 's1'}, 'x86': {'url': 'u2', 'sha': 's2'}}),
            ('b', NULL),
            ('c', MAP {}::MAP(VARCHAR, STRUCT(url VARCHAR, sha VARCHAR))),
            ('d', MAP {'arm64': {'url': 'u3', 'sha': NULL}}))
            v(name, files);
        CREATE TABLE g AS SELECT * FROM (VALUES (1, MAP {'en': 'hello', 'fr': 'bonjour'})) v(id, words);");
    let mut x = extraction(ExtractKind::MapKeys, "f", &["files"], &["name", "key"]);
    x.item_column = Some("key".into());
    assert_same(
        &conn,
        &child(&conn, &x, &["name"]),
        "VALUES ('a', 'arm64', 'u1', 's1'), ('a', 'x86', 'u2', 's2'), ('d', 'arm64', 'u3', NULL)",
        &["name", "key", "url", "sha"],
    );
    let mut y = extraction(ExtractKind::MapKeys, "g", &["words"], &["id", "key"]);
    y.item_column = Some("key".into());
    assert_same(
        &conn,
        &child(&conn, &y, &["id"]),
        "VALUES (1, 'en', 'hello'), (1, 'fr', 'bonjour')",
        &["id", "key", "value"],
    );
}

#[test]
fn homogeneous_struct_unpivots_its_field_names() {
    let conn = db("CREATE TABLE f AS SELECT * FROM (VALUES
            ('a', {'arm64': {'url': 'u1', 'sha': 's1'}, 'x86': {'url': 'u2', 'sha': 's2'}}),
            ('b', NULL),
            ('c', {'arm64': NULL, 'x86': {'url': 'u3', 'sha': 's3'}}))
            v(name, files);");
    let mut x = extraction(
        ExtractKind::HomogeneousStruct,
        "f",
        &["files"],
        &["name", "key"],
    );
    x.item_column = Some("key".into());
    assert_same(
        &conn,
        &child(&conn, &x, &["name"]),
        "VALUES ('a', 'arm64', 'u1', 's1'), ('a', 'x86', 'u2', 's2'), ('c', 'x86', 'u3', 's3')",
        &["name", "key", "url", "sha"],
    );
}

#[test]
fn zipped_arrays_unnest_in_lockstep() {
    let conn = db("CREATE TABLE f AS SELECT * FROM (VALUES
            ('a', ['b', 'c'], ['old', 'clash']),
            ('b', NULL, NULL),
            ('c', [], []),
            ('d', ['e'], ['why', 'extra']),
            ('e', NULL, ['only']))
            v(name, conflicts_with, conflicts_with_reasons);");
    let x = extraction(
        ExtractKind::ZippedArrays,
        "f",
        &["conflicts_with", "conflicts_with_reasons"],
        &["name", "position"],
    );
    // A row whose lists disagree keeps every element, the shorter padded.
    assert_same(
        &conn,
        &child(&conn, &x, &["name"]),
        "VALUES ('a', 1, 'b', 'old'), ('a', 2, 'c', 'clash'), ('d', 1, 'e', 'why'),
                ('d', 2, NULL, 'extra'), ('e', 1, NULL, 'only')",
        &[
            "name",
            "position",
            "conflicts_with",
            "conflicts_with_reason",
        ],
    );
}

#[test]
fn combined_siblings_name_their_list() {
    let conn = db("CREATE TABLE f AS SELECT * FROM (VALUES
            ('a', ['x', 'y', 'x'], ['z']),
            ('b', NULL, []),
            ('c', ['x'], ['x']))
            v(name, dependencies, build_dependencies);
        CREATE TABLE s AS SELECT * FROM (VALUES
            (1, {'open': [{'id': 'v1', 'score': 3}], 'patched': [{'id': 'v2', 'score': 1}, {'id': 'v3', 'score': 2}]}),
            (2, {'open': NULL, 'patched': []}))
            v(id, vulnerabilities);");
    let mut x = extraction(
        ExtractKind::CombinedSiblings,
        "f",
        &["build_dependencies", "dependencies"],
        &["name", "kind", "dependency"],
    );
    x.item_column = Some("dependency".into());
    x.source_column = Some("kind".into());
    assert_same(
        &conn,
        &child(&conn, &x, &["name"]),
        "VALUES ('a', 'dependencies', 'x'), ('a', 'dependencies', 'y'),
                ('a', 'build_dependencies', 'z'),
                ('c', 'dependencies', 'x'), ('c', 'build_dependencies', 'x')",
        &["name", "kind", "dependency"],
    );

    // Lists of records combine with a position.
    let mut r = extraction(
        ExtractKind::CombinedSiblings,
        "s",
        &["vulnerabilities.open", "vulnerabilities.patched"],
        &["id", "kind", "position"],
    );
    r.source_column = Some("kind".into());
    assert_same(
        &conn,
        &child(&conn, &r, &["id"]),
        "VALUES (1, 'open', 1, 'v1', 3), (1, 'patched', 1, 'v2', 1), (1, 'patched', 2, 'v3', 2)",
        &["id", "kind", "position", "id_2", "score"],
    );
}

#[test]
fn subtype_array_carries_its_discriminator() {
    let conn = db("CREATE TABLE events AS SELECT * FROM (VALUES
            (1, 'shot', {'freeze_frame': [{'player': 7, 'x': 1.5}, {'player': 9, 'x': 2.5}]}),
            (2, 'pass', NULL),
            (3, 'shot', {'freeze_frame': []}),
            (4, 'shot', {'freeze_frame': NULL}))
            v(id, type, shot);");
    let mut x = extraction(
        ExtractKind::SubtypeArray,
        "events",
        &["shot.freeze_frame"],
        &["id", "position"],
    );
    x.filter = Some("type".into());
    assert_same(
        &conn,
        &child(&conn, &x, &["id"]),
        "VALUES (1, 1, 'shot', 7, 1.5), (1, 2, 'shot', 9, 2.5)",
        &["id", "position", "type", "player", "x"],
    );
}

// --- One test per neatening --------------------------------------------------

#[test]
fn unwrap_struct_takes_its_only_field() {
    let conn = db("CREATE TABLE f AS SELECT * FROM (VALUES
            ('a', {'sha256': 'abc'}), ('b', NULL)) v(name, checksum);");
    let d = neatened("f", "checksum", SimplifyKind::UnwrapStruct);
    assert_same(
        &conn,
        &parent(&conn, "f", &[d], &no_keys()),
        "VALUES ('a', 'abc'), ('b', NULL)",
        &["name", "checksum"],
    );
}

#[test]
fn unwrap_text_takes_the_text_field() {
    let conn = db("CREATE TABLE f AS SELECT * FROM (VALUES
            (1, {'#text': 'hello', 'lang': 'en'}), (2, NULL)) v(id, note);");
    let d = neatened("f", "note", SimplifyKind::UnwrapText);
    assert_same(
        &conn,
        &parent(&conn, "f", &[d], &no_keys()),
        "VALUES (1, 'hello'), (2, NULL)",
        &["id", "note"],
    );
}

#[test]
fn collapse_singleton_takes_the_first_element() {
    let conn = db("CREATE TABLE f AS SELECT * FROM (VALUES
            (1, [{'name': 'A', 'email': 'a@x'}]), (2, NULL), (3, [])) v(id, contacts);");
    let d = neatened("f", "contacts", SimplifyKind::CollapseSingleton);
    assert_same(
        &conn,
        &parent(&conn, "f", &[d], &no_keys()),
        "VALUES (1, {'name': 'A', 'email': 'a@x'}), (2, NULL), (3, NULL)",
        &["id", "contacts"],
    );
}

#[test]
fn repack_struct_makes_a_field_per_key() {
    let conn = db("CREATE TABLE f AS SELECT * FROM (VALUES
            (1, [{'key': 'size', 'value': 'L'}, {'key': 'colour', 'value': 'red'}]),
            (2, [{'key': 'colour', 'value': 'blue'}]),
            (3, []),
            (4, NULL))
            v(id, attributes);");
    let keys_sql = rendered(
        &repack_keys_sql(
            "f",
            &strings(&["attributes"]),
            &path_types(&conn, "f", &["attributes"])["attributes"],
        )
        .unwrap(),
    );
    let mut stmt = conn.prepare(&keys_sql).unwrap();
    let keys: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(keys, ["colour", "size"]);
    let d = neatened("f", "attributes", SimplifyKind::RepackStruct);
    let repack = BTreeMap::from([("attributes".to_string(), keys)]);
    assert_same(
        &conn,
        &parent(&conn, "f", &[d], &repack),
        "VALUES (1, {'colour': 'red', 'size': 'L'}),
                (2, {'colour': 'blue', 'size': NULL}),
                (3, {'colour': NULL, 'size': NULL}),
                (4, NULL::STRUCT(colour VARCHAR, size VARCHAR))",
        &["id", "attributes"],
    );
    // Keys that collide as DuckDB names, or none at all, cannot make a struct.
    let ty = &path_types(&conn, "f", &["attributes"])["attributes"];
    let path = strings(&["attributes"]);
    let kind = SimplifyKind::RepackStruct;
    assert!(simplify_expr(&path, ty, kind, &strings(&["A", "a"])).is_err());
    assert!(simplify_expr(&path, ty, kind, &[]).is_err());
}

#[test]
fn repack_map_keeps_the_first_value_of_a_key() {
    let conn = db("CREATE TABLE f AS SELECT * FROM (VALUES
            (1, [{'name': 'a', 'value': '1'}, {'name': 'b', 'value': '2'}, {'name': 'a', 'value': '3'}, {'name': NULL, 'value': '4'}]),
            (2, []),
            (3, NULL))
            v(id, attrs);");
    let d = neatened("f", "attrs", SimplifyKind::RepackMap);
    assert_same(
        &conn,
        &parent(&conn, "f", &[d], &no_keys()),
        "VALUES (1, MAP {'a': '1', 'b': '2'}), (2, MAP {}::MAP(VARCHAR, VARCHAR)), (3, NULL)",
        &["id", "attrs"],
    );
}

// --- Parents, quoting, keys and templates ------------------------------------

#[test]
fn parent_sql_drops_extracted_fields_and_keeps_the_rest() {
    let conn = db("CREATE TABLE f AS SELECT * FROM (VALUES
            ('a', {'stable': {'files': {'arm64': 'u1', 'x86': 'u2', 'all': 'u3'}, 'rebuild': 1}, 'tag': 't'},
                  {'only': [1, 2]}, [1, 2], 'x'),
            ('b', NULL, NULL, NULL, 'y'),
            ('c', {'stable': NULL, 'tag': 'u'}, {'only': NULL}, [], 'z'))
            v(name, bottle, wrapper, ids, plain);");
    let files = extraction(
        ExtractKind::HomogeneousStruct,
        "f",
        &["bottle.stable.files"],
        &["name", "key"],
    );
    let only = extraction(
        ExtractKind::ListOfRecords,
        "f",
        &["wrapper.only"],
        &["name", "position"],
    );
    let ids = extraction(ExtractKind::ListOfKeys, "f", &["ids"], &["name", "id"]);
    let decisions = [
        extracted(files, "bottle.stable.files"),
        extracted(only, "wrapper.only"),
        extracted(ids, "ids"),
        decision("f", "bottle", Action::KeepNested),
        decision("other", "plain", Action::ExtractTable),
    ];
    // bottle keeps stable.rebuild and tag; wrapper, left with nothing, goes.
    assert_same(
        &conn,
        &parent(&conn, "f", &decisions, &no_keys()),
        "VALUES ('a', {'stable': {'rebuild': 1}, 'tag': 't'}, 'x'),
                ('b', NULL, 'y'),
                ('c', {'stable': NULL, 'tag': 'u'}, 'z')",
        &["name", "bottle", "plain"],
    );
    // A decision naming no column of the table is an error, not a silent drop.
    let cols = columns(&conn, "f");
    let ghost = [extracted(
        extraction(ExtractKind::ListOfKeys, "f", &["ghost"], &["name", "g"]),
        "ghost",
    )];
    assert!(parent_sql("f", &cols, &ghost, false, &no_keys()).is_err());
}

#[test]
fn identifiers_needing_quotes_survive() {
    let conn = db(r##"CREATE TABLE "my orders" AS SELECT * FROM (VALUES
            ('it''s', [{'#text': 'one', 'group': 1}, {'#text': 'two', 'group': 2}],
                      {'#text': 'note', 'lang': 'en'},
                      [{'key': 'it''s', 'value': 'v1'}, {'key': '{{x}}', 'value': 'v2'}],
                      ['k''1', 'k''1']),
            ('plain', NULL, NULL, NULL, NULL))
            v("from", "a ""b", "#text", "select", "{{x}}");"##);
    let records = extraction(
        ExtractKind::ListOfRecords,
        "my orders",
        &["a \"b"],
        &["from", "position"],
    );
    assert_same(
        &conn,
        &child(&conn, &records, &["from"]),
        "VALUES ('it''s', 1, 'one', 1), ('it''s', 2, 'two', 2)",
        &["from", "position", "#text", "group"],
    );
    let mut keys = extraction(
        ExtractKind::ListOfKeys,
        "my orders",
        &["{{x}}"],
        &["from", "{{x}}"],
    );
    keys.item_column = Some("{{x}}".into());
    assert_same(
        &conn,
        &child(&conn, &keys, &["from"]),
        "VALUES ('it''s', 'k''1')",
        &["from", "{{x}}"],
    );
    let decisions = [
        extracted(records, "a \"b"),
        extracted(keys, "{{x}}"),
        neatened("my orders", "#text", SimplifyKind::UnwrapText),
        neatened("my orders", "select", SimplifyKind::RepackStruct),
    ];
    let repack = BTreeMap::from([("select".to_string(), strings(&["it's", "{{x}}"]))]);
    assert_same(
        &conn,
        &parent(&conn, "my orders", &decisions, &repack),
        r##"SELECT * FROM (VALUES
            ('it''s', 'note', {'it''s': 'v1', '{{x}}': 'v2'}),
            ('plain', NULL, NULL::STRUCT("it's" VARCHAR, "{{x}}" VARCHAR)))
            v("from", "#text", "select")"##,
        &["from", "#text", "select"],
    );
}

#[test]
fn a_composite_parent_key_is_carried() {
    let conn = db("CREATE TABLE stores AS SELECT * FROM (VALUES
            ('north', 1, ['a', 'b']), ('south', 1, ['c']), ('north', 2, NULL))
            v(region, id, staff);");
    let mut x = extraction(
        ExtractKind::ListOfKeys,
        "stores",
        &["staff"],
        &["region", "id", "staff"],
    );
    x.item_column = Some("staff".into());
    assert_same(
        &conn,
        &child(&conn, &x, &["region", "id"]),
        "VALUES ('north', 1, 'a'), ('north', 1, 'b'), ('south', 1, 'c')",
        &["region", "id", "staff"],
    );
}

#[test]
fn a_keyless_parent_and_its_children_share_one_numbering() {
    let conn = db("CREATE TABLE t AS SELECT * FROM (VALUES
            ('x', [{'a': 1}, {'a': 2}]), ('x', [{'a': 3}]), ('y', NULL)) v(label, items);");
    // The numbering is computed once and both queries read it.
    let numbered = rendered(&numbered_sql("t").unwrap());
    conn.execute_batch(&format!("CREATE TABLE t_numbered AS {numbered}"))
        .unwrap();
    let to_numbered = |name: &str| {
        assert_eq!(name, "t");
        quote("t_numbered")
    };
    let x = extraction(
        ExtractKind::ListOfRecords,
        "t",
        &["items"],
        &[PARENT_ROW, "position"],
    );
    let types = path_types(&conn, "t", &["items"]);
    let kid = extraction_sql(&x, &strings(&[PARENT_ROW]), &types)
        .unwrap()
        .render(&to_numbered);
    let cols = columns(&conn, "t");
    let par = parent_sql("t", &cols, &[extracted(x, "items")], true, &no_keys())
        .unwrap()
        .render(&to_numbered);
    assert_eq!(names(&conn, &par), ["parent_row", "label"]);
    assert_eq!(names(&conn, &kid), ["parent_row", "position", "a"]);
    let joined = format!(
        "SELECT p.label, c.a FROM ({par}) p JOIN ({kid}) c USING (parent_row) ORDER BY c.a"
    );
    assert_same(
        &conn,
        &joined,
        "VALUES ('x', 1), ('x', 2), ('x', 3)",
        &["label", "a"],
    );
    assert_eq!(count(&conn, &par), 3);
}

#[test]
fn template_names_and_renders_its_tables() {
    let t = Template {
        text: "SELECT * FROM {{b}} JOIN {{a}} USING (k) JOIN {{b}} USING (k) WHERE s = '{{}}'"
            .into(),
    };
    assert_eq!(t.tables(), ["a", "b"]);
    assert_eq!(
        t.render(&|n| format!("src.{}", quote(n))),
        "SELECT * FROM src.\"b\" JOIN src.\"a\" USING (k) JOIN src.\"b\" USING (k) WHERE s = '{'"
    );
    let conn = db("CREATE TABLE \"my orders\" AS SELECT 1 AS id, ['a'] AS skus;");
    let mut x = extraction(
        ExtractKind::ListOfKeys,
        "my orders",
        &["skus"],
        &["id", "sku"],
    );
    x.item_column = Some("sku".into());
    let types = path_types(&conn, "my orders", &["skus"]);
    let made = extraction_sql(&x, &strings(&["id"]), &types).unwrap();
    assert_eq!(made.tables(), ["my orders"]);
    assert_eq!(count(&conn, &rendered(&made)), 1);
    // An envelope replaces its whole table and is not built here.
    let envelope = extraction(ExtractKind::Envelope, "my orders", &["skus"], &["id"]);
    assert!(extraction_sql(&envelope, &strings(&["id"]), &types).is_err());
    // A relation name a placeholder cannot hold is refused.
    let mut braced = x.clone();
    braced.parent = "a}b".into();
    assert!(extraction_sql(&braced, &strings(&["id"]), &types).is_err());
}

// --- The committed fixture ---------------------------------------------------

fn fixture(file: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/role-fixtures/nested-orders")
        .join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn the_orders_fixture_unpicks_into_its_answer() {
    let build = fixture("build.sql");
    let session = Session::from_sql(&build, TypingRequest::Floor).unwrap();
    let keys = table_keys(&session).unwrap();
    let evidence = nested_evidence(&session, &keys).unwrap();
    let decisions = propose(&evidence, &keys, &[]);
    let summary: Vec<(String, Action, Option<ExtractKind>, Option<SimplifyKind>)> = decisions
        .iter()
        .map(|d| {
            (
                d.column_path.clone(),
                d.action,
                d.extraction.as_ref().map(|x| x.kind),
                d.simplify,
            )
        })
        .collect();
    use Action::*;
    assert_eq!(
        summary,
        [
            (
                "attributes".into(),
                SimplifyOrRepack,
                None,
                Some(SimplifyKind::RepackStruct)
            ),
            (
                "billing_contacts".into(),
                SimplifyOrRepack,
                None,
                Some(SimplifyKind::CollapseSingleton)
            ),
            (
                "line_items".into(),
                ExtractTable,
                Some(ExtractKind::ListOfRecords),
                None
            ),
            (
                "note".into(),
                SimplifyOrRepack,
                None,
                Some(SimplifyKind::UnwrapText)
            ),
            (
                "related_skus".into(),
                ExtractTable,
                Some(ExtractKind::ListOfKeys),
                None
            ),
            ("shipping_address".into(), KeepNested, None, None),
            ("tags".into(), KeepNested, None, None),
        ]
    );

    let conn = db(&build);
    let cols = columns(&conn, "orders");
    let types: BTreeMap<String, NestedType> = cols.iter().cloned().collect();
    let mut repack = BTreeMap::new();
    for d in decisions
        .iter()
        .filter(|d| d.simplify == Some(SimplifyKind::RepackStruct))
    {
        let path = vec![d.column_path.clone()];
        let sql = rendered(&repack_keys_sql("orders", &path, &types[&d.column_path]).unwrap());
        let mut stmt = conn.prepare(&sql).unwrap();
        let keys: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        repack.insert(d.column_path.clone(), keys);
    }
    let mut made = Vec::new();
    for d in decisions.iter().filter(|d| d.action == ExtractTable) {
        let x = d.extraction.as_ref().unwrap();
        let sql = extraction_sql(x, &strings(&["order_id"]), &types).unwrap();
        made.push(format!(
            "CREATE TABLE got_{} AS {};",
            x.name,
            rendered(&sql)
        ));
    }
    let par = parent_sql("orders", &cols, &decisions, false, &repack).unwrap();
    made.push(format!("CREATE TABLE got_orders AS {};", rendered(&par)));
    conn.execute_batch(&made.join("\n")).unwrap();
    conn.execute_batch(&fixture("answer.sql")).unwrap();

    assert_same(
        &conn,
        "SELECT * FROM got_orders_line_items",
        "SELECT * FROM orders_line_items",
        &["order_id", "position", "sku", "qty", "unit_price"],
    );
    assert_eq!(count(&conn, "SELECT * FROM got_orders_line_items"), 626);
    assert_same(
        &conn,
        "SELECT * FROM got_orders_related_skus",
        "SELECT * FROM orders_related_skus",
        &["order_id", "related_sku"],
    );
    assert_eq!(count(&conn, "SELECT * FROM got_orders_related_skus"), 301);
    // The repacked struct's fields are sorted, the answer's are not: compare
    // them by name.
    let flat = "SELECT order_id, customer_id, placed_at, shipping_address, tags,
                       attributes.colour, attributes.size, attributes.gift, attributes.channel,
                       attributes.promo, attributes.source, billing_contacts, note FROM ";
    assert_same(
        &conn,
        &format!("{flat} got_orders"),
        &format!("{flat} orders"),
        &[
            "order_id",
            "customer_id",
            "placed_at",
            "shipping_address",
            "tags",
            "colour",
            "size",
            "gift",
            "channel",
            "promo",
            "source",
            "billing_contacts",
            "note",
        ],
    );
    assert_eq!(
        names(&conn, "got_orders"),
        names(&conn, "orders"),
        "the parent's columns, in order"
    );
}
