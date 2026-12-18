//! The Ossie model of a database with nested columns: the tables unpicking
//! proposes, the columns it neatens or keeps nested, the explorer's rulings on
//! them carried through `--base`, and what the full pass checks of them on
//! every row. A database with no nested column is modelled byte for byte as
//! before.

mod common;

use std::path::{Path, PathBuf};

use common::*;
use dovetail_core::finetype_ext::TypingRequest;
use dovetail_core::ossie::{
    read, run_model, write, Dataset, DatasetMeta, DecidedBy, Expression, ExtractedFrom, Field,
    FieldMeta, Grade, Model, ModelRequest, RejectedExtraction, Verified,
};
use serde_json::{Map, Value as Json};

const SCHEMA: &str = include_str!("../../../vendor/ossie/ossie-schema.json");
const ORDERS_GOLDEN: &str = "../../tests/ossie-fixtures/nested-orders.yaml";
const RETAIL_SAMPLE_GOLDEN: &str = "../../tests/ossie-fixtures/retail.sample.ossie.yaml";

fn validate(yaml: &str) {
    let schema: Json = serde_json::from_str(SCHEMA).unwrap();
    let doc: Json = serde_yaml::from_str(yaml).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let errors: Vec<String> = validator
        .iter_errors(&doc)
        .map(|e| format!("{} at {}", e, e.instance_path))
        .collect();
    assert!(errors.is_empty(), "schema errors: {errors:#?}");
}

fn request(db: &Path, pass: Verified) -> ModelRequest {
    ModelRequest {
        db: db.to_path_buf(),
        packages: None,
        pass,
        base: None,
        verify: None,
        name: "nested-orders".to_string(),
        typing: TypingRequest::Floor,
        unpick: true,
    }
}

fn run(req: &ModelRequest) -> (Model, Vec<String>) {
    run_model(req).unwrap_or_else(|e| panic!("{e}"))
}

fn dataset<'a>(m: &'a Model, name: &str) -> &'a Dataset {
    m.datasets
        .iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("no dataset {name} in {:?}", names(m)))
}

fn names(m: &Model) -> Vec<&str> {
    m.datasets.iter().map(|d| d.name.as_str()).collect()
}

/// Write `model` to `dir/<file>` and return the path.
fn save(dir: &Path, file: &str, model: &Model) -> PathBuf {
    let path = dir.join(file);
    std::fs::write(&path, write(model)).unwrap();
    path
}

/// `yaml` with the generator's version replaced, as the goldens hold it.
fn versionless(yaml: &str) -> String {
    let generator = format!("dovetail {}\"", env!("CARGO_PKG_VERSION"));
    assert!(yaml.contains(&generator));
    yaml.replace(&generator, "dovetail VERSION\"")
}

fn golden(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(path)
}

fn read_only(path: &Path) -> duckdb::Connection {
    let config = duckdb::Config::default()
        .access_mode(duckdb::AccessMode::ReadOnly)
        .unwrap();
    duckdb::Connection::open_with_flags(path, config).unwrap()
}

/// An explorer's model holding only `rejected` extractions and `datasets`.
fn base_with(rejected: Vec<RejectedExtraction>, datasets: Vec<Dataset>) -> Model {
    let mut m = read("version: 0.2.0.dev0\nname: nested-orders\ndatasets: []\n").unwrap();
    m.datasets = datasets;
    m.meta.rejected_extractions = rejected;
    m
}

/// A dataset's `source` as a relation to read from: a query in parentheses, or
/// a table's name as it is.
fn from_source(source: &str) -> String {
    let head = source.trim_start().to_ascii_uppercase();
    match head.starts_with("SELECT") || head.starts_with("WITH") {
        true => format!("({source})"),
        false => source.to_string(),
    }
}

fn rejection(dataset: &str, column_path: &str) -> RejectedExtraction {
    RejectedExtraction {
        dataset: dataset.to_string(),
        column_path: column_path.to_string(),
        extra: Map::new(),
    }
}

#[test]
fn the_orders_model_matches_its_golden() {
    let dir = tempfile::tempdir().unwrap();
    let db = nested_orders_db(dir.path());
    let (m, warnings) = run(&request(&db, Verified::Sample));
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(
        names(&m),
        [
            "customers",
            "orders",
            "orders_line_items",
            "orders_related_skus",
            "products"
        ]
    );
    let items = dataset(&m, "orders_line_items");
    let from = items.meta.extracted_from.as_ref().unwrap();
    assert_eq!(
        (
            from.dataset.as_str(),
            from.column_path.as_slice(),
            from.kind.as_str()
        ),
        ("orders", &["line_items".to_string()][..], "list_of_records")
    );
    assert!(!items.meta.extraction_evidence.is_empty());
    let scores = items.meta.extraction_scores.as_ref().unwrap();
    assert_eq!(
        scores.keys().collect::<Vec<_>>(),
        ["extract", "simplify", "keep"]
    );
    let orders = dataset(&m, "orders");
    let kept: Vec<(&str, &str)> = orders
        .meta
        .kept_nested
        .iter()
        .map(|k| (k.column.as_str(), k.kept_as.as_str()))
        .collect();
    assert_eq!(kept, [("shipping_address", "struct"), ("tags", "list")]);
    let simplified: Vec<(&str, &str)> = orders
        .meta
        .simplified_columns
        .iter()
        .map(|s| (s.column.as_str(), s.action.as_str()))
        .collect();
    assert_eq!(
        simplified,
        [
            ("attributes", "repack_struct"),
            ("billing_contacts", "collapse_singleton"),
            ("note", "unwrap_text")
        ]
    );
    assert!(orders
        .meta
        .simplified_columns
        .iter()
        .all(|s| s.warning.is_none() && !s.sql.is_empty()));
    let fields: Vec<&str> = orders.fields.iter().map(|f| f.name.as_str()).collect();
    assert!(!fields.contains(&"line_items") && !fields.contains(&"related_skus"));
    let address = orders
        .fields
        .iter()
        .find(|f| f.name == "shipping_address")
        .unwrap();
    assert_eq!(
        address.datatype,
        Some(dovetail_core::ossie::Datatype::Opaque)
    );
    let joins: Vec<(&str, &str)> = m
        .relationships
        .iter()
        .filter(|r| r.from == "orders_line_items")
        .map(|r| (r.to.as_str(), r.meta.evidence.unpicked.as_deref().unwrap()))
        .collect();
    assert_eq!(joins, [("orders", "parent"), ("products", "target")]);
    assert!(m
        .relationships
        .iter()
        .filter(|r| r.from == "orders")
        .all(|r| r.meta.evidence.unpicked.is_none()));

    let yaml = write(&m);
    validate(&yaml);
    assert_eq!(write(&read(&yaml).unwrap()), yaml, "the model reads back");
    let yaml = versionless(&yaml);
    let path = golden(ORDERS_GOLDEN);
    if std::env::var_os("DOVETAIL_WRITE_OSSIE_GOLDEN").is_some() {
        std::fs::write(&path, &yaml).unwrap();
    }
    let held = std::fs::read_to_string(&path).expect("the golden exists");
    assert_eq!(yaml, held, "{ORDERS_GOLDEN}");
}

