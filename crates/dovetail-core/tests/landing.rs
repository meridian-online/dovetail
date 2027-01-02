//! Stage 1 landing: survey lands a wrapped or nested file as rows through a
//! bounded DuckDB probe and emits the load as a standalone `.sql`.
//!
//! Each test runs the landing's SQL in a fresh in-memory DuckDB that may not
//! install or autoload an extension, and asserts on the table it creates. The
//! inputs are the small hand-made files under `tests/fixtures/nested`.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use dovetail_core::datapackage::assemble;
use dovetail_core::emit::{emit_sql, DuplicatePolicy};
use dovetail_core::eval::load_corpus;
use dovetail_core::landing::{
    land, Landing, LandingError, LandingStep, PROBE_ROWS, WEBBED_STATE_ENV,
};
use dovetail_core::survey::{survey_file, Outcome};
use dovetail_core::{Detector, SampledInput, ShapeHeuristicDetector};

/// Serialises XML tests that override [`WEBBED_STATE_ENV`] so tests never
/// write to the host user's real state file or race on environment variables.
static XML_ENV_LOCK: Mutex<()> = Mutex::new(());

struct RestoreEnv {
    saved: Option<std::ffi::OsString>,
}

impl Drop for RestoreEnv {
    fn drop(&mut self) {
        match &self.saved {
            Some(v) => std::env::set_var(WEBBED_STATE_ENV, v),
            None => std::env::remove_var(WEBBED_STATE_ENV),
        }
    }
}

fn with_isolated_webbed_state<T>(body: impl FnOnce() -> T) -> T {
    let _lock = XML_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let state_dir = tempfile::tempdir().unwrap();
    let state_path = state_dir.path().join("webbed.json");
    let _restore = RestoreEnv {
        saved: std::env::var_os(WEBBED_STATE_ENV),
    };
    std::env::set_var(WEBBED_STATE_ENV, &state_path);
    body()
}

