//! Stage 1 landing: survey lands a wrapped or nested file as rows through a
//! bounded DuckDB probe and emits the load as a standalone `.sql`.
//!
//! Each test runs the landing's SQL in a fresh in-memory DuckDB that may not
//! install or autoload an extension, and asserts on the table it creates. The
//! inputs are the small hand-made files under `tests/fixtures/nested`.

use std::path::{Path, PathBuf};

use dovetail_core::emit::{emit_sql, DuplicatePolicy};
use dovetail_core::eval::load_corpus;
use dovetail_core::landing::{land, Landing, LandingError, LandingStep};
use dovetail_core::survey::{survey_file, Outcome};
use dovetail_core::{Detector, SampledInput, ShapeHeuristicDetector};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn nested(name: &str) -> PathBuf {
    repo_root().join("tests/fixtures/nested").join(name)
}

/// A fresh DuckDB that can neither install nor autoload an extension.
fn fresh() -> duckdb::Connection {
    let conn = duckdb::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "SET autoinstall_known_extensions = false; SET autoload_known_extensions = false;",
    )
    .unwrap();
    conn
}

fn landed(path: &Path, table: &str) -> Landing {
    land(path, table)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .unwrap_or_else(|| panic!("{} was left to the detector", path.display()))
}

/// Run a landing's SQL alone in a fresh DuckDB.
fn run(landing: &Landing) -> duckdb::Connection {
    let conn = fresh();
    conn.execute_batch(&landing.sql)
        .unwrap_or_else(|e| panic!("the landing SQL failed: {e}\n{}", landing.sql));
    conn
}

fn count(conn: &duckdb::Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0))
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
}

/// The (name, type) of each column of a table, in order.
fn columns(conn: &duckdb::Connection, table: &str) -> Vec<(String, String)> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT column_name, data_type FROM information_schema.columns \
             WHERE table_name = '{}' ORDER BY ordinal_position",
            table.replace('\'', "''")
        ))
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn names(cols: &[(String, String)]) -> Vec<&str> {
    cols.iter().map(|(n, _)| n.as_str()).collect()
}

fn type_of<'a>(cols: &'a [(String, String)], name: &str) -> &'a str {
    &cols
        .iter()
        .find(|(n, _)| n == name)
        .unwrap_or_else(|| panic!("no column {name} in {cols:?}"))
        .1
}

#[test]
fn an_api_envelope_lands_as_its_results() {
    let landing = landed(&nested("envelope.json"), "envelope");
    let conn = run(&landing);

    assert_eq!(count(&conn, "SELECT count(*) FROM envelope"), 40);
    let cols = columns(&conn, "envelope");
    assert_eq!(
        names(&cols),
        ["id", "name", "price", "in_stock", "header"],
        "{}",
        landing.sql
    );
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM envelope WHERE header.meta.total = 40"
        ),
        40
    );
    assert!(
        landing.steps.iter().any(|s| matches!(
            s,
            LandingStep::Unwrapped { path, header } if path == "results" && header == &["meta"]
        )),
        "{:?}",
        landing.steps
    );
    assert_eq!(
        landing.columns, cols,
        "the reported columns are the landed ones"
    );
}

#[test]
fn a_map_of_maps_collapses_to_a_map() {
    let landing = landed(&nested("map-of-maps.json"), "facts");
    let conn = run(&landing);

    let cols = columns(&conn, "facts");
    let facts = type_of(&cols, "facts");
    assert!(facts.starts_with("MAP("), "{facts}");
    assert!(facts.len() < 400, "{} characters: {facts}", facts.len());
    assert!(
        landing
            .steps
            .iter()
            .any(|s| matches!(s, LandingStep::MapInference { columns } if columns.contains(&"facts".to_string()))),
        "{:?}",
        landing.steps
    );
    assert!(
        landing.sql.contains("map_inference_threshold = 1"),
        "{}",
        landing.sql
    );
}

#[test]
fn a_discriminated_payload_lands_as_variant() {
    let landing = landed(&nested("events.ndjson"), "events");
    let conn = run(&landing);

    assert_eq!(count(&conn, "SELECT count(*) FROM events"), 300);
    let cols = columns(&conn, "events");
    assert_eq!(type_of(&cols, "payload"), "VARIANT");
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM events WHERE type = 'push' AND payload.commits IS NOT NULL"
        ),
        50
    );
    let first: String = conn
        .query_row(
            "SELECT payload.commits[1].sha::VARCHAR FROM events WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(first, "00000");
    assert!(
        landing.steps.contains(&LandingStep::Variant {
            column: "payload".into(),
            discriminator: "type".into(),
        }),
        "{:?}",
        landing.steps
    );
}

#[test]
fn a_geojson_feature_collection_lands_the_same_under_either_name() {
    let as_json = landed(&nested("places.json"), "places");
    let as_geojson = landed(&nested("places.geojson"), "places");
    let (a, b) = (run(&as_json), run(&as_geojson));

    assert_eq!(count(&a, "SELECT count(*) FROM places"), 5);
    assert_eq!(count(&b, "SELECT count(*) FROM places"), 5);
    let (ca, cb) = (columns(&a, "places"), columns(&b, "places"));
    assert_eq!(names(&ca), names(&cb));
    for cols in [&ca, &cb] {
        let geometry = type_of(cols, "geometry");
        assert!(geometry.starts_with("GEOMETRY"), "{geometry}");
    }
    for landing in [&as_json, &as_geojson] {
        assert!(landing.steps.contains(&LandingStep::GeoJsonFeatures));
    }
}

