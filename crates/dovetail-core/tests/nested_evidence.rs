//! Nested evidence: every nested column of a session's database measured in
//! DuckDB, one summary row per nested path, written to
//! `memory.nested_evidence`.

use std::collections::BTreeMap;
use std::path::Path;

use dovetail_core::evidence::Session;
use dovetail_core::finetype_ext::TypingRequest;
use dovetail_core::nested_evidence::{
    nested_evidence, table_keys, NestedColumnEvidence, Shape, ELEMENT_SAMPLE, NESTED_MAX_FIELDS,
    PARALLEL_MIN_COFILLED_ROWS, PARALLEL_MIN_COFILLED_SHARE,
};
use dovetail_core::unpick::{propose, Action, ExtractKind};

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/role-fixtures")
        .join(name)
        .join("build.sql");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn session(sql: &str) -> Session {
    Session::from_sql(sql, TypingRequest::Floor).expect("the build SQL runs")
}

fn measure(s: &Session) -> Vec<NestedColumnEvidence> {
    let keys = table_keys(s).expect("table keys");
    nested_evidence(s, &keys).expect("nested evidence")
}

fn run(sql: &str) -> Vec<NestedColumnEvidence> {
    measure(&session(sql))
}

/// Rows keyed `table.column_path`.
fn by_path(rows: &[NestedColumnEvidence]) -> BTreeMap<String, NestedColumnEvidence> {
    rows.iter()
        .map(|r| (format!("{}.{}", r.table, r.column_path), r.clone()))
        .collect()
}

#[test]
fn orders_fixture_measures_as_expected() {
    let ev = by_path(&run(&fixture("nested-orders")));
    let li = &ev["orders.line_items"];
    assert_eq!(li.shape, Shape::ListStruct);
    let lengths = li.lengths.as_ref().unwrap();
    assert_eq!((lengths.min, lengths.max), (1, 5));
    assert!(
        li.inner_ids.iter().any(|i| i.field == "sku"
            && i.points_at
                .as_ref()
                .is_some_and(|k| k.table == "products" && k.overlap == 1.0)),
        "{:#?}",
        li.inner_ids
    );
    let rs = &ev["orders.related_skus"];
    assert_eq!(rs.shape, Shape::ListScalar);
    assert_eq!(rs.key_overlaps[0].table, "products");
    assert_eq!(rs.key_overlaps[0].column, "sku");
    assert_eq!(rs.key_overlaps[0].overlap, 1.0);
    assert!(rs.key_overlaps[0].types_agree);
    assert!(ev["orders.tags"]
        .key_overlaps
        .iter()
        .all(|k| k.overlap < 0.5));
    assert_eq!(
        ev["orders.billing_contacts"]
            .lengths
            .as_ref()
            .unwrap()
            .fixed,
        Some(1)
    );
    let kv = ev["orders.attributes"].key_value.as_ref().unwrap();
    assert_eq!(
        (kv.key_field.as_str(), kv.value_field.as_str()),
        ("key", "value")
    );
    assert_eq!((kv.distinct_keys, kv.max_duplicate_keys_per_row), (6, 1));
    assert!(kv.key_reuse > 0.9);
    assert_eq!(ev["orders.note"].shape, Shape::TextStruct);
    assert_eq!(ev["orders.shipping_address"].shape, Shape::Struct);
    assert!(!ev["orders.shipping_address"].field_names_look_like_values);
    assert_eq!(ev["orders.shipping_address"].non_null_rows, 200);
    assert_eq!(ev["orders.shipping_address"].rows, 200);
    // Only nested columns are measured, sorted by table then path.
    let paths: Vec<&String> = ev.keys().collect();
    assert_eq!(
        paths,
        [
            "orders.attributes",
            "orders.billing_contacts",
            "orders.line_items",
            "orders.note",
            "orders.related_skus",
            "orders.shipping_address",
            "orders.tags",
        ]
    );
}