/// Whether DuckDB already has `webbed` installed locally (checked without
/// touching the network).
fn webbed_installed_locally() -> bool {
    let Ok(conn) = duckdb::Connection::open_in_memory() else {
        return false;
    };
    let _ = conn.execute_batch(
        "SET autoinstall_known_extensions = false; SET autoload_known_extensions = false;",
    );
    conn.query_row(
        "SELECT installed FROM duckdb_extensions() WHERE extension_name = 'webbed'",
        [],
        |r| r.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

/// Land an XML file in tests without hitting the live unpinned community
/// repository during default hermetic `cargo test --workspace` runs. Runs
/// whenever `webbed` is already cached locally or when `DOVETAIL_LIVE_WEBBED`
/// is set; skips cleanly otherwise so merge gates do not depend on an
/// unpinned external extension CDN.
fn land_xml_or_skip(path: &Path, table: &str) -> Option<Landing> {
    let live = std::env::var_os("DOVETAIL_LIVE_WEBBED").is_some();
    if !live && !webbed_installed_locally() {
        eprintln!(
            "skipped: webbed is not installed locally (set DOVETAIL_LIVE_WEBBED=1 to download from community)"
        );
        return None;
    }
    match land(path, table) {
        Ok(Some(landing)) => Some(landing),
        Ok(None) => panic!("{} was left to the detector", path.display()),
        Err(LandingError::Held(reason)) => {
            if live {
                panic!("XML landing held under DOVETAIL_LIVE_WEBBED: {reason}");
            }
            eprintln!("skipped: {reason}");
            None
        }
        Err(e) => panic!("{}: {e}", path.display()),
    }
}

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

/// Records by platform whose types differ from one platform to the next are a
/// map no `map_inference_threshold` infers, beside a struct of attributes that
/// stays one. A platform first seen after the probed rows still lands.
#[test]
fn records_by_key_land_as_a_map() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("casks.json");
    let mut rows: Vec<String> = (0..PROBE_ROWS)
        .map(|i| {
            let variations = match i % 4 {
                0 => format!(r#"{{"tahoe": {{"url": "t{i}", "files": [{{"app": ["a"]}}]}}, "sonoma": {{"url": "s{i}", "files": "none"}}}}"#),
                1 => format!(r#"{{"linux": {{"url": "l{i}", "files": {{"n": {i}}}}}}}"#),
                _ => "{}".to_string(),
            };
            format!(r#"{{"id": {i}, "version": {{"major": 1, "label": "x"}}, "variations": {variations}}}"#)
        })
        .collect();
    rows.push(
        r#"{"id": -1, "version": {"major": 2, "label": "y"}, "variations": {"bsd": {"size": 7}}}"#
            .to_string(),
    );
    std::fs::write(&path, format!("[{}]", rows.join(",\n"))).unwrap();

    let landing = landed(&path, "casks");
    assert!(
        landing.steps.contains(&LandingStep::KeyedRecords {
            column: "variations".into(),
            keys: 3,
        }),
        "{:?}",
        landing.steps
    );
    let conn = run(&landing);
    let cols = columns(&conn, "casks");
    assert_eq!(names(&cols), ["id", "version", "variations"]);
    assert_eq!(type_of(&cols, "variations"), "MAP(VARCHAR, JSON)");
    assert!(type_of(&cols, "version").starts_with("STRUCT("));
    assert_eq!(count(&conn, "SELECT count(*) FROM casks"), 10_001);
    assert_eq!(
        count(
            &conn,
            "SELECT sum(cardinality(variations))::BIGINT FROM casks"
        ),
        7_501
    );
    // Each record is on its own row, and holds only its own keys.
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM casks WHERE variations['tahoe'] ->> 'url' = 't' || id"
        ),
        2_500
    );
    assert_eq!(
        count(
            &conn,
            "SELECT (variations['bsd'] ->> 'size')::BIGINT FROM casks WHERE id = -1"
        ),
        7
    );
}

/// A value after the probed rows that is no map leaves the column as inferred:
/// the load still runs and keeps every row.
#[test]
fn records_by_key_need_a_map_on_every_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("casks.json");
    for odd in ["[]", r#""none""#] {
        let mut rows = vec![
            r#"{"v": {"a": {"x": 1}, "b": {"x": "t"}, "c": {"x": [1]}}}"#
                .to_string();
            PROBE_ROWS as usize
        ];
        rows.push(format!(r#"{{"v": {odd}}}"#));
        std::fs::write(&path, format!("[{}]", rows.join(",\n"))).unwrap();
        let landing = landed(&path, "casks");
        assert!(
            !landing
                .steps
                .iter()
                .any(|s| matches!(s, LandingStep::KeyedRecords { .. })),
            "{odd}: {:?}",
            landing.steps
        );
        let conn = run(&landing);
        assert_eq!(
            count(&conn, "SELECT count(*) FROM casks WHERE v IS NOT NULL"),
            10_001,
            "{odd}"
        );
    }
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

/// survey types a feature collection's columns the same whatever the file is
/// named: the features, not the `.json` file's outer wrapper, give the
/// structure and the detector's sample.
#[test]
fn a_geojson_feature_collection_surveys_the_same_under_either_name() {
    let dir = tempfile::tempdir().unwrap();
    let as_json = dir.path().join("places.json");
    std::fs::copy(nested("places.geojson"), &as_json).unwrap();
    let fields = |path: &Path| {
        let report = survey_file(
            path,
            &ShapeHeuristicDetector::new(),
            DuplicatePolicy::default(),
            None,
            None,
        )
        .unwrap();
        let Outcome::Emitted { descriptor, .. } = &report.outcome else {
            panic!("{} was not emitted", path.display());
        };
        let json = serde_json::to_value(descriptor).unwrap();
        (
            json["resources"][0]["schema"]["fields"].clone(),
            report.detection.structure,
        )
    };
    let (json_fields, json_structure) = fields(&as_json);
    let (geo_fields, geo_structure) = fields(&nested("places.geojson"));
    assert_eq!(json_fields, geo_fields);
    assert_eq!(json_structure, geo_structure);

    // A wrapper key named as a feature column (`id`) does not lend the
    // column its type.
    let features: Vec<String> = (1..=5)
        .map(|i| {
            format!(
                r#"{{"type":"Feature","id":{i},"properties":{{"name":"p{i}"}},"geometry":{{"type":"Point","coordinates":[151.{i},-33.{i}]}}}}"#
            )
        })
        .collect();
    let text = format!(
        r#"{{"type":"FeatureCollection","id":"collection-2026-12","features":[{}]}}"#,
        features.join(",")
    );
    let (as_json, as_geojson) = (
        write(&dir, "ids.json", &text),
        write(&dir, "ids.geojson", &text),
    );
    assert_eq!(fields(&as_json), fields(&as_geojson));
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
    // The same bytes named .json read as one envelope row.
    let as_json = quoted("places.json");
    assert_eq!(
        count(
            &conn,
            &format!("SELECT count(*) FROM read_json('{as_json}')")
        ),
        1
    );
}

#[test]
fn xml_lands_with_webbed_and_chosen_record_element() {
    with_isolated_webbed_state(|| {
        let path = nested("records.xml");
        if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
            // DuckDB serves no webbed build for Intel Macs: XML stays unread.
            match land(&path, "records") {
                Err(LandingError::Held(reason)) => assert!(reason.contains("webbed"), "{reason}"),
                other => panic!("expected XML to stay unread on Intel Mac, got {other:?}"),
            }
            return;
        }

        let Some(landing) = land_xml_or_skip(&path, "records") else {
            return;
        };
        assert!(
            landing.steps.iter().any(|s| matches!(
                s,
                LandingStep::Extension { name, version, .. }
                    if name == "webbed" && !version.is_empty()
            )),
            "{:?}",
            landing.steps
        );
        assert!(
            landing.steps.contains(&LandingStep::RecordElement {
                path: "/records/record".into(),
                crowded: Vec::new(),
                omitted: Vec::new(),
                scan_truncated: false,
            }),
            "{:?}",
            landing.steps
        );
        assert!(
            landing.sql.contains("INSTALL webbed FROM community;"),
            "{}",
            landing.sql
        );
        assert!(landing.sql.contains("LOAD webbed;"), "{}", landing.sql);
        assert!(
            landing.sql.contains("record_element := '/records/record'"),
            "{}",
            landing.sql
        );
        assert!(
            landing.sql.contains("inference_mode := 'sax'"),
            "{}",
            landing.sql
        );
        assert!(
            landing.sql.contains("all_varchar := true"),
            "{}",
            landing.sql
        );

        // The emitted SQL runs standalone in a fresh DuckDB and reads every value as text.
        let conn = run(&landing);
        assert_eq!(count(&conn, "SELECT count(*) FROM records"), 2);
        let cols = columns(&conn, "records");
        assert_eq!(names(&cols), ["id", "name", "amount"], "{}", landing.sql);
        assert_eq!(type_of(&cols, "id"), "VARCHAR");
        assert_eq!(type_of(&cols, "name"), "VARCHAR");
        assert!(
            type_of(&cols, "amount").contains("\"#text\" VARCHAR"),
            "{}",
            type_of(&cols, "amount")
        );

        // survey emits SQL + descriptor for XML.
        let report = survey_file(
            &path,
            &ShapeHeuristicDetector::new(),
            DuplicatePolicy::default(),
            None,
            None,
        )
        .unwrap();
        match &report.outcome {
            Outcome::Emitted {
                sql, descriptor, ..
            } => {
                assert!(sql.contains("read_xml("), "{sql}");
                assert_eq!(descriptor.resources[0].format, "xml");
                assert_eq!(descriptor.resources[0].mediatype, "application/xml");
            }
            Outcome::SuggestConfirm { reason } => panic!("XML was not emitted: {reason}"),
        }
        assert!(report.landing.is_some());
    });
}

#[test]
fn xml_rss_config_flat_and_broken_shapes() {
    if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        return;
    }
    with_isolated_webbed_state(|| {
        let dir = tempfile::tempdir().unwrap();

        // RSS-style envelope: repeating /rss/channel/item becomes the rows.
        let rss = dir.path().join("feed.xml");
        std::fs::write(
            &rss,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel>
  <title>News</title>
  <language>en</language>
  <language>en-gb</language>
  <item><title>First</title><category domain="a">Science</category></item>
  <item><title>Second</title><category domain="b">Tech</category></item>
</channel></rss>"#,
        )
        .unwrap();
        let Some(landing) = land_xml_or_skip(&rss, "feed") else {
            return;
        };
        assert!(
            landing.steps.contains(&LandingStep::RecordElement {
                path: "/rss/channel/item".into(),
                crowded: Vec::new(),
                omitted: vec![
                    "/rss/@version".into(),
                    "/rss/channel/title".into(),
                    "/rss/channel/language".into(),
                ],
                scan_truncated: false,
            }),
            "{:?}",
            landing.steps
        );
        assert!(
            landing
                .sql
                .contains("leaves out: /rss/@version, /rss/channel/title, /rss/channel/language"),
            "{}",
            landing.sql
        );
        let conn = run(&landing);
        assert_eq!(count(&conn, "SELECT count(*) FROM feed"), 2);

        // Config-style file with two long lists: stays one row at /project.
        let pom = dir.path().join("pom.xml");
        let mut xml = String::from(
            r#"<?xml version="1.0"?><project xmlns="http://maven.apache.org/POM/4.0.0"><artifactId>demo</artifactId><dependencies>"#,
        );
        for i in 0..22 {
            xml.push_str(&format!("<dependency><id>d{i}</id></dependency>"));
        }
        xml.push_str("</dependencies><plugins>");
        for i in 0..21 {
            xml.push_str(&format!("<plugin><id>p{i}</id></plugin>"));
        }
        xml.push_str("</plugins></project>");
        std::fs::write(&pom, xml).unwrap();
        let landing = landed(&pom, "pom");
        assert!(
            landing.steps.iter().any(|s| matches!(
                s,
                LandingStep::RecordElement { path, crowded, .. }
                    if path == "/project" && crowded.len() == 2
            )),
            "{:?}",
            landing.steps
        );
        let conn = run(&landing);
        assert_eq!(count(&conn, "SELECT count(*) FROM pom"), 1);

        // Flat XML (sitemap-like, all scalar columns) still lands through webbed
        // rather than falling through to the non-XML detector.
        let sitemap = dir.path().join("sitemap.xml");
        std::fs::write(
            &sitemap,
            r#"<?xml version="1.0"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url><loc>https://example.com/a</loc><lastmod>2026-01-01</lastmod></url>
  <url><loc>https://example.com/b</loc><lastmod>2026-01-02</lastmod></url>
</urlset>"#,
        )
        .unwrap();
        let landing = landed(&sitemap, "sitemap");
        let conn = run(&landing);
        assert_eq!(count(&conn, "SELECT count(*) FROM sitemap"), 2);
        let cols = columns(&conn, "sitemap");
        assert_eq!(names(&cols), ["loc", "lastmod"]);
        assert_eq!(type_of(&cols, "loc"), "VARCHAR");
        assert_eq!(type_of(&cols, "lastmod"), "VARCHAR");

        // Malformed XML routes to suggest-and-confirm rather than panicking,
        // and still surfaces the webbed extension step and any version-change
        // warning so a broken read never swallows them.
        let state_path = std::env::var(WEBBED_STATE_ENV).unwrap();
        std::fs::write(
            &state_path,
            "{\"version\":\"v0.0.1\",\"sha256\":\"deadbeef0000\"}\n",
        )
        .unwrap();
        let broken = dir.path().join("broken.xml");
        std::fs::write(&broken, "<records><record><id>1</id>").unwrap();
        let report = survey_file(
            &broken,
            &ShapeHeuristicDetector::new(),
            DuplicatePolicy::default(),
            None,
            None,
        )
        .unwrap();
        match &report.outcome {
            Outcome::SuggestConfirm { reason } => {
                assert!(reason.contains("XML"), "{reason}");
            }
            Outcome::Emitted { sql, .. } => panic!("broken XML was emitted:\n{sql}"),
        }
        assert!(
            report
                .failed_landing_steps
                .iter()
                .any(|s| matches!(s, LandingStep::Extension { name, .. } if name == "webbed")),
            "{:?}",
            report.failed_landing_steps
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("webbed changed from v0.0.1")),
            "{:?}",
            report.warnings
        );
        let rendered = report.render();
        assert!(rendered.contains("  step: extension:"), "{rendered}");
        assert!(
            rendered.contains("  warning: webbed changed from v0.0.1"),
            "{rendered}"
        );
    });
}

/// Every flat fixture in the survey corpus is left to the detector, and the
/// `json-array` fixture emits exactly the SQL survey emitted before landing
/// existed, frozen here.
#[test]
fn a_flat_json_array_is_left_to_the_detector() {
    let corpus = load_corpus(repo_root().join("tests/fixtures")).unwrap();
    let detector = ShapeHeuristicDetector::new();
    for fx in &corpus {
        let path = &fx.data_path;
        assert!(
            land(path, "t").unwrap().is_none(),
            "{} was landed",
            fx.manifest.name
        );
        let report = survey_file(path, &detector, DuplicatePolicy::default(), None, None).unwrap();
        assert!(report.landing.is_none() && report.probe_error.is_none());
        assert!(
            matches!(report.outcome, Outcome::Emitted { .. }),
            "{} was not emitted",
            fx.manifest.name
        );
    }

    let path = repo_root().join("tests/fixtures/json-array/data.json");
    let report = survey_file(&path, &detector, DuplicatePolicy::default(), None, None).unwrap();
    let Outcome::Emitted { sql, .. } = &report.outcome else {
        panic!("json-array was not emitted");
    };
    let source = path.to_string_lossy();
    let frozen = format!(
        "-- Generated by dovetail survey\n\
         -- source: {source}\n\
         -- format: Json  structure: RecordsArray  rung: sql\n\
         \n\
         CREATE OR REPLACE TABLE \"data\" AS\n\
         SELECT * FROM read_json('{}', format = 'array');\n",
        source.replace('\'', "''")
    );
    assert_eq!(sql, &frozen);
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

fn write(dir: &tempfile::TempDir, name: &str, text: &str) -> PathBuf {
    let path = dir.path().join(name);
    std::fs::write(&path, text).unwrap();
    path
}

/// A struct of 20 or more fields that does not collapse leaves the union step
/// measuring the first read's rows, so the payload still lands as VARIANT.
#[test]
fn a_wide_struct_that_does_not_collapse_leaves_the_union_step_its_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut text = String::new();
    for line in std::fs::read_to_string(nested("events.ndjson"))
        .unwrap()
        .lines()
    {
        // 24 fields of mixed types, so threshold 1 cannot make it a map.
        let wide: Vec<String> = (0..24)
            .map(|k| {
                if k % 2 == 0 {
                    format!(r#""f{k:02}":{k}"#)
                } else {
                    format!(r#""f{k:02}":"v{k}""#)
                }
            })
            .collect();
        let line = line.strip_suffix('}').unwrap();
        // A small struct of like values, which threshold 1 makes a map: the
        // re-probe's rows differ from the first read's here.
        text.push_str(&format!(
            "{line},\"coords\":{{\"lat\":-33.8,\"lon\":151.2}},\"wide\":{{{}}}}}\n",
            wide.join(",")
        ));
    }
    let path = write(&dir, "wide.ndjson", &text);

    let landing = landed(&path, "wide");
    assert!(
        !landing
            .steps
            .iter()
            .any(|s| matches!(s, LandingStep::MapInference { .. })),
        "{:?}",
        landing.steps
    );
    assert!(
        landing.steps.contains(&LandingStep::Variant {
            column: "payload".into(),
            discriminator: "type".into(),
        }),
        "{:?}",
        landing.steps
    );
    let conn = run(&landing);
    let cols = columns(&conn, "wide");
    assert_eq!(type_of(&cols, "payload"), "VARIANT");
    assert!(type_of(&cols, "wide").starts_with("STRUCT("));
    assert!(type_of(&cols, "coords").starts_with("STRUCT("));
}

/// A landed file's scalar columns carry the semantic type and format the
/// detector gives them; its nested columns keep the engine's shape.
#[test]
fn a_landed_files_scalars_are_typed_as_the_detector_types_them() {
    #[cfg(feature = "finetype-guided")]
    let detector = dovetail_core::FinetypeGuidedDetector::from_env();
    #[cfg(not(feature = "finetype-guided"))]
    let detector = ShapeHeuristicDetector::new();

    let path = nested("events.ndjson");
    let report = survey_file(&path, &detector, DuplicatePolicy::default(), None, None).unwrap();
    assert!(report.landing.is_some());
    let Outcome::Emitted { descriptor, .. } = &report.outcome else {
        panic!("events was not emitted");
    };
    let landed = serde_json::to_value(descriptor).unwrap();
    let detected = assemble(
        &detector.detect(&SampledInput::from_path(&path).unwrap()),
        &path,
        "events",
        None,
        None,
        None,
    )
    .unwrap();
    let detected = serde_json::to_value(&detected).unwrap();
    let field = |json: &serde_json::Value, name: &str| {
        json["resources"][0]["schema"]["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == name)
            .cloned()
            .unwrap()
    };
    for name in ["id", "type", "actor", "created_at"] {
        let (l, d) = (field(&landed, name), field(&detected, name));
        assert_eq!(
            l["x-dovetailSemanticType"], d["x-dovetailSemanticType"],
            "{name}"
        );
        assert_eq!(l["format"], d["format"], "{name}");
        if !d["x-dovetailSemanticType"].is_null() {
            assert_eq!(l["type"], d["type"], "{name}");
        }
    }
    #[cfg(feature = "finetype-guided")]
    assert!(
        !field(&landed, "created_at")["x-dovetailSemanticType"].is_null(),
        "the detector types an ISO timestamp"
    );
    assert_eq!(field(&landed, "payload")["type"], "object");
}

/// The load infers over the whole file: a top-level key and a struct field
/// first seen after the probed rows both land.
#[test]
fn a_key_first_seen_after_the_probed_rows_lands() {
    let dir = tempfile::tempdir().unwrap();
    let mut text = String::new();
    for i in 0..10_000 {
        text.push_str(&format!("{{\"id\":{i},\"s\":{{\"a\":{i}}}}}\n"));
    }
    text.push_str("{\"id\":10000,\"s\":{\"a\":1,\"b\":\"late\"},\"late\":\"x\"}\n");
    let path = write(&dir, "late.ndjson", &text);

    let landing = landed(&path, "late");
    assert!(
        !landing.columns.iter().any(|(n, _)| n == "late"),
        "the probe reads only the first rows"
    );
    assert!(landing.sql.contains("sample_size = -1"), "{}", landing.sql);
    assert!(landing
        .sql
        .contains("may hold columns or fields the descriptor does not list"));
    let conn = run(&landing);
    assert_eq!(count(&conn, "SELECT count(*) FROM late"), 10_001);
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM late WHERE \"late\" = 'x' AND s.b = 'late'"
        ),
        1
    );
}

/// The VARIANT load pins nothing but the union column: a struct field first
/// seen after the probed rows, in a column beside the payload, still lands.
#[test]
fn a_late_struct_field_beside_a_variant_payload_is_loaded() {
    let dir = tempfile::tempdir().unwrap();
    let events: Vec<String> = std::fs::read_to_string(nested("events.ndjson"))
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    let mut text = String::new();
    for i in 0..10_000 {
        let line = events[i % events.len()].strip_suffix('}').unwrap();
        text.push_str(&format!("{line},\"meta\":{{\"a\":{i}}}}}\n"));
    }
    let line = events[0].strip_suffix('}').unwrap();
    text.push_str(&format!("{line},\"meta\":{{\"a\":1,\"b\":\"late\"}}}}\n"));
    let path = write(&dir, "late-events.ndjson", &text);

    let landing = landed(&path, "late_events");
    assert!(
        landing.steps.contains(&LandingStep::Variant {
            column: "payload".into(),
            discriminator: "type".into(),
        }),
        "{:?}",
        landing.steps
    );
    assert!(landing.sql.contains("POSITIONAL JOIN"), "{}", landing.sql);
    assert!(
        landing
            .sql
            .contains("\nSET preserve_insertion_order = true;\nCREATE OR REPLACE TABLE"),
        "{}",
        landing.sql
    );
    assert!(
        landing.sql.contains("joined to its row by position"),
        "{}",
        landing.sql
    );
    assert!(
        landing
            .sql
            .contains("a column's type may differ from the descriptor's"),
        "{}",
        landing.sql
    );
    let conn = run(&landing);
    assert_eq!(count(&conn, "SELECT count(*) FROM late_events"), 10_001);
    assert_eq!(
        type_of(&columns(&conn, "late_events"), "payload"),
        "VARIANT"
    );
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM late_events WHERE meta.b = 'late'"
        ),
        1
    );
    // The two reads line up: every push row's payload holds its commits.
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM late_events WHERE type = 'push' AND payload.commits IS NULL"
        ),
        0
    );
}