/// Orders whose line items each hold a list of discounts, so a second round
/// unpicks a table the first one made.
const SECOND_ROUND: &str = "CREATE TABLE orders AS SELECT CAST(i AS INTEGER) AS order_id,
         list_transform(range(1 + i % 3), lambda j: {
             'sku': 's' || (j % 2),
             'qty': CAST(1 + j % 2 AS INTEGER),
             'discounts': list_transform(range((i + j) % 4), lambda k: {
                 'code': 'D' || (k % 2), 'amount': CAST(k % 2 + 0.5 AS DECIMAL(9,2)),
                 'reason': 'r' || (k % 2)})}) AS line_items
     FROM range(1, 121) r(i);";

/// A table with no key, whose children point at it by its row id.
const KEYLESS: &str = "CREATE TABLE events AS SELECT
        i % 5 AS id, 'kind ' || (i % 3) AS label,
        list_transform(range(1 + i % 3), lambda j: {'sku': 's' || (j % 2), 'qty': j % 2, 'note': 'n' || i})
            AS items
    FROM range(40) r(i);";

/// A one-row table holding a long list: an envelope.
const ENVELOPE: &str = "CREATE TABLE t AS SELECT
         CAST({'total': 60} AS STRUCT(total INTEGER)) AS meta,
         CAST(list_transform(range(60), lambda i: {'id': i, 'name': 'n' || i})
              AS STRUCT(id INTEGER, name VARCHAR)[]) AS results;";

fn file_db(dir: &Path, name: &str, sql: &str) -> PathBuf {
    let path = dir.join(name);
    duckdb::Connection::open(&path)
        .unwrap()
        .execute_batch(sql)
        .unwrap();
    path
}

/// An envelope whose elements have a field named as an outer column: the
/// model keeps each once, the folded one under the header.
#[test]
fn an_envelope_keeps_a_folded_column_apart_from_an_element_field() {
    let dir = tempfile::tempdir().unwrap();
    let db = file_db(
        dir.path(),
        "clash.duckdb",
        "CREATE TABLE t AS SELECT {'total': 60, 'page': 1} AS meta,
             list_transform(range(60), lambda i: {
                 'id': i, 'meta': {'tag': 'a' || (i % 4), 'lang': 'en'}}) AS results;",
    );
    let (m, warnings) = run(&request(&db, Verified::Sample));
    assert!(warnings.is_empty(), "{warnings:?}");
    let kept: Vec<&str> = dataset(&m, "t")
        .meta
        .kept_nested
        .iter()
        .map(|k| k.column.as_str())
        .collect();
    assert_eq!(kept, ["header.meta", "meta"]);
    validate(&write(&m));
}

#[test]
fn every_dataset_source_runs_against_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let raw_dir = dir.path().join("raw");
    std::fs::create_dir_all(&raw_dir).unwrap();
    let dbs = [
        (nested_orders_db(dir.path()), 5, None),
        (
            build_raw_db_from(&raw_dir, &nested_orders_build_sql()),
            5,
            None,
        ),
        (
            file_db(dir.path(), "rounds.duckdb", SECOND_ROUND),
            3,
            Some("orders_line_items_discounts"),
        ),
        (file_db(dir.path(), "events.duckdb", KEYLESS), 2, None),
        (file_db(dir.path(), "envelope.duckdb", ENVELOPE), 1, None),
    ];
    for (db, datasets, second) in dbs {
        let (m, warnings) = run(&request(&db, Verified::Sample));
        assert!(warnings.is_empty(), "{}: {warnings:?}", db.display());
        assert_eq!(
            m.datasets.len(),
            datasets,
            "{}: {:?}",
            db.display(),
            names(&m)
        );
        if let Some(second) = second {
            let d = dataset(&m, second);
            assert_eq!(
                d.meta.extracted_from.as_ref().unwrap().dataset,
                "orders_line_items"
            );
        }
        let file = read_only(&db);
        for d in &m.datasets {
            let rows: i64 = file
                .query_row(
                    &format!("SELECT count(*) FROM {}", from_source(&d.source)),
                    [],
                    |r| r.get(0),
                )
                .unwrap_or_else(|e| panic!("{}: {}: {e}\n{}", db.display(), d.name, d.source));
            assert_eq!(
                Some(u64::try_from(rows).unwrap()),
                d.meta.rows,
                "{}: {}",
                db.display(),
                d.name
            );
            // Every numbering here is the file's own row id: reproducible.
            assert!(
                d.meta.warnings.is_empty(),
                "{}: {:?}",
                d.name,
                d.meta.warnings
            );
        }
    }
}

#[test]
fn a_flat_model_is_byte_identical() {
    let dir = tempfile::tempdir().unwrap();
    let db = build_raw_retail_db(dir.path());
    let held = std::fs::read_to_string(golden(RETAIL_SAMPLE_GOLDEN)).unwrap();
    for unpick in [true, false] {
        let req = ModelRequest {
            packages: Some(retail_packages_dir()),
            name: "retail".to_string(),
            unpick,
            ..request(&db, Verified::Sample)
        };
        let (m, warnings) = run(&req);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(versionless(&write(&m)), held, "unpick {unpick}");
    }
}