#[test]
fn struct_fields_that_are_values_and_maps() {
    let ev = by_path(&run("CREATE TABLE t AS SELECT
             {'arm64': {'url': 'a' || i}, 'x86': {'url': 'b' || i}, 'linux': {'url': 'c' || i}} AS bottle,
             {'stable': '1.0', 'head': 'main', 'bottle': i % 2 = 0} AS versions,
             MAP {'a': 'x', 'b': 'y' || i} AS m
         FROM range(3) r(i);"));
    let bottle = &ev["t.bottle"];
    assert_eq!(bottle.shape, Shape::Struct);
    assert!(bottle.all_fields_same_type && bottle.field_names_look_like_values);
    assert_eq!(bottle.fields.len(), 3);
    assert!(ev.contains_key("t.bottle.arm64"));
    let versions = &ev["t.versions"];
    assert!(!versions.all_fields_same_type && !versions.field_names_look_like_values);
    let m = &ev["t.m"];
    assert_eq!(m.shape, Shape::Map);
    assert_eq!(m.key_type.as_deref(), Some("VARCHAR"));
    assert_eq!(m.element_type.as_deref(), Some("VARCHAR"));
    assert!(m.field_names_look_like_values);
    let lengths = m.lengths.as_ref().unwrap();
    assert_eq!(
        (lengths.fixed, lengths.distinct_elements),
        (Some(2), Some(2))
    );
}

#[test]
fn parallel_and_sibling_lists() {
    let ev = by_path(&run("CREATE TABLE t AS SELECT
             'f' || i AS name,
             list_transform(range(i % 3), lambda k: 'n' || k) AS names,
             list_transform(range(i % 3), lambda k: 'why' || k) AS reasons,
             list_transform(range((i + 1) % 4), lambda k: 'o' || k) AS others,
             list_transform(range(i % 2 + 1), lambda k: 'f' || ((i + k) % 20)) AS deps,
             list_transform(range(i % 3 + 1), lambda k: 'f' || ((i * 7 + k) % 20)) AS build_deps
         FROM range(20) r(i);"));
    let pair = ["names", "reasons"];
    assert_eq!(ev["t.names"].parallel_group, pair);
    assert_eq!(ev["t.reasons"].parallel_group, pair);
    assert!(ev["t.others"].parallel_group.is_empty());
    assert!(ev["t.deps"].parallel_group.is_empty());
    let deps = &ev["t.deps"];
    assert_eq!(
        (
            deps.key_overlaps[0].table.as_str(),
            deps.key_overlaps[0].column.as_str()
        ),
        ("t", "name")
    );
    assert_eq!(deps.sibling_group, ["build_deps", "deps"]);
    assert_eq!(ev["t.build_deps"].sibling_group, ["build_deps", "deps"]);
    // Lists of values with no target are not siblings, whatever their type.
    for lone in ["t.names", "t.reasons", "t.others"] {
        assert!(ev[lone].sibling_group.is_empty(), "{lone}");
    }
}

/// The parallel group of list `a` in a table whose first `both` rows fill
/// lists `a` and `b` with equal lengths and whose next `only_a` rows fill
/// `a` alone.
fn parallel_group_of(both: i64, only_a: i64) -> Vec<String> {
    let ev = by_path(&run(&format!(
        "CREATE TABLE t AS SELECT
             i AS id,
             list_transform(range(i % 2 + 1), lambda k: 'a' || i || k) AS a,
             CASE WHEN i < {both} THEN list_transform(range(i % 2 + 1), lambda k: 'b' || i || k) END AS b
         FROM range({}) r(i);",
        both + only_a
    )));
    ev["t.a"].parallel_group.clone()
}

#[test]
fn lists_filled_together_on_enough_rows_are_parallel() {
    let pair = vec!["a".to_string(), "b".to_string()];
    let rows = PARALLEL_MIN_COFILLED_ROWS;
    // Always filled together, on just enough rows.
    assert_eq!(parallel_group_of(rows, 0), pair);
    // Filled together on enough rows, with one more filling only one list.
    assert_eq!(parallel_group_of(rows, 1), pair);
    // One row fewer filling both is too few to show their lengths agree by
    // more than chance, when more rows than that fill either.
    assert!(parallel_group_of(rows - 1, 1).is_empty());
    // A table with fewer rows filling either list than the least asks every
    // one of them to fill both.
    assert_eq!(parallel_group_of(rows - 1, 0), pair);
    // Filled together on exactly the least share of the rows filling either.
    let alone = (rows as f64 * (1.0 / PARALLEL_MIN_COFILLED_SHARE - 1.0)).round() as i64;
    assert_eq!(parallel_group_of(rows, alone), pair);
    // One more row filling only one list takes them under it.
    assert!(parallel_group_of(rows, alone + 1).is_empty());
}

/// Two lists with the given lengths, filled together on every row; `keys`
/// makes `a` a list of keys of table `k`.
fn equal_lists(lengths: &[i64], keys: bool) -> String {
    let rows: Vec<String> = lengths
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let a = if keys {
                format!("list_transform(range({n}), lambda k: 'k' || k)")
            } else {
                format!("list_transform(range({n}), lambda k: 'a{i}' || k)")
            };
            format!("({i}, {a}, list_transform(range({n}), lambda k: 'b{i}' || k))")
        })
        .collect();
    format!(
        "CREATE TABLE k AS SELECT 'k' || i AS code FROM range(10) r(i);
         CREATE TABLE t AS SELECT * FROM (VALUES {}) v(id, a, b);",
        rows.join(", ")
    )
}

fn zipped(sql: &str) -> (Vec<String>, Option<ExtractKind>, Vec<String>) {
    let s = session(sql);
    let keys = table_keys(&s).unwrap();
    let rows = nested_evidence(&s, &keys).unwrap();
    let ev = by_path(&rows);
    let d = propose(&rows, &keys, &[])
        .into_iter()
        .find(|d| d.table == "t" && d.column_path == "b")
        .unwrap();
    (
        ev["t.b"].parallel_group.clone(),
        d.extraction.map(|x| x.kind),
        d.evidence,
    )
}

#[test]
fn one_row_filled_by_both_lists_never_aligns_them() {
    for n in [1, 2, 3, 7] {
        let (group, kind, evidence) = zipped(&equal_lists(&[n], true));
        assert!(group.is_empty(), "length {n}");
        assert_ne!(kind, Some(ExtractKind::ZippedArrays), "length {n}");
        assert!(
            evidence
                .iter()
                .any(|e| e.contains("too few rows fill both")),
            "length {n}: {evidence:?}"
        );
    }
}

#[test]
fn four_rows_align_when_chance_is_ruled_out_or_a_list_is_a_table() {
    // Lengths 1 to 4: chance agreement a quarter a row, 1/256 over four.
    let (group, kind, _) = zipped(&equal_lists(&[1, 2, 3, 4], false));
    assert_eq!(group, ["a", "b"]);
    assert_eq!(kind, Some(ExtractKind::ZippedArrays));
    // Lengths 2 and 3: a half a row, a sixteenth over four, so they zip
    // only beside a list that makes a table alone.
    let (group, kind, evidence) = zipped(&equal_lists(&[2, 3, 2, 3], false));
    assert_eq!(group, ["a", "b"]);
    assert_ne!(kind, Some(ExtractKind::ZippedArrays));
    assert!(
        evidence
            .iter()
            .any(|e| e.contains("which chance could explain")),
        "{evidence:?}"
    );
    let (_, kind, _) = zipped(&equal_lists(&[2, 3, 2, 3], true));
    assert_eq!(kind, Some(ExtractKind::ZippedArrays));
    // Every list three long: agreement is certain, so chance is not ruled
    // out and the rows are left to the anchor rule.
    let s = session(&equal_lists(&[3, 3, 3, 3], false));
    let keys = table_keys(&s).unwrap();
    let rows = nested_evidence(&s, &keys).unwrap();
    let ev = by_path(&rows);
    assert_eq!(ev["t.b"].parallel_group, ["a", "b"]);
    assert_eq!(
        ev["t.b"].lengths.as_ref().unwrap().few_aligned_rows,
        Some(4)
    );
    let (_, kind, evidence) = zipped(&equal_lists(&[3, 3, 3, 3], false));
    assert_ne!(kind, Some(ExtractKind::ZippedArrays));
    assert!(
        evidence
            .iter()
            .any(|e| e.contains("which chance could explain")),
        "{evidence:?}"
    );
}

#[test]
fn a_bag_of_codes_beside_a_table_needs_every_row_filled_by_both() {
    // A list of keys on three rows; a bag of codes of the same lengths on
    // two of them. Two of three is half the rows, but below the minimum
    // every row filling either must fill both, so the bag is never zipped.
    let sql = "CREATE TABLE k AS SELECT 'k' || i AS code FROM range(10) r(i);
         CREATE TABLE t AS SELECT * FROM (VALUES
             (0, ['k1'], ['x']),
             (1, ['k2'], ['y']),
             (2, ['k3'], NULL)) v(id, a, b);";
    let (group, kind, evidence) = zipped(sql);
    assert!(group.is_empty());
    assert_ne!(kind, Some(ExtractKind::ZippedArrays));
    assert!(
        evidence
            .iter()
            .any(|e| e.contains("too few rows fill both")),
        "{evidence:?}"
    );
}

#[test]
fn lists_mostly_filled_apart_are_judged_alone() {
    // A cask depends on casks on 44 rows and on formulae on 28; one row
    // names both, with lists of one length. That row says nothing of
    // alignment, so each list is its own bridge.
    let sql = "CREATE TABLE f AS SELECT 'f' || i AS name FROM range(5) r(i);
         CREATE TABLE c AS SELECT
             'c' || i AS token,
             {'cask': CASE WHEN i < 44
                  THEN list_transform(range(i % 2 + 1), lambda k: 'c' || ((i + k + 1) % 72)) END,
              'formula': CASE WHEN i >= 43 AND i < 71
                  THEN list_transform(range(i % 2 + 1), lambda k: 'f' || ((i + k) % 5)) END} AS depends_on
         FROM range(72) r(i);";
    let s = session(sql);
    let keys = table_keys(&s).unwrap();
    let rows = nested_evidence(&s, &keys).unwrap();
    let ev = by_path(&rows);
    assert!(ev["c.depends_on.cask"].parallel_group.is_empty());
    assert!(ev["c.depends_on.formula"].parallel_group.is_empty());
    let decisions = propose(&rows, &keys, &[]);
    let table = |path: &str| {
        let d = decisions
            .iter()
            .find(|d| d.table == "c" && d.column_path == path)
            .unwrap();
        let x = d
            .extraction
            .as_ref()
            .unwrap_or_else(|| panic!("{path}: {:?}", d.evidence));
        (x.kind, x.paths.clone())
    };
    assert_eq!(
        table("depends_on.cask"),
        (ExtractKind::ListOfKeys, vec!["depends_on.cask".to_string()])
    );
    assert_eq!(
        table("depends_on.formula"),
        (
            ExtractKind::ListOfKeys,
            vec!["depends_on.formula".to_string()]
        )
    );
}

#[test]
fn a_map_records_how_widely_its_commonest_key_recurs() {
    // Options: user_agent on 6 of 10 rows. Checksums: each row's own path.
    let sql = "CREATE TABLE t AS SELECT
             'r' || i AS id,
             CASE WHEN i < 6 THEN MAP {'user_agent': 'ua', 'referer': 'r' || i}
                  ELSE MAP {'cookies': 'c' || i} END AS opts,
             CASE WHEN i % 2 = 0 THEN MAP {('patches/' || i || '.diff'): md5('p' || i)}
                  ELSE MAP {('patches/' || i || '.diff'): md5('p' || i),
                            ('patches/' || i || '-2.diff'): md5('q' || i)} END AS sums
         FROM range(10) r(i);";
    let s = session(sql);
    let keys = table_keys(&s).unwrap();
    let rows = nested_evidence(&s, &keys).unwrap();
    let ev = by_path(&rows);
    let share = |p: &str| ev[p].lengths.as_ref().unwrap().top_key_share;
    assert_eq!(share("t.opts"), Some(0.6));
    assert_eq!(share("t.sums"), Some(0.1));
    let decisions = propose(&rows, &keys, &[]);
    let by = |p: &str| decisions.iter().find(|d| d.column_path == p).unwrap();
    assert_eq!(by("opts").action, Action::KeepNested);
    assert_eq!(by("opts").guard, Some("option_bag"));
    assert_eq!(
        by("sums").action,
        Action::ExtractTable,
        "{:?}",
        by("sums").evidence
    );
}

#[test]
fn a_sampled_map_counts_its_commonest_key_over_every_row() {
    // Four entries a row on enough rows that the keys are read on a sample;
    // key `a` is on every row, so its share is 1 however thin the sample.
    let rows = ELEMENT_SAMPLE as i64 / 2;
    let ev = by_path(&run(&format!(
        "CREATE TABLE t AS SELECT
             i AS id,
             MAP {{'a': 'x', ('b' || i): 'y', ('c' || i): 'z', ('d' || i): 'w'}} AS m
         FROM range({rows}) r(i);"
    )));
    let lengths = ev["t.m"].lengths.as_ref().unwrap();
    assert!(lengths.total_elements > ELEMENT_SAMPLE as i64);
    assert_eq!(lengths.top_key_share, Some(1.0));
    assert_eq!(lengths.value_kinds, None);
}

#[test]
fn a_json_map_counts_the_kinds_of_its_values() {
    let ev = by_path(&run(r#"CREATE TABLE t AS SELECT
             i AS id,
             MAP {'user_agent': CAST('"ua"' AS JSON),
                  'cookies': CAST('{"a": 1}' AS JSON),
                  'retries': CAST(CAST(i AS VARCHAR) AS JSON),
                  'ratio': CAST('0.5' AS JSON)} AS mixed,
             MAP {'linux': CAST('{"url": "u"}' AS JSON),
                  'macos': CAST('{"url": "v", "size": 2}' AS JSON)} AS uniform,
             MAP {'linux': CAST('{"url": "u"}' AS JSON),
                  'macos': CAST('null' AS JSON)} AS nulls,
             MAP {'user_agent': CAST(CAST('"ua"' AS JSON) AS VARIANT),
                  'cookies': CAST(CAST('{"a": 1}' AS JSON) AS VARIANT),
                  'retries': CAST(i AS VARIANT)} AS variant
         FROM range(5) r(i);"#));
    let kinds = |p: &str| ev[p].lengths.clone().unwrap().value_kinds.unwrap();
    // Text, object and number (integer and decimal are one kind).
    assert_eq!(kinds("t.mixed"), ["NUMBER", "OBJECT", "TEXT"]);
    assert_eq!(kinds("t.uniform"), ["OBJECT"]);
    // A JSON null is no kind.
    assert_eq!(kinds("t.nulls"), ["OBJECT"]);
    // VARIANT values are counted the same way.
    assert_eq!(kinds("t.variant"), ["NUMBER", "OBJECT", "TEXT"]);
}

#[test]
fn record_lists_with_no_target_are_siblings() {
    let ev = by_path(&run("CREATE TABLE f AS SELECT
             'f' || i AS name,
             {'open': CAST(list_transform(range(i % 3), lambda k: {'id': 'v' || i || k, 'summary': 's'})
                          AS STRUCT(id VARCHAR, summary VARCHAR)[]),
              'patched': CAST(list_transform(range(i % 2), lambda k: {'id': 'w' || i || k, 'summary': 't'})
                          AS STRUCT(id VARCHAR, summary VARCHAR)[])} AS vulnerabilities
         FROM range(10) r(i);"));
    let pair = ["vulnerabilities.open", "vulnerabilities.patched"];
    assert_eq!(ev["f.vulnerabilities.open"].sibling_group, pair);
    assert_eq!(ev["f.vulnerabilities.patched"].sibling_group, pair);
}

#[test]
fn many_sibling_lists_skip_parallel_comparison() {
    let fields: Vec<String> = (0..40).map(|k| format!("l{k} := [r.i, {k}]")).collect();
    let sql = format!(
        "CREATE TABLE s AS SELECT r.i AS id, struct_pack({}) AS lists FROM range(3) r(i);",
        fields.join(", ")
    );
    let ev = by_path(&run(&sql));
    assert_eq!(ev.len(), 41);
    for k in 0..40 {
        let row = &ev[&format!("s.lists.l{k}")];
        assert!(row.parallel_group.is_empty());
        let bounded = row.bounded.as_deref().unwrap_or_default();
        assert!(bounded.contains("40 sibling lists"), "{bounded}");
    }
    assert!(ev["s.lists"].bounded.is_none());
}

#[test]
fn json_lists_arrays_and_maps() {
    let ev = by_path(&run(
        r#"CREATE TABLE k AS SELECT * FROM (VALUES ('a'), ('b'), ('c')) v(code);
         CREATE TABLE j AS SELECT
             i AS id,
             CAST(['"a"', '{"b": 1}', '"c"'] AS JSON[]) AS deps,
             CAST([i, 2.0, 3.0] AS DOUBLE[3]) AS point,
             MAP {'a': i, 'c': 2} AS flags
         FROM range(4) r(i);"#,
    ));
    let deps = &ev["j.deps"];
    assert_eq!(deps.shape, Shape::ListJson);
    assert_eq!(
        (
            deps.key_overlaps[0].table.as_str(),
            deps.key_overlaps[0].column.as_str()
        ),
        ("k", "code")
    );
    assert_eq!(deps.key_overlaps[0].overlap, 1.0);
    assert_eq!(deps.lengths.as_ref().unwrap().distinct_elements, Some(3));
    let point = &ev["j.point"];
    assert_eq!(point.shape, Shape::ListScalar);
    assert_eq!(point.lengths.as_ref().unwrap().fixed, Some(3));
    let flags = &ev["j.flags"];
    assert_eq!(flags.shape, Shape::Map);
    assert_eq!(
        (
            flags.key_overlaps[0].table.as_str(),
            flags.key_overlaps[0].overlap
        ),
        ("k", 1.0)
    );
}

#[test]
fn a_discriminator_explains_a_sparse_struct() {
    let ev = by_path(&run("CREATE TABLE e AS SELECT
             i AS id,
             CASE WHEN i % 2 = 0 THEN 'a' ELSE 'b' END AS kind,
             CASE WHEN i % 2 = 0 THEN {'x': i, 'y': i * 2} END AS shot,
             {'x': i} AS always
         FROM range(40) r(i);"));
    let d = ev["e.shot"]
        .discriminator
        .as_ref()
        .expect("a discriminator");
    assert_eq!(d.column, "kind");
    assert_eq!(d.explained, 1.0);
    // A path that is filled on every row has nothing to explain.
    assert!(ev["e.always"].discriminator.is_none());
}

#[test]
fn all_null_and_empty_columns_measure_without_error() {
    let ev = by_path(&run("CREATE TABLE z AS SELECT
             i AS id,
             CAST(NULL AS STRUCT(a INTEGER)) AS s,
             CAST([] AS INTEGER[]) AS l
         FROM range(5) r(i);
         CREATE TABLE empty (s STRUCT(a INTEGER), l VARCHAR[]);"));
    for path in ["z.s", "z.l", "empty.s", "empty.l"] {
        let row = &ev[path];
        assert_eq!(row.non_null_rows, 0, "{path}");
        assert!(row.lengths.as_ref().is_none_or(|l| l.total_elements == 0));
        assert!(row.discriminator.is_none(), "{path}");
        assert!(
            row.key_overlaps.is_empty() && row.inner_ids.is_empty(),
            "{path}"
        );
    }
    assert_eq!(ev["z.s"].rows, 5);
    assert_eq!(ev["empty.l"].rows, 0);
}

#[test]
fn a_wide_struct_is_bounded() {
    let fields: Vec<String> = (0..=NESTED_MAX_FIELDS)
        .map(|i| {
            if i == 0 {
                "f0 := {'a': r.i}".to_string()
            } else {
                format!("f{i} := r.i")
            }
        })
        .collect();
    let sql = format!(
        "CREATE TABLE w AS SELECT struct_pack({}) AS wide FROM range(2) r(i);",
        fields.join(", ")
    );
    let rows = run(&sql);
    assert_eq!(rows.len(), 1, "no per-field rows");
    assert_eq!(rows[0].column_path, "wide");
    assert_eq!(rows[0].fields.len(), NESTED_MAX_FIELDS + 1);
    assert!(rows[0].bounded.is_some());
}

#[test]
fn a_long_list_is_sampled() {
    let n = ELEMENT_SAMPLE + 5;
    let rows = run(&format!(
        "CREATE TABLE big AS SELECT range({n}) AS l, 1 AS id;"
    ));
    let row = &rows[0];
    // Sampling a long list is estimation, not a measurement cut short.
    assert_eq!(row.bounded, None);
    let lengths = row.lengths.as_ref().unwrap();
    assert_eq!(lengths.total_elements, n as i64);
    assert_eq!(lengths.distinct_elements, Some(ELEMENT_SAMPLE as i64));
}

#[test]
fn awkward_names_measure() {
    let ev = by_path(&run(r#"CREATE TABLE "my ""t""" AS SELECT
             i AS "from",
             {'#text': 'x' || i, 'a"b': ['p', 'q'], 'it''s': {'from': i}} AS "a b"
         FROM range(4) r(i);"#));
    assert_eq!(ev["my \"t\".a b"].shape, Shape::TextStruct);
    assert_eq!(ev["my \"t\".a b"].non_null_rows, 4);
    let list = &ev["my \"t\".a b.a\"b"];
    assert_eq!(list.shape, Shape::ListScalar);
    assert_eq!(list.lengths.as_ref().unwrap().fixed, Some(2));
    assert_eq!(list.parallel_group, Vec::<String>::new());
    assert_eq!(ev["my \"t\".a b.it's"].non_null_rows, 4);
}

#[test]
fn a_flat_database_measures_nothing() {
    let s = session(&fixture("retail"));
    assert!(measure(&s).is_empty());
    let written: i64 = s
        .conn()
        .query_row(
            "SELECT count(*) FROM memory.main.nested_evidence",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(written, 0);
}

#[test]
fn evidence_is_written_to_duckdb() {
    let s = session(&fixture("nested-orders"));
    let rows = measure(&s);
    let written: i64 = s
        .conn()
        .query_row(
            "SELECT count(*) FROM memory.main.nested_evidence",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(written, rows.len() as i64);
    let mut stmt = s
        .conn()
        .prepare(
            "SELECT column_name FROM information_schema.columns
             WHERE table_catalog = 'memory' AND table_name = 'nested_evidence'
             ORDER BY ordinal_position",
        )
        .unwrap();
    let names: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        names,
        [
            "table",
            "column_path",
            "duckdb_type",
            "shape",
            "rows",
            "non_null_rows",
            "lengths",
            "element_type",
            "key_type",
            "fields",
            "all_fields_same_type",
            "field_names_look_like_values",
            "beside_text",
            "key_overlaps",
            "inner_ids",
            "parallel_group",
            "sibling_group",
            "key_value",
            "discriminator",
            "bounded",
        ]
    );
    let (shape, overlap): (String, f64) = s
        .conn()
        .query_row(
            "SELECT shape, key_overlaps[1].overlap FROM memory.main.nested_evidence
             WHERE column_path = 'related_skus'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((shape.as_str(), overlap), ("list_scalar", 1.0));
}

#[test]
fn table_keys_are_filled_and_distinct_scalars() {
    let s = session(&fixture("nested-orders"));
    let keys = table_keys(&s).unwrap();
    let named: Vec<String> = keys
        .iter()
        .map(|k| format!("{}.{}", k.table, k.column))
        .collect();
    assert!(named.contains(&"products.sku".to_string()));
    assert!(named.contains(&"orders.order_id".to_string()));
    assert!(!named.contains(&"orders.customer_id".to_string()));
    assert!(!named.iter().any(|n| n == "orders.line_items"));
}

/// A field filled on only some elements is no inner id, however distinct
/// its few values: a key must be on every element. A field filled on every
/// element and unique is one.
#[test]
fn a_sparse_field_is_no_inner_id() {
    let rows = run(
        "CREATE TABLE orders AS SELECT CAST(i AS INTEGER) AS order_id,
             list_transform(range(3), lambda j: {
                 'note': CASE WHEN j = 0 AND i % 4 = 0 THEN 'note ' || i END,
                 'id': CAST(i * 10 + j AS INTEGER),
                 'qty': CAST(j + 1 AS INTEGER)}) AS lines
         FROM range(40) r(i);",
    );
    let lines = &by_path(&rows)["orders.lines"];
    assert!(
        !lines.inner_ids.iter().any(|i| i.field == "note"),
        "{:#?}",
        lines.inner_ids
    );
    assert!(
        lines
            .inner_ids
            .iter()
            .any(|i| i.field == "id" && i.unique_overall && i.unique_in_parent),
        "{:#?}",
        lines.inner_ids
    );
}