/// A row the strict probe cannot read makes it probe again skipping such
/// rows, and the header and the report say so.
#[test]
fn a_malformed_row_in_the_probed_sample_is_noted() {
    let dir = tempfile::tempdir().unwrap();
    let mut lines: Vec<String> = std::fs::read_to_string(nested("events.ndjson"))
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    lines.insert(3, "{\"id\": 0, \"type\": ".to_string());
    let path = write(&dir, "malformed.ndjson", &(lines.join("\n") + "\n"));

    let landing = landed(&path, "malformed");
    assert!(landing.probe_skipped_rows);
    assert!(
        landing
            .sql
            .contains("-- note: while probing, DuckDB met rows that did not fit"),
        "{}",
        landing.sql
    );
    assert!(!landing.sql.contains("ignore_errors"), "{}", landing.sql);
    let report = survey_file(
        &path,
        &ShapeHeuristicDetector::new(),
        DuplicatePolicy::default(),
        None,
        None,
    )
    .unwrap();
    assert!(report
        .render()
        .contains("  note: while probing, DuckDB met rows"));
}

/// Only a .json file that is one document opening with `{` is an envelope.
#[test]
fn a_one_row_read_that_is_not_one_document_is_not_unwrapped() {
    let dir = tempfile::tempdir().unwrap();
    let lines = r#"[{"sku":"a","qty":1},{"sku":"b","qty":2},{"sku":"c","qty":3}]"#;
    let shapes = [
        write(
            &dir,
            "one-order.json",
            &format!("[{{\"order\":1,\"lines\":{lines}}}]\n"),
        ),
        write(
            &dir,
            "one-order.ndjson",
            &format!("{{\"order\":1,\"lines\":{lines}}}\n"),
        ),
        write(
            &dir,
            "one-place.geojson",
            &format!(
                "{{\"type\":\"FeatureCollection\",\"features\":[{{\"type\":\"Feature\",\
                 \"properties\":{{\"name\":\"x\",\"lines\":{lines}}},\
                 \"geometry\":{{\"type\":\"Point\",\"coordinates\":[1,2]}}}}]}}\n"
            ),
        ),
    ];
    for path in &shapes {
        let landing = landed(path, "t");
        assert!(
            !landing
                .steps
                .iter()
                .any(|s| matches!(s, LandingStep::Unwrapped { .. })),
            "{}: {:?}",
            path.display(),
            landing.steps
        );
        let conn = run(&landing);
        assert_eq!(
            count(&conn, "SELECT count(*) FROM t"),
            1,
            "{}",
            path.display()
        );
    }
}