#[test]
fn the_new_keys_round_trip() {
    let held = std::fs::read_to_string(golden(ORDERS_GOLDEN)).unwrap();
    let mut m = read(&held).unwrap();
    assert_eq!(write(&m), held);

    let items = m
        .datasets
        .iter_mut()
        .find(|d| d.name == "orders_line_items")
        .unwrap();
    let from = items.meta.extracted_from.as_mut().unwrap();
    from.extra
        .insert("explorer_note".into(), Json::from("keep the lines"));
    let written = write(&m);
    let back = read(&written).unwrap();
    let from = dataset(&back, "orders_line_items")
        .meta
        .extracted_from
        .clone()
        .unwrap();
    assert_eq!(from.extra["explorer_note"], "keep the lines");
    assert_eq!(write(&back), written);
    // The unknown key is written after the ones dovetail knows.
    assert!(written.contains(r#""kind":"list_of_records","explorer_note":"keep the lines"}"#));
}

#[test]
fn a_rejected_extraction_keeps_the_column() {
    let dir = tempfile::tempdir().unwrap();
    let db = nested_orders_db(dir.path());
    let base = base_with(vec![rejection("orders", "line_items")], Vec::new());
    let base_path = save(dir.path(), "base.ossie.yaml", &base);
    let (m, _) = run(&ModelRequest {
        base: Some(base_path),
        ..request(&db, Verified::Sample)
    });
    assert!(!names(&m).contains(&"orders_line_items"), "{:?}", names(&m));
    assert!(m
        .relationships
        .iter()
        .all(|r| r.from != "orders_line_items"));
    let orders = dataset(&m, "orders");
    assert!(orders.fields.iter().any(|f| f.name == "line_items"));
    let kept = orders
        .meta
        .kept_nested
        .iter()
        .find(|k| k.column == "line_items")
        .unwrap();
    assert!(kept.reason.contains("explorer rejected"), "{}", kept.reason);
    assert_eq!(m.meta.rejected_extractions, base.meta.rejected_extractions);
    // The other extraction still happens.
    assert!(names(&m).contains(&"orders_related_skus"));
}

/// The explorer's own table of order tags, unnested from `orders.tags`.
fn orders_tags() -> Dataset {
    let field = |name: &str| Field {
        name: name.to_string(),
        expression: Expression::sql(name),
        datatype: None,
        meta: FieldMeta {
            decided_by: DecidedBy::Analyst,
            ..FieldMeta::default()
        },
        extensions: Vec::new(),
        extras: Default::default(),
    };
    Dataset {
        name: "orders_tags".to_string(),
        source: "SELECT order_id, unnest(tags) AS tag FROM orders".to_string(),
        description: Some("The explorer's tags".to_string()),
        primary_key: Vec::new(),
        fields: vec![field("order_id"), field("tag")],
        metrics: Vec::new(),
        meta: DatasetMeta {
            decided_by: DecidedBy::Analyst,
            extracted_from: Some(ExtractedFrom {
                dataset: "orders".to_string(),
                column_path: vec!["tags".to_string()],
                kind: "list_of_keys".to_string(),
                extra: Map::new(),
            }),
            ..DatasetMeta::default()
        },
        extensions: Vec::new(),
        extras: Default::default(),
    }
}

#[test]
fn an_explorers_extracted_dataset_is_used_and_carried() {
    let dir = tempfile::tempdir().unwrap();
    let db = nested_orders_db(dir.path());
    let base = base_with(Vec::new(), vec![orders_tags()]);
    let base_path = save(dir.path(), "base.ossie.yaml", &base);
    for pass in [Verified::Sample, Verified::Full] {
        let (m, warnings) = run(&ModelRequest {
            base: Some(base_path.clone()),
            ..request(&db, pass)
        });
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(dataset(&m, "orders_tags"), &orders_tags());
        // Roles and joins ran with it present: dovetail found its join to orders.
        let join = m
            .relationships
            .iter()
            .find(|r| r.from == "orders_tags")
            .unwrap_or_else(|| panic!("no join from orders_tags: {:?}", m.relationships));
        assert_eq!(
            (join.to.as_str(), join.meta.decided_by),
            ("orders", DecidedBy::Dovetail)
        );
        assert!(dataset(&m, "orders")
            .meta
            .role_evidence
            .iter()
            .any(|e| e.contains("orders_tags")));
    }
}

/// An explorer's dataset of `source`, extracted from `from`'s `path`, with
/// these fields.
fn explorer_of(name: &str, source: &str, from: &str, path: &str, fields: &[&str]) -> Dataset {
    let mut d = orders_tags();
    d.name = name.to_string();
    d.source = source.to_string();
    d.description = None;
    d.fields = fields
        .iter()
        .map(|f| {
            let mut field = orders_tags().fields[0].clone();
            field.name = f.to_string();
            field.expression = Expression::sql(*f);
            field
        })
        .collect();
    let x = d.meta.extracted_from.as_mut().unwrap();
    x.dataset = from.to_string();
    x.column_path = vec![path.to_string()];
    d
}

/// An explorer's dataset reading a table unpicking made, or another of the
/// explorer's, that sorts after it is made in both passes, and its joins are
/// measured on the full data as on the sample.
#[test]
fn an_explorers_dataset_reading_one_that_sorts_after_it_is_measured() {
    let dir = tempfile::tempdir().unwrap();
    let db = nested_orders_db(dir.path());
    // In the explorer's file, each reader before what it reads.
    let base = base_with(
        Vec::new(),
        vec![
            explorer_of(
                "active_items",
                "SELECT order_id, sku, qty FROM orders_line_items WHERE qty > 0",
                "orders",
                "line_items",
                &["order_id", "sku", "qty"],
            ),
            explorer_of(
                "active_tags",
                "SELECT order_id, count(*) AS tag_count FROM orders_tags GROUP BY order_id",
                "orders",
                "tags",
                &["order_id", "tag_count"],
            ),
            orders_tags(),
        ],
    );
    let base_path = save(dir.path(), "base.ossie.yaml", &base);
    let (sample, warnings) = run(&ModelRequest {
        base: Some(base_path.clone()),
        ..request(&db, Verified::Sample)
    });
    assert!(warnings.is_empty(), "{warnings:?}");
    let proposal = save(dir.path(), "sample.ossie.yaml", &sample);
    let (full, warnings) = run(&ModelRequest {
        base: Some(base_path),
        verify: Some(proposal),
        ..request(&db, Verified::Full)
    });
    assert!(warnings.is_empty(), "{warnings:?}");
    for m in [&sample, &full] {
        for name in ["active_items", "active_tags"] {
            let d = dataset(m, name);
            assert!(
                !d.meta
                    .role_evidence
                    .iter()
                    .any(|e| e.starts_with("not checked")),
                "{:?} {name}: {:?}",
                m.meta.pass,
                d.meta.role_evidence
            );
            let joins: Vec<_> = m
                .relationships
                .iter()
                .filter(|r| r.from == name || r.to == name)
                .collect();
            assert!(!joins.is_empty(), "{:?}: no join on {name}", m.meta.pass);
            for r in joins {
                assert!(
                    r.meta.warning.is_none(),
                    "{:?} {}: {:?}",
                    m.meta.pass,
                    r.name,
                    r.meta.warning
                );
            }
        }
    }
}

/// Two explorer datasets of the same shape (`active_tags` beside `orders_tags`),
/// and an explorer dataset of the same shape as a table unpicking made
/// (`active_line_items` beside `orders_line_items`), are never combined: each
/// stays its own dataset with its own joins in the sample pass, and the full
/// pass verifies that proposal without warning.
#[test]
fn two_same_shaped_explorer_datasets_are_not_combined() {
    let dir = tempfile::tempdir().unwrap();
    let db = nested_orders_db(dir.path());
    let active_tags = explorer_of(
        "active_tags",
        "SELECT order_id, tag FROM orders_tags WHERE tag <> ''",
        "orders",
        "tags",
        &["order_id", "tag"],
    );
    let orders_tags = orders_tags();
    let active_line_items = explorer_of(
        "active_line_items",
        "SELECT order_id, position, sku, qty, unit_price FROM orders_line_items WHERE qty > 0",
        "orders",
        "line_items",
        &["order_id", "position", "sku", "qty", "unit_price"],
    );
    let base = base_with(
        Vec::new(),
        vec![
            active_tags.clone(),
            orders_tags.clone(),
            active_line_items.clone(),
        ],
    );
    let base_path = save(dir.path(), "base.ossie.yaml", &base);

    let (sample, warnings) = run(&ModelRequest {
        base: Some(base_path.clone()),
        ..request(&db, Verified::Sample)
    });
    assert!(warnings.is_empty(), "{warnings:?}");
    let proposal = save(dir.path(), "sample.ossie.yaml", &sample);

    let (full, warnings) = run(&ModelRequest {
        base: Some(base_path.clone()),
        verify: Some(proposal),
        ..request(&db, Verified::Full)
    });
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(full.meta.sample_rows, sample.meta.sample_rows);

    let (fresh, warnings) = run(&ModelRequest {
        base: Some(base_path),
        ..request(&db, Verified::Full)
    });
    assert!(warnings.is_empty(), "{warnings:?}");

    for m in [&sample, &full, &fresh] {
        assert!(
            m.datasets.iter().all(|d| d.meta.combination.is_none()),
            "{:?}: unexpected combination in {:?}",
            m.meta.pass,
            names(m)
        );
        assert_eq!(dataset(m, "active_tags"), &active_tags);
        assert_eq!(dataset(m, "orders_tags"), &orders_tags);
        assert_eq!(dataset(m, "active_line_items"), &active_line_items);
        for name in [
            "active_tags",
            "orders_tags",
            "active_line_items",
            "orders_line_items",
        ] {
            let join = m
                .relationships
                .iter()
                .find(|r| r.from == name && r.to == "orders")
                .unwrap_or_else(|| {
                    panic!(
                        "{:?}: no join from {name} to orders in {:?}",
                        m.meta.pass, m.relationships
                    )
                });
            assert_eq!(join.meta.verified, m.meta.pass.unwrap());
            assert!(
                join.meta.warning.is_none(),
                "{:?} {}: {:?}",
                m.meta.pass,
                join.name,
                join.meta.warning
            );
        }
    }
}

#[test]
fn the_full_pass_verifies_an_unpicked_proposal() {
    let dir = tempfile::tempdir().unwrap();
    let db = nested_orders_db(dir.path());
    let (sample, _) = run(&request(&db, Verified::Sample));
    let proposal = save(dir.path(), "sample.ossie.yaml", &sample);
    let (full, warnings) = run(&ModelRequest {
        verify: Some(proposal),
        ..request(&db, Verified::Full)
    });
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(names(&full), names(&sample));
    for (s, f) in sample.datasets.iter().zip(&full.datasets) {
        assert_eq!(
            (&s.source, &s.fields, &s.primary_key),
            (&f.source, &f.fields, &f.primary_key),
            "{}",
            s.name
        );
        assert_eq!(s.meta.extracted_from, f.meta.extracted_from);
        assert_eq!(s.meta.kept_nested, f.meta.kept_nested);
        assert_eq!(s.meta.simplified_columns, f.meta.simplified_columns);
        assert!(
            f.meta.warnings.is_empty(),
            "{}: {:?}",
            f.name,
            f.meta.warnings
        );
    }
    assert_eq!(full.relationships.len(), sample.relationships.len());
    for r in &full.relationships {
        assert_eq!(r.meta.verified, Verified::Full, "{}", r.name);
        assert_eq!(
            r.meta.grade,
            Grade::Likely,
            "{}: {:?}",
            r.name,
            r.meta.warning
        );
    }
    let unpicked: Vec<&str> = full
        .relationships
        .iter()
        .filter(|r| r.meta.evidence.unpicked.is_some())
        .map(|r| r.name.as_str())
        .collect();
    assert_eq!(unpicked.len(), 4, "{unpicked:?}");
}

/// The people table: `n` people, each with a list of contacts holding one
/// contact, but two for each person `ids` names.
fn people_sql(n: i64, ids: &[i64]) -> String {
    let doubled = if ids.is_empty() {
        "FALSE".to_string()
    } else {
        format!(
            "i IN ({})",
            ids.iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    format!(
        "CREATE OR REPLACE TABLE people AS SELECT CAST(i AS BIGINT) AS person_id,
             'Person ' || i AS name,
             CAST(CASE WHEN {doubled}
                  THEN [{{'name': 'A' || i, 'email': 'a' || i || '@example.com'}},
                        {{'name': 'B' || i, 'email': 'b' || i || '@example.com'}}]
                  ELSE [{{'name': 'A' || i, 'email': 'a' || i || '@example.com'}}] END
                  AS STRUCT(name VARCHAR, email VARCHAR)[]) AS contacts
         FROM range({n}) r(i) ORDER BY i;"
    )
}

#[test]
fn the_full_pass_warns_when_a_singleton_list_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("people.duckdb");
    let n = 60_000;
    let conn = duckdb::Connection::open(&db).unwrap();
    conn.execute_batch(&people_sql(n, &[])).unwrap();
    // The rows the sample pass leaves out: the same reservoir at the same
    // seed on one thread, over a table of the same rows in the same order.
    conn.execute_batch("SET threads = 1").unwrap();
    let mut stmt = conn
        .prepare(&format!(
            "SELECT person_id FROM people EXCEPT
             SELECT person_id FROM (SELECT rowid, * FROM people
                 USING SAMPLE reservoir({} ROWS) REPEATABLE (42))
             ORDER BY person_id LIMIT 3",
            dovetail_core::evidence::SAMPLE_ROWS
        ))
        .unwrap();
    let left_out: Vec<i64> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(left_out.len(), 3);
    conn.execute_batch(&people_sql(n, &left_out)).unwrap();
    drop(stmt);
    drop(conn);

    let req = ModelRequest {
        name: "people".to_string(),
        ..request(&db, Verified::Sample)
    };
    let (sample, _) = run(&req);
    let people = dataset(&sample, "people");
    let contacts = people
        .meta
        .simplified_columns
        .iter()
        .find(|s| s.column == "contacts")
        .unwrap_or_else(|| panic!("contacts is not neatened: {:?}", people.meta));
    assert_eq!(contacts.action, "collapse_singleton");
    assert_eq!(contacts.warning, None);

    let proposal = save(dir.path(), "sample.ossie.yaml", &sample);
    let (full, warnings) = run(&ModelRequest {
        pass: Verified::Full,
        verify: Some(proposal),
        ..req.clone()
    });
    assert!(warnings.is_empty(), "{warnings:?}");
    let checked = dataset(&full, "people");
    let warned = &checked.meta.simplified_columns[0];
    assert_eq!(
        warned.warning.as_deref(),
        Some("3 rows hold more than one element on the full data")
    );
    // Nothing else of the neatening, or of the dataset's shape, moved.
    let mut unwarned = warned.clone();
    unwarned.warning = None;
    assert_eq!(&unwarned, contacts);
    assert_eq!(names(&full), names(&sample));
    assert_eq!(
        (&checked.source, &checked.fields, &checked.primary_key),
        (&people.source, &people.fields, &people.primary_key)
    );
    assert_eq!(full.relationships.len(), sample.relationships.len());
}

#[test]
fn the_full_pass_warns_on_new_repack_keys() {
    let dir = tempfile::tempdir().unwrap();
    let db = nested_orders_db(dir.path());
    let (sample, _) = run(&request(&db, Verified::Sample));
    let proposal = save(dir.path(), "sample.ossie.yaml", &sample);
    // After the sample: an order with a key no order had, and one whose
    // list names a key twice.
    duckdb::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "INSERT INTO orders BY NAME
             SELECT 201 AS order_id, 'C0001' AS customer_id, DATE '2024-06-01' AS placed_at,
                    [{'key': 'weight', 'value': 'v1'}, {'key': 'width', 'value': 'v2'}] AS attributes;
             INSERT INTO orders BY NAME
             SELECT 202 AS order_id, 'C0002' AS customer_id, DATE '2024-06-02' AS placed_at,
                    [{'key': 'colour', 'value': 'v1'}, {'key': 'colour', 'value': 'v2'}] AS attributes;",
        )
        .unwrap();
    let (full, warnings) = run(&ModelRequest {
        verify: Some(proposal),
        ..request(&db, Verified::Full)
    });
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(names(&full), names(&sample));
    let orders = dataset(&full, "orders");
    let attributes = orders
        .meta
        .simplified_columns
        .iter()
        .find(|s| s.column == "attributes")
        .unwrap();
    assert_eq!(
        attributes.warning.as_deref(),
        Some(
            "the full data holds 2 keys beyond the sampled set: weight, width; a MAP would hold \
             them; 1 row repeats a key within one list on the full data; the first value was kept"
        )
    );
    let others: Vec<&str> = orders
        .meta
        .simplified_columns
        .iter()
        .filter(|s| s.warning.is_some())
        .map(|s| s.column.as_str())
        .collect();
    assert_eq!(others, ["attributes"]);
}

/// A key-value list repacked into a map whose key repeats in a row only
/// after the sample is warned of on the full pass.
#[test]
fn the_full_pass_warns_on_a_key_repeated_in_a_repacked_map() {
    let dir = tempfile::tempdir().unwrap();
    let db = file_db(
        dir.path(),
        "settings.duckdb",
        "CREATE TABLE services AS SELECT CAST(i AS INTEGER) AS service_id,
             [{'key': 'a' || i, 'value': 'x'}, {'key': 'b' || i, 'value': 'y'}] AS settings
         FROM range(60) r(i);",
    );
    let req = ModelRequest {
        name: "services".to_string(),
        ..request(&db, Verified::Sample)
    };
    let (sample, _) = run(&req);
    let settings = dataset(&sample, "services")
        .meta
        .simplified_columns
        .iter()
        .find(|s| s.column == "settings")
        .unwrap_or_else(|| panic!("settings is not neatened: {sample:?}"));
    assert_eq!(settings.action, "repack_map");
    assert_eq!(settings.warning, None);
    let proposal = save(dir.path(), "sample.ossie.yaml", &sample);
    duckdb::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "INSERT INTO services SELECT 60,
                 [{'key': 'a60', 'value': 'x'}, {'key': 'a60', 'value': 'z'}];",
        )
        .unwrap();
    let (full, warnings) = run(&ModelRequest {
        pass: Verified::Full,
        verify: Some(proposal),
        ..req.clone()
    });
    assert!(warnings.is_empty(), "{warnings:?}");
    let checked = dataset(&full, "services")
        .meta
        .simplified_columns
        .iter()
        .find(|s| s.column == "settings")
        .unwrap();
    assert_eq!(
        checked.warning.as_deref(),
        Some("1 row repeats a key within one list on the full data; the first value was kept")
    );
}

/// A field beyond the key and the value, empty on the sample and filled on
/// the full data, is warned of: the repack dropped it.
#[test]
fn the_full_pass_warns_on_an_extra_field_a_repack_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let db = file_db(
        dir.path(),
        "settings.duckdb",
        "CREATE TABLE services AS SELECT CAST(i AS INTEGER) AS service_id,
             [{'key': 'a' || i, 'value': 'x', 'type': CAST(NULL AS VARCHAR)},
              {'key': 'b' || i, 'value': 'y', 'type': CAST(NULL AS VARCHAR)}] AS settings
         FROM range(60) r(i);",
    );
    let req = ModelRequest {
        name: "services".to_string(),
        ..request(&db, Verified::Sample)
    };
    let (sample, _) = run(&req);
    let settings = dataset(&sample, "services")
        .meta
        .simplified_columns
        .iter()
        .find(|s| s.column == "settings")
        .unwrap_or_else(|| panic!("settings is not neatened: {sample:?}"));
    assert_eq!(settings.action, "repack_map");
    assert_eq!(settings.warning, None);
    let proposal = save(dir.path(), "sample.ossie.yaml", &sample);
    duckdb::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "INSERT INTO services SELECT 60,
                 [{'key': 'a60', 'value': 'x', 'type': 'text'}];",
        )
        .unwrap();
    let (full, warnings) = run(&ModelRequest {
        pass: Verified::Full,
        verify: Some(proposal),
        ..req.clone()
    });
    assert!(warnings.is_empty(), "{warnings:?}");
    let checked = dataset(&full, "services")
        .meta
        .simplified_columns
        .iter()
        .find(|s| s.column == "settings")
        .unwrap();
    assert_eq!(
        checked.warning.as_deref(),
        Some(
            "on the full data, beyond the key and the value, type is filled on 1 row, \
             which the repack dropped"
        )
    );
}