#[test]
fn nested_parquet_keeps_its_types() {
    let landing = landed(&nested("nested.parquet"), "nested");
    let conn = run(&landing);

    let cols = columns(&conn, "nested");
    assert_eq!(type_of(&cols, "attributes"), "MAP(VARCHAR, VARCHAR)");
    assert_eq!(type_of(&cols, "tags"), "VARCHAR[]");
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM nested WHERE attributes IS NULL AND tags IS NULL"
        ),
        5
    );
}

/// The design rests on three things DuckDB 2.0.1 does. A DuckDB bump that
/// changes one fails here first.
#[test]
fn the_three_engine_constraints_hold() {
    let conn = fresh();
    let quoted = |name: &str| nested(name).to_string_lossy().replace('\'', "''");

    // 1. VARIANT cannot be read from read_json: binding passes, reading fails.
    let events = quoted("events.ndjson");
    let variant = format!(
        "SELECT payload FROM read_json('{events}', format = 'newline_delimited', \
         columns = {{id: 'BIGINT', type: 'VARCHAR', payload: 'VARIANT'}})"
    );
    conn.prepare(&format!("DESCRIBE {variant}"))
        .expect("binding a VARIANT column passes");
    let read = conn
        .prepare(&variant)
        .and_then(|mut s| s.query_map([], |_| Ok(())).map(|rows| rows.count()));
    let err = read.expect_err("reading a VARIANT column from a json file fails");
    assert!(
        err.to_string()
            .contains("Cannot read a value of type VARIANT"),
        "{err}"
    );

    // 2. A map of maps whose inner structs differ stays a struct at threshold
    // 10 and collapses to a map at threshold 1.
    let facts = quoted("map-of-maps.json");
    let facts_type = |threshold: u32| -> String {
        conn.query_row(
            &format!(
                "SELECT column_type FROM (DESCRIBE SELECT * FROM read_json('{facts}', \
                 map_inference_threshold = {threshold})) WHERE column_name = 'facts'"
            ),
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert!(facts_type(10).starts_with("STRUCT("));
    assert!(facts_type(1).starts_with("MAP("));

    // 3. A .geojson file reads one row per feature, geometry as GEOMETRY,
    // without the spatial extension.
    let places = quoted("places.geojson");
    assert_eq!(
        count(
            &conn,
            &format!("SELECT count(*) FROM read_json('{places}')")
        ),
        5
    );
    let geometry: String = conn
        .query_row(
            &format!(
                "SELECT column_type FROM (DESCRIBE SELECT * FROM read_json('{places}')) \
                 WHERE column_name = 'geometry'"
            ),
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(geometry.starts_with("GEOMETRY"), "{geometry}");
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM duckdb_extensions() WHERE extension_name = 'spatial' AND loaded"
        ),
        0
    );
}

#[test]
fn xml_is_held_with_a_reason() {
    let path = nested("records.xml");
    match land(&path, "records") {
        Err(LandingError::Held(reason)) => assert!(reason.contains("webbed"), "{reason}"),
        other => panic!("expected the XML to be held, got {other:?}"),
    }
    let report = survey_file(
        &path,
        &ShapeHeuristicDetector::new(),
        DuplicatePolicy::default(),
        None,
        None,
    )
    .unwrap();
    match &report.outcome {
        Outcome::SuggestConfirm { reason } => assert!(reason.contains("webbed"), "{reason}"),
        Outcome::Emitted { sql, .. } => panic!("XML was emitted:\n{sql}"),
    }
    assert!(report.landing.is_none());
}

/// Every flat fixture in the survey corpus is left to the detector, and survey
/// emits exactly the SQL it emitted before landing existed.
#[test]
fn a_flat_json_array_is_left_to_the_detector() {
    let corpus = load_corpus(repo_root().join("tests/fixtures")).unwrap();
    assert!(corpus.iter().any(|f| f.manifest.name == "json-array"));
    let detector = ShapeHeuristicDetector::new();
    for fx in &corpus {
        let path = &fx.data_path;
        assert!(
            land(path, "t").unwrap().is_none(),
            "{} was landed",
            fx.manifest.name
        );
        let report = survey_file(path, &detector, DuplicatePolicy::default(), None, None).unwrap();
        assert!(report.landing.is_none());
        let Outcome::Emitted { sql, .. } = &report.outcome else {
            panic!("{} was not emitted", fx.manifest.name);
        };
        let detection = detector.detect(&SampledInput::from_path(path).unwrap());
        let stem = path.file_stem().unwrap().to_str().unwrap();
        let before = emit_sql(
            &detection,
            &path.to_string_lossy(),
            stem,
            DuplicatePolicy::default(),
        );
        assert_eq!(sql, &before, "{}", fx.manifest.name);
    }
}

#[test]
fn the_header_stamps_what_produced_it() {
    let landing = landed(&nested("envelope.json"), "envelope");
    let header: Vec<&str> = landing
        .sql
        .lines()
        .take_while(|l| l.starts_with("--"))
        .collect();
    let header = header.join("\n");
    assert!(
        header.contains(&format!("dovetail {}", env!("CARGO_PKG_VERSION"))),
        "{header}"
    );
    assert!(header.contains("duckdb v2.0.1"), "{header}");
    assert!(
        header.contains(&nested("envelope.json").to_string_lossy().to_string()),
        "{header}"
    );
    assert!(!landing.steps.is_empty());
    for step in &landing.steps {
        assert!(header.contains(&step.to_string()), "{step} in {header}");
    }
}

#[test]
fn a_path_with_a_quote_lands() {
    let dir = tempfile::tempdir().unwrap();
    let odd = dir.path().join("it's \"here\"");
    std::fs::create_dir_all(&odd).unwrap();
    let path = odd.join("envelope.json");
    std::fs::copy(nested("envelope.json"), &path).unwrap();

    let table = "o'dd \"table\"";
    let landing = landed(&path, table);
    let conn = run(&landing);
    assert_eq!(
        count(&conn, "SELECT count(*) FROM \"o'dd \"\"table\"\"\""),
        40
    );
}

#[test]
fn the_same_file_lands_the_same_sql() {
    for name in [
        "envelope.json",
        "map-of-maps.json",
        "events.ndjson",
        "places.geojson",
    ] {
        let a = landed(&nested(name), "t");
        let b = landed(&nested(name), "t");
        assert_eq!(a, b, "{name}");
    }
}

/// Several mutually exclusive structs beside a discriminator are tagged with it
/// and landed as they are.
#[test]
fn a_tagged_union_is_tagged_and_left_as_landed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plays.ndjson");
    let mut text = String::new();
    // Six kinds, each with its own struct, so each struct is NULL on five
    // rows in six.
    for i in 0..120 {
        let line = match i % 6 {
            0 => format!(r#"{{"id":{i},"kind":"pass","pass":{{"length":{i},"height":"low"}}}}"#),
            1 => format!(r#"{{"id":{i},"kind":"shot","shot":{{"xg":0.{i},"outcome":"saved"}}}}"#),
            2 => format!(r#"{{"id":{i},"kind":"carry","carry":{{"end":[1,{i}]}}}}"#),
            3 => format!(r#"{{"id":{i},"kind":"duel","duel":{{"won":true}}}}"#),
            4 => format!(r#"{{"id":{i},"kind":"press","press":{{"counter":true,"seconds":{i}}}}}"#),
            _ => format!(r#"{{"id":{i},"kind":"block","block":{{"deflection":false}}}}"#),
        };
        text.push_str(&line);
        text.push('\n');
    }
    std::fs::write(&path, text).unwrap();

    let landing = landed(&path, "plays");
    assert!(
        landing.steps.contains(&LandingStep::TaggedUnion {
            columns: ["pass", "shot", "carry", "duel", "press", "block"]
                .map(String::from)
                .to_vec(),
            discriminator: "kind".into(),
        }),
        "{:?}",
        landing.steps
    );
    let conn = run(&landing);
    assert_eq!(count(&conn, "SELECT count(*) FROM plays"), 120);
    assert!(type_of(&columns(&conn, "plays"), "pass").starts_with("STRUCT("));
}

/// The descriptor of every landed file conforms to the Frictionless profile,
/// with a nested column typed `object` or `array`.
#[test]
fn every_landed_descriptor_validates_against_the_frictionless_profile() {
    let profile: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(repo_root().join("vendor/frictionless/datapackage-profile.json"))
            .unwrap(),
    )
    .unwrap();
    let validator = jsonschema::validator_for(&profile).unwrap();
    for name in [
        "envelope.json",
        "map-of-maps.json",
        "events.ndjson",
        "places.json",
        "places.geojson",
        "nested.parquet",
    ] {
        let report = survey_file(
            &nested(name),
            &ShapeHeuristicDetector::new(),
            DuplicatePolicy::default(),
            None,
            None,
        )
        .unwrap();
        let Outcome::Emitted { descriptor, .. } = &report.outcome else {
            panic!("{name} was not emitted");
        };
        assert!(report.render().contains("step: reader: "), "{name}");
        let json = serde_json::to_value(descriptor).unwrap();
        let errors: Vec<String> = validator
            .iter_errors(&json)
            .map(|e| e.to_string())
            .collect();
        assert!(errors.is_empty(), "{name}: {errors:?}");
        let ty = |field: &str| {
            json["resources"][0]["schema"]["fields"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["name"] == field)
                .map(|f| f["type"].as_str().unwrap().to_string())
        };
        match name {
            "events.ndjson" => assert_eq!(ty("payload").as_deref(), Some("object")),
            "nested.parquet" => {
                assert_eq!(ty("attributes").as_deref(), Some("object"));
                assert_eq!(ty("tags").as_deref(), Some("array"));
            }
            _ => {}
        }
    }
}