/// The map threshold applies to the whole file, so the step names a small
/// struct it turned into a map beside the exploded column.
#[test]
fn the_map_step_names_every_column_whose_shape_changed() {
    let dir = tempfile::tempdir().unwrap();
    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(nested("map-of-maps.json")).unwrap())
            .unwrap();
    let mut doc = doc.as_object().unwrap().clone();
    doc.insert(
        "coords".into(),
        serde_json::json!({"lat": -33.8, "lon": 151.2}),
    );
    let path = write(&dir, "facts.json", &serde_json::to_string(&doc).unwrap());

    let landing = landed(&path, "facts");
    let changed = landing
        .steps
        .iter()
        .find_map(|s| match s {
            LandingStep::MapInference { columns } => Some(columns.clone()),
            _ => None,
        })
        .expect("the re-probe wins");
    assert!(changed.contains(&"facts".to_string()), "{changed:?}");
    let conn = run(&landing);
    let coords = columns(&conn, "facts")
        .into_iter()
        .find(|(n, _)| n == "coords")
        .unwrap()
        .1;
    assert_eq!(
        changed.contains(&"coords".to_string()),
        coords.starts_with("MAP("),
        "{changed:?} {coords}"
    );
}

/// When the probe cannot read a file, survey says so in one line and the
/// detector surveys it as it always has.
#[test]
fn a_file_the_probe_cannot_read_is_left_to_the_detector_with_a_note() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(&dir, "broken.parquet", "not a parquet file\n");
    let detector = ShapeHeuristicDetector::new();
    let report = survey_file(&path, &detector, DuplicatePolicy::default(), None, None).unwrap();
    assert!(report.landing.is_none());
    assert!(report.probe_error.is_some());
    let rendered = report.render();
    let lines: Vec<&str> = rendered
        .lines()
        .filter(|l| l.contains("probe could not read it"))
        .collect();
    assert_eq!(lines.len(), 1, "{rendered}");
    assert!(
        lines[0].starts_with("  landing: DuckDB's probe could not read it (")
            && lines[0].ends_with("); surveyed by the detector alone"),
        "{rendered}"
    );
}