/// A parent whose key repeats on the full data no longer holds its children's
/// join by construction: the full pass grades it as any other join.
#[test]
fn the_full_pass_grades_a_parent_pointer_whose_key_repeats() {
    let dir = tempfile::tempdir().unwrap();
    let db = nested_orders_db(dir.path());
    let (sample, _) = run(&request(&db, Verified::Sample));
    let join = |m: &Model| {
        m.relationships
            .iter()
            .find(|r| r.from == "orders_line_items" && r.to == "orders")
            .cloned()
            .unwrap_or_else(|| panic!("no join to orders: {:?}", m.relationships))
    };
    assert_eq!(join(&sample).meta.grade, Grade::Likely);
    let proposal = save(dir.path(), "sample.ossie.yaml", &sample);
    // After the sample: a second order numbered as the first.
    duckdb::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "INSERT INTO orders BY NAME
             SELECT order_id, customer_id, placed_at FROM orders ORDER BY order_id LIMIT 1;",
        )
        .unwrap();
    let (full, _) = run(&ModelRequest {
        verify: Some(proposal),
        ..request(&db, Verified::Full)
    });
    let checked = join(&full);
    assert_eq!(checked.meta.grade, Grade::Possible, "{:?}", checked.meta);
    assert_eq!(checked.meta.evidence.unpicked.as_deref(), Some("parent"));
    assert!(
        checked.meta.warning.is_some(),
        "the fall in grade is not said: {:?}",
        checked.meta
    );
}

#[test]
fn a_proposal_with_stale_rejections_is_discovered_afresh() {
    let dir = tempfile::tempdir().unwrap();
    let db = nested_orders_db(dir.path());
    let (sample, _) = run(&request(&db, Verified::Sample));
    let proposal = save(dir.path(), "sample.ossie.yaml", &sample);
    let base = base_with(vec![rejection("orders", "line_items")], Vec::new());
    let base_path = save(dir.path(), "base.ossie.yaml", &base);
    let (full, warnings) = run(&ModelRequest {
        verify: Some(proposal),
        base: Some(base_path),
        ..request(&db, Verified::Full)
    });
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with("discovering afresh on the full data: ")
            && warnings[0].contains("rejected extractions"),
        "{warnings:?}"
    );
    assert!(!names(&full).contains(&"orders_line_items"));
    assert_eq!(
        full.meta.rejected_extractions,
        base.meta.rejected_extractions
    );
}

#[test]
fn no_unpick_models_the_tables_as_they_are() {
    let dir = tempfile::tempdir().unwrap();
    let db = nested_orders_db(dir.path());
    let (m, warnings) = run(&ModelRequest {
        unpick: false,
        ..request(&db, Verified::Sample)
    });
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(names(&m), ["customers", "orders", "products"]);
    let orders = dataset(&m, "orders");
    assert_eq!(orders.source, "orders");
    for nested in ["line_items", "tags", "attributes", "related_skus"] {
        let f = orders.fields.iter().find(|f| f.name == nested).unwrap();
        assert_eq!(f.datatype, None, "{nested}");
    }
    let yaml = write(&m);
    for key in [
        "extracted_from",
        "kept_nested",
        "simplified_columns",
        "nested_types",
        "unpicked",
        "warnings",
        "Opaque",
    ] {
        assert!(!yaml.contains(key), "{key} in {yaml}");
    }
}