/// A JSON file both the strict and the lenient probe refuse: the strict
/// error stands, and survey says so in exactly one line.
#[test]
fn a_json_file_both_probes_refuse_keeps_the_strict_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(&dir, "prose.json", "not json at all\n");
    let Err(LandingError::Duckdb(e)) = land(&path, "t") else {
        panic!("the probe read prose");
    };
    let e = e.to_string();
    assert!(e.contains("Malformed JSON"), "{e}");
    assert!(
        !e.contains("cannot be ignored"),
        "the lenient probe's error replaced the strict one: {e}"
    );
    let report = survey_file(
        &path,
        &ShapeHeuristicDetector::new(),
        DuplicatePolicy::default(),
        None,
        None,
    )
    .unwrap();
    assert_eq!(report.probe_error.as_deref(), Some(e.as_str()));
    let rendered = report.render();
    assert_eq!(
        rendered
            .lines()
            .filter(|l| l.contains("probe could not read it"))
            .count(),
        1,
        "{rendered}"
    );
}

/// A document holding two lists of records is not unwrapped: one row per
/// element of the larger would copy the smaller onto every row.
#[test]
fn a_document_with_two_lists_of_records_lands_as_one_row() {
    let dir = tempfile::tempdir().unwrap();
    let users: Vec<String> = (0..1000)
        .map(|i| format!(r#"{{"user_id":{i},"name":"u{i}"}}"#))
        .collect();
    let orders: Vec<String> = (0..5000)
        .map(|i| format!(r#"{{"order_id":{i},"user_id":{}}}"#, i % 1000))
        .collect();
    let path = write(
        &dir,
        "two-lists.json",
        &format!(
            r#"{{"generated":"2026-12-01","users":[{}],"orders":[{}]}}"#,
            users.join(","),
            orders.join(",")
        ),
    );
    let landing = landed(&path, "t");
    assert!(
        !landing
            .steps
            .iter()
            .any(|s| matches!(s, LandingStep::Unwrapped { .. })),
        "{:?}",
        landing.steps
    );
    let why = "not unwrapped: orders, users each hold at least 20 records";
    assert!(
        landing.steps.iter().any(|s| s.to_string().starts_with(why)),
        "{:?}",
        landing.steps
    );
    assert!(
        landing.sql.contains(&format!("-- step: {why}")),
        "{}",
        landing.sql
    );
    let conn = run(&landing);
    assert_eq!(count(&conn, "SELECT count(*) FROM t"), 1);
    assert_eq!(count(&conn, "SELECT len(users) FROM t"), 1000);
    assert_eq!(count(&conn, "SELECT len(orders) FROM t"), 5000);
    let report = survey_file(
        &path,
        &ShapeHeuristicDetector::new(),
        DuplicatePolicy::default(),
        None,
        None,
    )
    .unwrap();
    assert!(report.render().contains(why), "{}", report.render());

    // One list of records beside a list of plain values and a one-record
    // list still unwraps, the others folded into the header.
    let path = write(
        &dir,
        "one-list.json",
        &format!(
            r#"{{"tags":["a","b","c"],"owner":[{{"user_id":1}}],"orders":[{}]}}"#,
            orders.join(",")
        ),
    );
    let landing = landed(&path, "t");
    assert!(
        landing.steps.iter().any(|s| matches!(
            s,
            LandingStep::Unwrapped { path, header } if path == "orders" && header == &["tags", "owner"]
        )),
        "{:?}",
        landing.steps
    );
    assert_eq!(count(&run(&landing), "SELECT count(*) FROM t"), 5000);

    // A page of records beside a few links, under the envelope bar, unwraps
    // as before: the links ride in the header.
    let links: Vec<String> = (0..5)
        .map(|i| format!(r#"{{"label":"p{i}","url":"/p/{i}"}}"#))
        .collect();
    let path = write(
        &dir,
        "page.json",
        &format!(
            r#"{{"current_page":1,"data":[{}],"links":[{}]}}"#,
            orders.join(","),
            links.join(",")
        ),
    );
    let landing = landed(&path, "t");
    assert!(
        landing.steps.iter().any(|s| matches!(
            s,
            LandingStep::Unwrapped { path, header } if path == "data" && header == &["current_page", "links"]
        )),
        "{:?}",
        landing.steps
    );
    let conn = run(&landing);
    assert_eq!(count(&conn, "SELECT count(*) FROM t"), 5000);
    assert_eq!(count(&conn, "SELECT max(len(header.links)) FROM t"), 5);
}

/// Landing and unpicking draw the envelope line in the same place: a
/// document landing leaves as one row for its two long lists is not
/// unwrapped by unpicking either, and each list is decided as a list.
#[test]
fn a_crowded_document_is_no_envelope_to_either_stage() {
    use dovetail_core::evidence::Session;
    use dovetail_core::finetype_ext::TypingRequest;
    use dovetail_core::unpick::{Action, ExtractKind};
    use dovetail_core::unpick_run::{apply, UnpickOptions};
    let dir = tempfile::tempdir().unwrap();
    let users: Vec<String> = (0..30)
        .map(|i| {
            format!(
                r#"{{"user_id":{i},"name":"u{i}","joined":"2026-0{}-01"}}"#,
                i % 9 + 1
            )
        })
        .collect();
    let orders: Vec<String> = (0..200)
        .map(|i| format!(r#"{{"order_id":{i},"user_id":{},"total":{i}.5}}"#, i % 30))
        .collect();
    let path = write(
        &dir,
        "crowded.json",
        &format!(
            r#"{{"generated":"2026-12-01","users":[{}],"orders":[{}]}}"#,
            users.join(","),
            orders.join(",")
        ),
    );
    let landing = landed(&path, "t");
    assert!(
        landing
            .steps
            .iter()
            .any(|s| matches!(s, LandingStep::NotUnwrapped { .. })),
        "{:?}",
        landing.steps
    );
    let mut s = Session::from_sql(&landing.sql, TypingRequest::Floor)
        .unwrap_or_else(|e| panic!("{e}\n{}", landing.sql));
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    assert!(
        run.decisions.iter().all(|d| d
            .extraction
            .as_ref()
            .is_none_or(|x| x.kind != ExtractKind::Envelope)),
        "{:?}",
        run.decisions
    );
    for list in ["users", "orders"] {
        let d = run
            .decisions
            .iter()
            .find(|d| d.table == "t" && d.column_path == list)
            .unwrap_or_else(|| panic!("no decision for {list}: {:?}", run.decisions));
        assert_eq!(d.action, Action::ExtractTable, "{list}: {:?}", d.evidence);
    }
}

/// A landed envelope whose elements have a field named as an outer column or
/// as the list itself relates with each path decided once: landing has put
/// the outer column under the header, so the two live apart.
#[test]
fn a_landed_envelope_whose_elements_reuse_an_outer_name_relates() {
    use dovetail_core::evidence::Session;
    use dovetail_core::finetype_ext::TypingRequest;
    use dovetail_core::unpick_run::{apply, UnpickOptions};
    use std::collections::BTreeSet;
    let dir = tempfile::tempdir().unwrap();
    let meta: Vec<String> = (0..60)
        .map(|i| format!(r#"{{"id":{i},"meta":{{"tag":"a{}","lang":"en"}}}}"#, i % 4))
        .collect();
    let items: Vec<String> = (0..40)
        .map(|i| {
            let inner: Vec<String> = (0..1 + i % 3)
                .map(|j| format!(r#"{{"sku":"s{j}","qty":{j},"note":"n{}"}}"#, i % 5))
                .collect();
            format!(r#"{{"id":{i},"items":[{}]}}"#, inner.join(","))
        })
        .collect();
    for (name, text, expected) in [
        (
            "meta.json",
            format!(
                r#"{{"meta":{{"total":60}},"results":[{}]}}"#,
                meta.join(",")
            ),
            vec!["id", "meta", "header"],
        ),
        (
            "items.json",
            format!(r#"{{"version":"v1","items":[{}]}}"#, items.join(",")),
            vec!["id", "items", "header"],
        ),
    ] {
        let path = write(&dir, name, &text);
        let landing = landed(&path, "t");
        let conn = run(&landing);
        assert_eq!(names(&columns(&conn, "t")), expected, "{}", landing.sql);
        let mut s = Session::from_sql(&landing.sql, TypingRequest::Floor)
            .unwrap_or_else(|e| panic!("{e}\n{}", landing.sql));
        let run = apply(&mut s, &UnpickOptions::default()).unwrap();
        let mut seen = BTreeSet::new();
        for d in &run.decisions {
            assert!(
                seen.insert((d.table.clone(), d.column_path.clone())),
                "{name}: {}.{} decided twice: {:#?}",
                d.table,
                d.column_path,
                run.decisions
            );
        }
        assert!(
            run.decisions
                .iter()
                .any(|d| d.table == "t" && d.column_path == expected[1]),
            "{name}: {:#?}",
            run.decisions
        );
    }
}

/// An element field named `Header` is the added `header` to DuckDB, whose
/// column names ignore case, so the header takes the next name.
#[test]
fn an_element_field_named_header_in_any_case_moves_the_header() {
    let dir = tempfile::tempdir().unwrap();
    let rows: Vec<String> = (0..40)
        .map(|i| format!(r#"{{"id":{i},"Header":"h{i}"}}"#))
        .collect();
    let path = write(
        &dir,
        "header.json",
        &format!(r#"{{"version":"v1","results":[{}]}}"#, rows.join(",")),
    );
    let landing = landed(&path, "t");
    let conn = run(&landing);
    assert_eq!(
        names(&columns(&conn, "t")),
        ["id", "Header", "header_2"],
        "{}",
        landing.sql
    );
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM t WHERE header_2.version = 'v1'"
        ),
        40
    );
}

/// A flat file the strict probe trips on, whose shape grows just past the
/// probed rows or which holds a malformed line, is still flat to the lenient
/// probe: survey reports it exactly as the detector does, with no landing line.
#[test]
fn a_flat_file_the_strict_probe_trips_on_is_the_detectors() {
    let dir = tempfile::tempdir().unwrap();
    let mut grows = String::new();
    for i in 0..10_000 {
        grows.push_str(&format!("{{\"id\":{i},\"name\":\"n{i}\"}}\n"));
    }
    grows.push_str("{\"id\":10000,\"name\":\"n\",\"late\":1}\n");
    let malformed = "{\"id\":1,\"name\":\"a\"}\n{\"id\": 2, \"name\":\n{\"id\":3,\"name\":\"c\"}\n";
    let detector = ShapeHeuristicDetector::new();
    for (name, text) in [
        ("grows.ndjson", grows.as_str()),
        ("malformed.ndjson", malformed),
    ] {
        let path = write(&dir, name, text);
        assert!(land(&path, "t").unwrap().is_none(), "{name}");
        let report = survey_file(&path, &detector, DuplicatePolicy::default(), None, None).unwrap();
        assert!(
            report.landing.is_none() && report.probe_error.is_none(),
            "{name}"
        );
        let rendered = report.render();
        assert!(!rendered.contains("landing:"), "{rendered}");
        let Outcome::Emitted {
            sql, descriptor, ..
        } = &report.outcome
        else {
            panic!("{name} was not emitted");
        };
        let detection = detector.detect(&SampledInput::from_path(&path).unwrap());
        let stem = path.file_stem().unwrap().to_str().unwrap();
        let source = path.to_string_lossy();
        assert_eq!(
            sql,
            &emit_sql(&detection, &source, stem, DuplicatePolicy::default()),
            "{name}"
        );
        let expected = assemble(
            &detection,
            &path,
            stem,
            Some(&format!("{stem}.sql")),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(descriptor).unwrap(),
            serde_json::to_value(&expected).unwrap(),
            "{name}"
        );
    }
}

/// A Parquet column the detector does not sample is typed from the probe's
/// values by the detector's own typing. Without the classifier feature the
/// shape detector types nothing, so the field carries no semantic type.
#[test]
fn a_parquet_scalar_the_detector_does_not_sample_is_typed_from_the_probe() {
    #[cfg(feature = "finetype-guided")]
    let detector = dovetail_core::FinetypeGuidedDetector::from_env();
    #[cfg(not(feature = "finetype-guided"))]
    let detector = ShapeHeuristicDetector::new();

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("contacts.parquet");
    fresh()
        .execute_batch(&format!(
            "COPY (SELECT 'person' || range || '@example.com' AS email, ['a', 'b'] AS tags \
             FROM range(20)) TO '{}' (FORMAT parquet);",
            path.to_string_lossy().replace('\'', "''")
        ))
        .unwrap();

    let report = survey_file(&path, &detector, DuplicatePolicy::default(), None, None).unwrap();
    assert!(report.landing.is_some());
    let Outcome::Emitted { descriptor, .. } = &report.outcome else {
        panic!("contacts was not emitted");
    };
    let json = serde_json::to_value(descriptor).unwrap();
    let email = json["resources"][0]["schema"]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "email")
        .cloned()
        .unwrap();
    #[cfg(feature = "finetype-guided")]
    assert!(email["x-dovetailSemanticType"].is_string(), "{email}");
    #[cfg(not(feature = "finetype-guided"))]
    assert!(email["x-dovetailSemanticType"].is_null(), "{email}");
}

/// Only the VARIANT load sets `preserve_insertion_order`.
#[test]
fn only_the_variant_load_sets_insertion_order() {
    for name in [
        "envelope.json",
        "map-of-maps.json",
        "places.json",
        "places.geojson",
        "nested.parquet",
    ] {
        let landing = landed(&nested(name), "t");
        assert!(
            !landing.sql.contains("preserve_insertion_order"),
            "{name}: {}",
            landing.sql
        );
    }
    let events = landed(&nested("events.ndjson"), "events");
    assert_eq!(
        events
            .sql
            .matches("SET preserve_insertion_order = true;")
            .count(),
        1
    );
}

/// A top-level column the detector's head sample leaves untyped (NULL in every
/// row it reads) is typed from the probe's values by the detector's own
/// typing. Without the classifier feature nothing is typed.
#[test]
fn a_column_the_detector_saw_but_could_not_type_is_typed_from_the_probe() {
    #[cfg(feature = "finetype-guided")]
    let detector = dovetail_core::FinetypeGuidedDetector::from_env();
    #[cfg(not(feature = "finetype-guided"))]
    let detector = ShapeHeuristicDetector::new();

    let dir = tempfile::tempdir().unwrap();
    let mut text = String::new();
    // Well past the detector's 64 KiB head before the first address.
    for i in 0..3_000 {
        text.push_str(&format!(
            "{{\"id\":{i},\"contact\":null,\"s\":{{\"a\":{i}}}}}\n"
        ));
    }
    for i in 3_000..3_100 {
        text.push_str(&format!(
            "{{\"id\":{i},\"contact\":\"person{i}@example.com\",\"s\":{{\"a\":{i}}}}}\n"
        ));
    }
    let path = write(&dir, "contacts.ndjson", &text);

    let seen = detector.detect(&SampledInput::from_path(&path).unwrap());
    let contact = seen.columns.iter().find(|c| c.name == "contact").unwrap();
    assert!(contact.semantic_type.is_none(), "the head holds no address");

    let report = survey_file(&path, &detector, DuplicatePolicy::default(), None, None).unwrap();
    assert!(report.landing.is_some());
    let Outcome::Emitted { descriptor, .. } = &report.outcome else {
        panic!("contacts was not emitted");
    };
    let json = serde_json::to_value(descriptor).unwrap();
    let field = json["resources"][0]["schema"]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "contact")
        .cloned()
        .unwrap();
    #[cfg(feature = "finetype-guided")]
    assert!(field["x-dovetailSemanticType"].is_string(), "{field}");
    #[cfg(not(feature = "finetype-guided"))]
    assert!(field["x-dovetailSemanticType"].is_null(), "{field}");
}