/// The `n` first rows by `key` of `table` that the sample pass leaves out: the same
/// reservoir at the same seed on one thread, over a table of the same rows in the
/// same order.
fn left_out(db: &Path, table: &str, key: &str, n: usize) -> Vec<i64> {
    let conn = duckdb::Connection::open(db).unwrap();
    conn.execute_batch("SET threads = 1").unwrap();
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {key} FROM {table} EXCEPT
             SELECT {key} FROM (SELECT rowid, * FROM {table}
                 USING SAMPLE reservoir({} ROWS) REPEATABLE (42))
             ORDER BY {key} LIMIT {n}",
            dovetail_core::evidence::SAMPLE_ROWS
        ))
        .unwrap();
    let ids: Vec<i64> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(ids.len(), n);
    ids
}

/// An explorer's dataset as [`orders_tags`], reading `source`.
fn orders_tags_from(source: &str) -> Dataset {
    Dataset {
        source: source.to_string(),
        ..orders_tags()
    }
}

/// A source that closes the wrapper dovetail puts round it and adds a statement
/// writing `target`.
fn copy_to(target: &Path) -> String {
    format!(
        "SELECT order_id, unnest(tags) AS tag FROM orders) AS x; \
         COPY (SELECT 1 AS one) TO '{}'; SELECT * FROM (SELECT 1",
        target.display()
    )
}

/// The full pass says, in the dataset `name`, that its source was refused.
fn assert_refused(m: &Model, name: &str) {
    let d = dataset(m, name);
    assert!(
        d.meta.role_evidence.iter().any(|e| e
            .starts_with("not checked on the full data: its source does not run as one query: ")
            && e.contains("Expected a single SELECT statement")),
        "{name}: {:?}",
        d.meta.role_evidence
    );
}

#[test]
fn a_source_holding_a_second_statement_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db = nested_orders_db(dir.path());
    let target = dir.path().join("written.csv");
    let base = base_with(Vec::new(), vec![orders_tags_from(&copy_to(&target))]);
    let base_path = save(dir.path(), "base.ossie.yaml", &base);
    for pass in [Verified::Sample, Verified::Full] {
        let (m, warnings) = run(&ModelRequest {
            base: Some(base_path.clone()),
            ..request(&db, pass)
        });
        assert!(
            warnings.iter().any(|w| w
                .starts_with("the explorer's dataset orders_tags is not measured: ")
                && w.contains("Expected a single SELECT statement")),
            "{pass:?}: {warnings:?}"
        );
        assert!(!target.exists(), "{pass:?}: the source wrote a file");
        // The explorer's dataset is still carried, as written.
        assert_eq!(dataset(&m, "orders_tags").source, copy_to(&target));
    }

    // In a proposal the full pass verifies: a dataset unpicking made.
    let (mut sample, _) = run(&request(&db, Verified::Sample));
    let items = sample
        .datasets
        .iter_mut()
        .find(|d| d.name == "orders_line_items")
        .unwrap();
    items.source = format!(
        "{}) AS x; COPY (SELECT 1 AS one) TO '{}'; SELECT * FROM (SELECT 1",
        items.source,
        target.display()
    );
    let proposal = save(dir.path(), "sample.ossie.yaml", &sample);
    let (full, _) = run(&ModelRequest {
        verify: Some(proposal),
        ..request(&db, Verified::Full)
    });
    assert_refused(&full, "orders_line_items");
    assert!(!target.exists(), "the proposal's source wrote a file");
}

#[test]
fn a_combinations_source_holding_a_second_statement_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db = build_raw_retail_db(dir.path());
    let target = dir.path().join("written.csv");
    let mut req = request(&db, Verified::Sample);
    req.name = "retail".to_string();
    let (mut sample, _) = run(&req);
    let combined = sample
        .datasets
        .iter_mut()
        .find(|d| d.meta.combination.is_some())
        .expect("retail combines a table");
    let name = combined.name.clone();
    combined.source = format!(
        "{}; COPY (SELECT 1 AS one) TO '{}'",
        combined.source,
        target.display()
    );
    let proposal = save(dir.path(), "sample.ossie.yaml", &sample);
    let (full, _) = run(&ModelRequest {
        verify: Some(proposal),
        ..request(&db, Verified::Full)
    });
    assert_refused(&full, &name);
    assert!(!target.exists(), "the combination's source wrote a file");
}

#[test]
fn a_model_cannot_read_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let db = nested_orders_db(dir.path());
    let secret = dir.path().join("secret.csv");
    std::fs::write(&secret, "order_id,tag\n1,x\n").unwrap();
    let source = format!("SELECT * FROM read_csv('{}')", secret.display());
    let base = base_with(Vec::new(), vec![orders_tags_from(&source)]);
    let base_path = save(dir.path(), "base.ossie.yaml", &base);
    for pass in [Verified::Sample, Verified::Full] {
        let (_, warnings) = run(&ModelRequest {
            base: Some(base_path.clone()),
            ..request(&db, pass)
        });
        assert!(
            warnings.iter().any(|w| w
                .starts_with("the explorer's dataset orders_tags is not measured: ")
                && w.contains("disabled by configuration")),
            "{pass:?}: {warnings:?}"
        );
    }
}

#[test]
fn a_source_ending_in_a_line_comment_runs() {
    let dir = tempfile::tempdir().unwrap();
    let db = nested_orders_db(dir.path());
    let source = "SELECT order_id, unnest(tags) AS tag FROM orders -- one row a tag";
    let base = base_with(Vec::new(), vec![orders_tags_from(source)]);
    let base_path = save(dir.path(), "base.ossie.yaml", &base);
    for pass in [Verified::Sample, Verified::Full] {
        let (m, warnings) = run(&ModelRequest {
            base: Some(base_path.clone()),
            ..request(&db, pass)
        });
        assert!(warnings.is_empty(), "{pass:?}: {warnings:?}");
        assert!(
            m.relationships
                .iter()
                .any(|r| r.from == "orders_tags" && r.to == "orders"),
            "{pass:?}: {:?}",
            m.relationships
        );
    }
}

/// Orders with a list of tags, `n` of them, so the sample is smaller than the table.
fn tagged_orders(dir: &Path, n: i64) -> PathBuf {
    file_db(
        dir,
        "tagged.duckdb",
        &format!(
            "CREATE TABLE orders AS SELECT CAST(i AS BIGINT) AS order_id,
                 'c' || (i % 50) AS customer,
                 list_transform(range(1 + i % 3), lambda j: 'tag' || ((i + j) % 9)) AS tags
             FROM range({n}) r(i) ORDER BY i;"
        ),
    )
}

#[test]
fn the_sample_pass_measures_an_explorers_dataset_on_the_sampled_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db = tagged_orders(dir.path(), 60_000);
    let base = base_with(Vec::new(), vec![orders_tags()]);
    let base_path = save(dir.path(), "base.ossie.yaml", &base);
    let (m, warnings) = run(&ModelRequest {
        base: Some(base_path.clone()),
        name: "tagged".to_string(),
        ..request(&db, Verified::Sample)
    });
    assert!(warnings.is_empty(), "{warnings:?}");
    let join = m
        .relationships
        .iter()
        .find(|r| r.from == "orders_tags" && r.to == "orders")
        .unwrap_or_else(|| panic!("no join from orders_tags: {:?}", m.relationships));
    assert_eq!(join.meta.evidence.orphans, 0, "{:?}", join.meta.evidence);
    // Exactly the tags of the sampled orders: every row's would be 120,000.
    let conn = duckdb::Connection::open(&db).unwrap();
    conn.execute_batch("SET threads = 1").unwrap();
    let sampled: i64 = conn
        .query_row(
            &format!(
                "SELECT sum(len(tags)) FROM (SELECT rowid, * FROM orders
                     USING SAMPLE reservoir({} ROWS) REPEATABLE (42))",
                dovetail_core::evidence::SAMPLE_ROWS
            ),
            [],
            |r| r.get(0),
        )
        .unwrap();
    drop(conn);
    assert!(sampled < 120_000, "{sampled}");
    assert_eq!(
        join.meta.evidence.child_rows, sampled as u64,
        "{:?}",
        join.meta
    );

    // A source reading rowid is read on every row, and the run says so.
    let by_row =
        orders_tags_from("SELECT rowid AS order_row, order_id, unnest(tags) AS tag FROM orders");
    let base_path = save(
        dir.path(),
        "rowid.ossie.yaml",
        &base_with(Vec::new(), vec![by_row]),
    );
    let (_, warnings) = run(&ModelRequest {
        base: Some(base_path),
        name: "tagged".to_string(),
        ..request(&db, Verified::Sample)
    });
    assert_eq!(
        warnings,
        vec![
            "the explorer's dataset orders_tags reads rowid, so the sample pass reads it on every row of the database"
                .to_string()
        ]
    );
}

#[test]
fn the_full_pass_drops_an_extracted_key_that_repeats() {
    let dir = tempfile::tempdir().unwrap();
    let build = |item_of: &str| {
        format!(
            "CREATE OR REPLACE TABLE orders AS SELECT CAST(i AS BIGINT) AS order_id,
                 'c' || (i % 50) AS customer,
                 CAST(list_transform(range(1 + i % 3),
                     lambda j: {{'item_id': {item_of} + j, 'sku': 's' || (j % 4), 'qty': 1 + j}})
                     AS STRUCT(item_id BIGINT, sku VARCHAR, qty BIGINT)[]) AS items
             FROM range(60000) r(i) ORDER BY i;"
        )
    };
    let db = file_db(dir.path(), "items.duckdb", &build("i * 10"));
    // Two orders the sample leaves out share an item id.
    let ids = left_out(&db, "orders", "order_id", 2);
    duckdb::Connection::open(&db)
        .unwrap()
        .execute_batch(&build(&format!(
            "CASE WHEN i = {} THEN {} ELSE i END * 10",
            ids[1], ids[0]
        )))
        .unwrap();

    let req = ModelRequest {
        name: "items".to_string(),
        ..request(&db, Verified::Sample)
    };
    let (sample, _) = run(&req);
    assert_eq!(
        dataset(&sample, "orders_items").primary_key,
        vec!["item_id"]
    );
    let proposal = save(dir.path(), "sample.ossie.yaml", &sample);
    let (full, _) = run(&ModelRequest {
        verify: Some(proposal),
        pass: Verified::Full,
        ..req
    });
    let items = dataset(&full, "orders_items");
    assert!(items.primary_key.is_empty(), "{:?}", items.primary_key);
    assert!(
        items
            .meta
            .warnings
            .iter()
            .any(|w| w
                .starts_with("its key (item_id) does not hold on the full data, so it has none: ")),
        "{:?}",
        items.meta.warnings
    );
}

/// A one-row table holding a list of records with no key, each holding a list of its
/// own: the second round unpicks a table that is no table of the file.
const KEYLESS_ENVELOPE: &str = "CREATE TABLE t AS SELECT
         CAST({'total': 60} AS STRUCT(total INTEGER)) AS meta,
         list_transform(range(60), lambda i: {'name': 'n' || (i % 7), 'size': i % 4,
             'parts': list_transform(range(1 + i % 3),
                 lambda j: {'label': 'p' || (j % 2), 'weight': j % 3, 'note': 'x' || (i % 5)})})
             AS results;";

#[test]
fn a_child_of_a_keyless_derived_table_is_numbered_afresh() {
    let dir = tempfile::tempdir().unwrap();
    let db = file_db(dir.path(), "envelope.duckdb", KEYLESS_ENVELOPE);
    let (m, warnings) = run(&request(&db, Verified::Sample));
    assert!(warnings.is_empty(), "{warnings:?}");
    let afresh = "parent_row is numbered afresh each time this source runs, so it matches \
                  the rows dovetail measured only while the rows it numbers keep their order";
    let parts = dataset(&m, "t_parts");
    assert_eq!(
        parts
            .meta
            .extracted_from
            .as_ref()
            .map(|x| x.dataset.as_str()),
        Some("t")
    );
    assert!(parts.primary_key.contains(&"parent_row".to_string()));
    assert_eq!(parts.meta.warnings, vec![afresh.to_string()]);
}

#[test]
fn a_failed_unpicking_models_the_tables_as_they_landed() {
    use dovetail_core::ossie::run_model_with;
    use dovetail_core::unpick_run::{Fault, UnpickOptions};
    let dir = tempfile::tempdir().unwrap();
    let db = nested_orders_db(dir.path());
    let base = base_with(vec![rejection("orders", "line_items")], vec![orders_tags()]);
    let base_path = save(dir.path(), "base.ossie.yaml", &base);
    let req = ModelRequest {
        base: Some(base_path),
        ..request(&db, Verified::Sample)
    };
    let fail = UnpickOptions {
        fault: Some(Fault::Fail),
        ..UnpickOptions::default()
    };
    let (m, warnings) = run_model_with(&req, &fail).unwrap_or_else(|e| panic!("{e}"));
    let failed: Vec<&String> = warnings
        .iter()
        .filter(|w| w.starts_with("unpicking failed, so the tables are modelled as they landed: "))
        .collect();
    assert_eq!(failed.len(), 1, "{warnings:?}");
    // The tables as they landed, and the explorer's decisions carried untouched.
    let (flat, _) = run(&ModelRequest {
        unpick: false,
        ..req.clone()
    });
    assert_eq!(names(&m), names(&flat));
    assert_eq!(dataset(&m, "orders_tags"), &orders_tags());
    assert_eq!(
        m.meta.rejected_extractions,
        vec![rejection("orders", "line_items")]
    );
}

/// An explorer's dataset named `name`, extracted from `from`, reading `source`.
fn explorer(name: &str, from: &str, source: &str) -> Dataset {
    let mut d = orders_tags_from(source);
    d.name = name.to_string();
    d.meta.extracted_from.as_mut().unwrap().dataset = from.to_string();
    d
}

/// An explorer's dataset standing where unpicking proposed a table of the same
/// name is measured as the explorer wrote it: dovetail's key and pointers for
/// its own table are not applied to it.
#[test]
fn an_explorers_dataset_named_as_a_proposed_table_is_measured_afresh() {
    let dir = tempfile::tempdir().unwrap();
    let db = nested_orders_db(dir.path());
    let mine = explorer(
        "orders_line_items",
        "orders",
        "SELECT order_id, x.sku AS sku FROM (SELECT order_id, unnest(line_items) AS x FROM orders)",
    );
    let base = base_with(Vec::new(), vec![mine]);
    let base_path = save(dir.path(), "base.ossie.yaml", &base);
    let (m, _) = run(&ModelRequest {
        base: Some(base_path),
        ..request(&db, Verified::Sample)
    });
    let joins: Vec<_> = m
        .relationships
        .iter()
        .filter(|r| r.from == "orders_line_items")
        .collect();
    assert!(!joins.is_empty(), "{:?}", m.relationships);
    assert!(
        joins.iter().all(|r| r.meta.evidence.unpicked.is_none()),
        "{joins:?}"
    );
}

#[test]
fn an_explorers_dataset_can_read_what_unpicking_made_and_another_explorers() {
    let dir = tempfile::tempdir().unwrap();
    let db = nested_orders_db(dir.path());
    let skus = explorer(
        "orders_skus",
        "orders_line_items",
        "SELECT order_id, sku FROM orders_line_items",
    );
    let kept = explorer(
        "orders_tags_kept",
        "orders_tags",
        "SELECT order_id, tag FROM orders_tags WHERE tag IS NOT NULL",
    );
    let base = base_with(Vec::new(), vec![orders_tags(), skus, kept]);
    let base_path = save(dir.path(), "base.ossie.yaml", &base);
    let sample_req = ModelRequest {
        base: Some(base_path.clone()),
        ..request(&db, Verified::Sample)
    };
    let (sample, warnings) = run(&sample_req);
    assert!(warnings.is_empty(), "{warnings:?}");
    for name in ["orders_skus", "orders_tags_kept"] {
        assert!(
            sample.relationships.iter().any(|r| r.from == name),
            "{name}: {:?}",
            sample.relationships
        );
    }

    // Both full passes: discovering afresh, and verifying the sample proposal.
    let proposal = save(dir.path(), "sample.ossie.yaml", &sample);
    for verify in [None, Some(proposal)] {
        let (full, warnings) = run(&ModelRequest {
            verify: verify.clone(),
            pass: Verified::Full,
            ..sample_req.clone()
        });
        assert!(warnings.is_empty(), "{verify:?}: {warnings:?}");
        for name in ["orders_skus", "orders_tags_kept"] {
            let joins: Vec<_> = full
                .relationships
                .iter()
                .filter(|r| r.from == name)
                .collect();
            assert!(
                !joins.is_empty(),
                "{verify:?} {name}: {:?}",
                full.relationships
            );
            assert!(
                joins.iter().all(|r| r.meta.warning.is_none()),
                "{verify:?} {name}: {joins:?}"
            );
        }
    }
}
