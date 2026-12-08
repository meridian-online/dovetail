//! Integration tests for lake enrichment discovery (`dovetail_core::enrich`).
//!
//! Uses local DuckDB catalogues holding the exact `meta.descriptors` and
//! `meta.fields` tables arc publishes into DuckLake catalogues, so every test
//! runs offline and deterministically without touching a live lake.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use dovetail_core::enrich::{
    enrich_path, enrich_session, EnrichError, EnrichOptions, EnrichStatus, LakeSpec, MatchBasis,
};
use dovetail_core::evidence::Session;
use dovetail_core::finetype_ext::TypingRequest;
use duckdb::Connection;
use serde_json::{json, Value};

fn build_reference_lake(dir: &Path, filename: &str) -> PathBuf {
    let path = dir.join(filename);
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE SCHEMA meta;
         CREATE TABLE meta.descriptors (table_name VARCHAR, descriptor JSON);
         CREATE TABLE meta.fields (
             table_name VARCHAR,
             column_name VARCHAR,
             ordinal INTEGER,
             type VARCHAR,
             finetype_label VARCHAR,
             description VARCHAR,
             constraints JSON,
             is_key BOOLEAN
         );

         CREATE SCHEMA geo;
         CREATE TABLE geo.postal_codes (
             postal_code VARCHAR,
             city VARCHAR,
             state VARCHAR,
             lat DOUBLE,
             lon DOUBLE
         );
         INSERT INTO geo.postal_codes VALUES
             ('10001', 'New York', 'NY', 40.7506, -73.9971),
             ('90210', 'Beverly Hills', 'CA', 34.0901, -118.4065),
             ('94105', 'San Francisco', 'CA', 37.7897, -122.3942),
             ('60601', 'Chicago', 'IL', 41.8853, -87.6229),
             ('02139', 'Cambridge', 'MA', 42.3647, -71.1042);

         CREATE SCHEMA bls;
         CREATE TABLE bls.soc_2018 (
             code VARCHAR,
             title VARCHAR,
             level VARCHAR
         );
         INSERT INTO bls.soc_2018 VALUES
             ('11-1011', 'Chief Executives', 'detailed'),
             ('13-2011', 'Accountants and Auditors', 'detailed'),
             ('15-1252', 'Software Developers', 'detailed'),
             ('29-1141', 'Registered Nurses', 'detailed');

         CREATE TABLE bls.soc_2010_to_2018 (
             from_code VARCHAR,
             to_code VARCHAR,
             to_title VARCHAR
         );
         INSERT INTO bls.soc_2010_to_2018 VALUES
             ('11-1011', '11-1011', 'Chief Executives'),
             ('13-2011', '13-2011', 'Accountants and Auditors'),
             ('15-1252', '15-1252', 'Software Developers');

         CREATE SCHEMA census;
         CREATE TABLE census.fips (
             code VARCHAR,
             name VARCHAR,
             state_abbr VARCHAR
         );
         INSERT INTO census.fips VALUES
             ('06037', 'Los Angeles County', 'CA'),
             ('36061', 'New York County', 'NY'),
             ('17031', 'Cook County', 'IL');

         CREATE SCHEMA gleif;
         CREATE TABLE gleif.lei (
             lei VARCHAR,
             legal_name VARCHAR,
             country VARCHAR
         );
         INSERT INTO gleif.lei VALUES
             ('529900T8BM49AURSDO55', 'Example Corp', 'DE'),
             ('213800WSGIIZCXF1P572', 'Sample Holdings', 'GB'),
             ('549300MLUDYVRQOOXS22', 'Northwind AG', 'CH'),
             ('0439PH4JW8BY7PLFUQ18', 'Contoso LLC', 'US');

         CREATE SCHEMA sec;
         CREATE TABLE sec.issuers (
             cik INTEGER,
             company_name VARCHAR,
             ticker VARCHAR
         );
         INSERT INTO sec.issuers VALUES
             (320193, 'Apple Inc.', 'AAPL'),
             (789019, 'Microsoft Corp', 'MSFT'),
             (1018724, 'Amazon.com Inc.', 'AMZN');",
    )
    .unwrap();

    let insert_desc = |table: &str, title: &str, desc: &str, homepage: &str, pk: Value| {
        let doc = json!({
            "title": title,
            "description": desc,
            "homepage": homepage,
            "resources": [{
                "name": table,
                "schema": { "primaryKey": pk }
            }]
        });
        conn.execute(
            "INSERT INTO meta.descriptors VALUES (?, ?::JSON)",
            [table, &doc.to_string()],
        )
        .unwrap();
    };

    insert_desc(
        "geo.postal_codes",
        "U.S. Postal Codes",
        "Five-digit U.S. postal codes with city, state and coordinates.",
        "https://example.org/datasets/geo/postal_codes",
        json!("postal_code"),
    );
    insert_desc(
        "bls.soc_2018",
        "SOC 2018 — Standard Occupational Classification",
        "U.S. federal occupation codes and titles.",
        "https://example.org/datasets/bls/soc_2018",
        json!("code"),
    );
    insert_desc(
        "bls.soc_2010_to_2018",
        "SOC 2010 to 2018 Crosswalk",
        "Mapping between 2010 and 2018 occupation codes.",
        "https://example.org/datasets/bls/soc_2010_to_2018",
        json!(["from_code", "to_code"]),
    );
    insert_desc(
        "census.fips",
        "FIPS State and County Codes",
        "Census county and state FIPS codes.",
        "https://example.org/datasets/census/fips",
        json!("code"),
    );
    insert_desc(
        "gleif.lei",
        "GLEIF Legal Entity Identifiers",
        "Global Legal Entity Identifier directory.",
        "https://example.org/datasets/gleif/lei",
        json!("lei"),
    );
    insert_desc(
        "sec.issuers",
        "SEC Issuers",
        "Central Index Key directory for public issuers.",
        "https://example.org/datasets/sec/issuers",
        json!("cik"),
    );

    #[allow(clippy::too_many_arguments)]
    let insert_field = |table: &str,
                        col: &str,
                        ord: i32,
                        ty: &str,
                        label: Option<&str>,
                        desc: Option<&str>,
                        constraints: Value,
                        is_key: bool| {
        conn.execute(
            "INSERT INTO meta.fields VALUES (?, ?, ?, ?, ?, ?, ?::JSON, ?)",
            duckdb::params![
                table,
                col,
                ord,
                ty,
                label,
                desc,
                constraints.to_string(),
                is_key,
            ],
        )
        .unwrap();
    };

    // geo.postal_codes
    insert_field(
        "geo.postal_codes",
        "postal_code",
        0,
        "string",
        Some("geography.address.postal_code"),
        Some("Five-digit postal code."),
        json!({"pattern": "^[0-9]{5}$", "minLength": 5, "maxLength": 5}),
        true,
    );
    insert_field(
        "geo.postal_codes",
        "city",
        1,
        "string",
        Some("geography.location.city"),
        Some("City name."),
        json!({}),
        false,
    );
    insert_field(
        "geo.postal_codes",
        "state",
        2,
        "string",
        Some("geography.location.region"),
        Some("State abbreviation."),
        json!({}),
        false,
    );
    insert_field(
        "geo.postal_codes",
        "lat",
        3,
        "number",
        None,
        Some("Latitude."),
        json!({}),
        false,
    );
    insert_field(
        "geo.postal_codes",
        "lon",
        4,
        "number",
        None,
        Some("Longitude."),
        json!({}),
        false,
    );

    // bls.soc_2018
    insert_field(
        "bls.soc_2018",
        "code",
        0,
        "string",
        Some("representation.identifier.numeric_code"),
        Some("SOC 2018 code."),
        json!({"pattern": "^[0-9]{2}-[0-9]{4}$", "minLength": 7, "maxLength": 7}),
        true,
    );
    insert_field(
        "bls.soc_2018",
        "title",
        1,
        "string",
        Some("representation.text.plain_text"),
        Some("Occupation title."),
        json!({}),
        false,
    );
    insert_field(
        "bls.soc_2018",
        "level",
        2,
        "string",
        None,
        Some("Hierarchy level."),
        json!({"enum": ["major", "minor", "broad", "detailed"]}),
        false,
    );

    // bls.soc_2010_to_2018 (composite key)
    insert_field(
        "bls.soc_2010_to_2018",
        "from_code",
        0,
        "string",
        Some("representation.identifier.numeric_code"),
        Some("2010 SOC code."),
        json!({"pattern": "^[0-9]{2}-[0-9]{4}$", "minLength": 7, "maxLength": 7}),
        true,
    );
    insert_field(
        "bls.soc_2010_to_2018",
        "to_code",
        1,
        "string",
        Some("representation.identifier.numeric_code"),
        Some("2018 SOC code."),
        json!({"pattern": "^[0-9]{2}-[0-9]{4}$", "minLength": 7, "maxLength": 7}),
        true,
    );
    insert_field(
        "bls.soc_2010_to_2018",
        "to_title",
        2,
        "string",
        None,
        Some("2018 occupation title."),
        json!({}),
        false,
    );

    // census.fips
    insert_field(
        "census.fips",
        "code",
        0,
        "string",
        Some("representation.identifier.numeric_code"),
        Some("FIPS code."),
        json!({"pattern": "^([0-9]{2}|[0-9]{5})$", "minLength": 2, "maxLength": 5}),
        true,
    );
    insert_field(
        "census.fips",
        "name",
        1,
        "string",
        None,
        Some("County or state name."),
        json!({}),
        false,
    );
    insert_field(
        "census.fips",
        "state_abbr",
        2,
        "string",
        None,
        None,
        json!({}),
        false,
    );

    // gleif.lei
    insert_field(
        "gleif.lei",
        "lei",
        0,
        "string",
        Some("finance.securities.lei"),
        Some("ISO 17442 LEI."),
        json!({"pattern": "^[A-Z0-9]{18}[0-9]{2}$"}),
        true,
    );
    insert_field(
        "gleif.lei",
        "legal_name",
        1,
        "string",
        None,
        Some("Registered legal name."),
        json!({}),
        false,
    );
    insert_field(
        "gleif.lei",
        "country",
        2,
        "string",
        Some("geography.location.country_code"),
        None,
        json!({}),
        false,
    );

    // sec.issuers
    insert_field(
        "sec.issuers",
        "cik",
        0,
        "integer",
        Some("representation.identifier.numeric_code"),
        Some("SEC Central Index Key."),
        json!({}),
        true,
    );
    insert_field(
        "sec.issuers",
        "company_name",
        1,
        "string",
        None,
        None,
        json!({}),
        false,
    );
    insert_field(
        "sec.issuers",
        "ticker",
        2,
        "string",
        Some("finance.securities.ticker"),
        None,
        json!({}),
        false,
    );

    path
}

#[test]
fn postal_code_column_matches_by_finetype_label_and_confirms_with_executable_join_sql() {
    let dir = tempfile::tempdir().unwrap();
    let lake = build_reference_lake(dir.path(), "open.duckdb");

    let mut session = Session::from_sql(
        "CREATE TABLE shipments (
             shipment_id INTEGER,
             dest_zip VARCHAR,
             contact_email VARCHAR
         );
         INSERT INTO shipments VALUES
             (1, '10001', 'alice@example.com'),
             (2, '90210', 'bob@example.org'),
             (3, '94105', 'carol@example.net'),
             (4, '02139', 'dave@example.co.uk');",
        TypingRequest::Floor,
    )
    .unwrap();

    // Simulate FineType labelling dest_zip as postal_code.
    let mut known = BTreeMap::new();
    known.insert(
        (
            "shipments".to_string(),
            "dest_zip".to_string(),
            "VARCHAR".to_string(),
        ),
        Some("geography.address.postal_code".to_string()),
    );
    session.set_known_labels(known);

    let run = enrich_session(
        &session,
        &[LakeSpec::parse(lake.to_str().unwrap()).unwrap()],
        &EnrichOptions {
            table: Some("shipments".into()),
            column: Some("dest_zip".into()),
            ..Default::default()
        },
    )
    .unwrap();

    // Only geo.postal_codes (exact postal_code label) and census.fips (generic
    // numeric_code label whose 5-digit pattern also admits 5-digit strings)
    // cleared local metadata filtering; the other 5 keys were pruned without
    // reading lake data, and the semi-join eliminated census.fips.
    assert_eq!(run.lakes_attached, 1);
    assert_eq!(run.tables_indexed, 6);
    assert_eq!(run.key_columns_indexed, 7);
    assert_eq!(run.candidates_checked, 2);
    assert_eq!(run.suggestions.len(), 1);

    let s = &run.suggestions[0];
    assert_eq!(s.source_table, "shipments");
    assert_eq!(s.source_column, "dest_zip");
    assert_eq!(
        s.source_finetype.as_deref(),
        Some("geography.address.postal_code")
    );
    assert_eq!(s.lake_alias, "open");
    assert_eq!(s.target_table, "geo.postal_codes");
    assert_eq!(s.target_column, "postal_code");
    assert_eq!(s.table_title.as_deref(), Some("U.S. Postal Codes"));
    assert_eq!(
        s.table_homepage.as_deref(),
        Some("https://example.org/datasets/geo/postal_codes")
    );
    assert!(s.sole_key);
    assert_eq!(s.enrichment_columns, ["city", "state", "lat", "lon"]);
    assert_eq!(s.match_basis, MatchBasis::LabelAndConstraint);
    assert_eq!(s.constraint_fit, Some(1.0));
    assert_eq!(s.sample_distinct, 4);
    assert_eq!(s.matched_distinct, 4);
    assert_eq!(s.overlap, 1.0);
    assert_eq!(s.status, EnrichStatus::Confirmed);

    // Verify the session was left detached from the lake.
    let attached: i64 = session
        .conn()
        .query_row(
            "SELECT count(*) FROM duckdb_databases() WHERE database_name = 'open'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(attached, 0, "lake must be detached after enrich_session");

    // Verify the suggested join_sql actually executes and enriches the rows.
    let verify = Connection::open_in_memory().unwrap();
    verify
        .execute_batch(&format!(
            "ATTACH '{}' AS open (READ_ONLY);
             CREATE TABLE shipments (shipment_id INTEGER, dest_zip VARCHAR, contact_email VARCHAR);
             INSERT INTO shipments VALUES (1, '10001', 'a@b.com'), (2, '94105', 'c@d.com');",
            lake.display()
        ))
        .unwrap();
    let mut stmt = verify.prepare(&s.join_sql).unwrap();
    let cities: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(3))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(cities, ["New York", "San Francisco"]);
}

#[test]
fn constraints_prune_wrong_tables_sharing_numeric_code_label_and_rank_sole_key_first() {
    let dir = tempfile::tempdir().unwrap();
    let lake = build_reference_lake(dir.path(), "open.duckdb");

    let mut session = Session::from_sql(
        "CREATE TABLE workforce (occ VARCHAR);
         INSERT INTO workforce VALUES ('11-1011'), ('13-2011'), ('15-1252');",
        TypingRequest::Floor,
    )
    .unwrap();
    let mut known = BTreeMap::new();
    known.insert(
        (
            "workforce".to_string(),
            "occ".to_string(),
            "VARCHAR".to_string(),
        ),
        Some("representation.identifier.numeric_code".to_string()),
    );
    session.set_known_labels(known);

    let run = enrich_session(
        &session,
        &[LakeSpec::parse(lake.to_str().unwrap()).unwrap()],
        &EnrichOptions::default(),
    )
    .unwrap();

    // Lake has 5 numeric_code keys: bls.soc_2018.code, bls.soc_2010_to_2018.{from_code,to_code},
    // census.fips.code, sec.issuers.cik.
    // census.fips is pruned locally by its pattern; sec.issuers.cik has no constraints so it
    // is checked (and scores 0.0 overlap on non-integer strings); the 3 SOC keys match.
    assert_eq!(run.suggestions.len(), 3);
    // Sole key (bls.soc_2018) is Confirmed and ranks first ahead of the composite crosswalk keys.
    assert_eq!(run.suggestions[0].target_table, "bls.soc_2018");
    assert_eq!(run.suggestions[0].status, EnrichStatus::Confirmed);
    assert!(run.suggestions[0].sole_key);
    assert_eq!(run.suggestions[1].target_table, "bls.soc_2010_to_2018");
    assert_eq!(run.suggestions[1].status, EnrichStatus::Suggested);
    assert!(!run.suggestions[1].sole_key);
    // census.fips was never even semi-joined because its pattern failed locally.
    assert!(run
        .suggestions
        .iter()
        .all(|s| s.target_table != "census.fips"));
    assert_eq!(
        run.candidates_checked, 4,
        "3 SOC keys + unconstrained sec.issuers.cik; census.fips pruned before semi-join"
    );
}

#[test]
fn floor_typing_resolves_lei_by_label_and_soc_by_pattern_without_ml_model() {
    let dir = tempfile::tempdir().unwrap();
    let lake = build_reference_lake(dir.path(), "open.duckdb");

    let db = dir.path().join("client.duckdb");
    Connection::open(&db)
        .unwrap()
        .execute_batch(
            "CREATE TABLE holdings (
                 entity_code VARCHAR,
                 job_code VARCHAR,
                 contact VARCHAR
             );
             INSERT INTO holdings VALUES
                 ('529900T8BM49AURSDO55', '11-1011', 'a@example.com'),
                 ('213800WSGIIZCXF1P572', '13-2011', 'b@example.org'),
                 ('549300MLUDYVRQOOXS22', '15-1252', 'c@example.net');",
        )
        .unwrap();

    let run = enrich_path(
        &db,
        &[LakeSpec::parse(lake.to_str().unwrap()).unwrap()],
        &EnrichOptions::default(),
        TypingRequest::Floor,
    )
    .unwrap();

    // entity_code resolved to finance.securities.lei on the floor -> gleif.lei Confirmed.
    let lei = run
        .suggestions
        .iter()
        .find(|s| s.source_column == "entity_code")
        .expect("LEI must match");
    assert_eq!(lei.target_table, "gleif.lei");
    assert_eq!(lei.match_basis, MatchBasis::LabelAndConstraint);
    assert_eq!(lei.status, EnrichStatus::Confirmed);

    // job_code was unlabelled on the floor -> matched bls.soc_2018 via constraints.pattern!
    let soc = run
        .suggestions
        .iter()
        .find(|s| s.source_column == "job_code" && s.target_table == "bls.soc_2018")
        .expect("SOC must match by constraint");
    assert_eq!(soc.match_basis, MatchBasis::Constraint);
    assert_eq!(soc.status, EnrichStatus::Confirmed);

    // contact was labelled identity.person.email -> never matched any lake key.
    assert!(run.suggestions.iter().all(|s| s.source_column != "contact"));
}

#[test]
fn shape_only_coincidence_is_rejected_by_the_semi_join() {
    let dir = tempfile::tempdir().unwrap();
    let lake = build_reference_lake(dir.path(), "open.duckdb");

    let session = Session::from_sql(
        "CREATE TABLE fake_zips (code VARCHAR);
         INSERT INTO fake_zips VALUES ('99991'), ('99992'), ('99993'), ('99994');",
        TypingRequest::Floor,
    )
    .unwrap();

    let run = enrich_session(
        &session,
        &[LakeSpec::parse(lake.to_str().unwrap()).unwrap()],
        &EnrichOptions::default(),
    )
    .unwrap();

    // The 5-digit values pass geo.postal_codes and census.fips patterns locally,
    // so the semi-joins run, but 0 values exist in either lake table -> 0 suggestions.
    assert!(run.candidates_checked >= 2);
    assert!(run.suggestions.is_empty());
}

#[test]
fn partial_overlap_surfaces_as_suggested_and_respects_min_overlap() {
    let dir = tempfile::tempdir().unwrap();
    let lake = build_reference_lake(dir.path(), "open.duckdb");

    // 3 of 5 distinct values exist in geo.postal_codes -> 60% overlap.
    let session = Session::from_sql(
        "CREATE TABLE customers (zip VARCHAR);
         INSERT INTO customers VALUES ('10001'), ('90210'), ('94105'), ('88881'), ('88882');",
        TypingRequest::Floor,
    )
    .unwrap();

    let run = enrich_session(
        &session,
        &[LakeSpec::parse(lake.to_str().unwrap()).unwrap()],
        &EnrichOptions::default(),
    )
    .unwrap();
    assert_eq!(run.suggestions.len(), 1);
    assert_eq!(run.suggestions[0].target_table, "geo.postal_codes");
    assert_eq!(run.suggestions[0].status, EnrichStatus::Suggested);
    assert!((run.suggestions[0].overlap - 0.6).abs() < 1e-9);

    // Raising min_overlap to 0.8 filters it out.
    let strict = enrich_session(
        &session,
        &[LakeSpec::parse(lake.to_str().unwrap()).unwrap()],
        &EnrichOptions {
            min_overlap: 0.8,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(strict.suggestions.is_empty());
}

#[test]
fn cross_type_integer_and_string_keys_probe_and_emit_valid_join_sql() {
    let dir = tempfile::tempdir().unwrap();
    let lake = build_reference_lake(dir.path(), "open.duckdb");

    // zip_int is INTEGER matching VARCHAR postal_code; cik_str is VARCHAR matching INTEGER cik.
    let mut session = Session::from_sql(
        "CREATE TABLE mixed (zip_int INTEGER, cik_str VARCHAR);
         INSERT INTO mixed VALUES
             (10001, '320193'),
             (90210, '789019'),
             (94105, '1018724');",
        TypingRequest::Floor,
    )
    .unwrap();
    let mut known = BTreeMap::new();
    known.insert(
        (
            "mixed".to_string(),
            "cik_str".to_string(),
            "VARCHAR".to_string(),
        ),
        Some("representation.identifier.numeric_code".to_string()),
    );
    session.set_known_labels(known);

    let run = enrich_session(
        &session,
        &[LakeSpec::parse(lake.to_str().unwrap()).unwrap()],
        &EnrichOptions::default(),
    )
    .unwrap();

    let zip = run
        .suggestions
        .iter()
        .find(|s| s.source_column == "zip_int" && s.target_table == "geo.postal_codes")
        .expect("INTEGER zip matches VARCHAR postal_code");
    assert_eq!(zip.status, EnrichStatus::Confirmed);
    assert!(
        zip.join_sql
            .contains("CAST(s.\"zip_int\" AS VARCHAR) = r.\"postal_code\""),
        "{}",
        zip.join_sql
    );

    let cik = run
        .suggestions
        .iter()
        .find(|s| s.source_column == "cik_str" && s.target_table == "sec.issuers")
        .expect("VARCHAR cik matches INTEGER cik");
    assert_eq!(cik.status, EnrichStatus::Confirmed);
    assert!(
        cik.join_sql
            .contains("TRY_CAST(s.\"cik_str\" AS BIGINT) = r.\"cik\""),
        "{}",
        cik.join_sql
    );

    // Execute both generated SQL queries against a real DuckDB connection to prove parity.
    let verify = Connection::open_in_memory().unwrap();
    verify
        .execute_batch(&format!(
            "ATTACH '{}' AS open (READ_ONLY);
             CREATE TABLE mixed (zip_int INTEGER, cik_str VARCHAR);
             INSERT INTO mixed VALUES (10001, '320193'), (90210, '789019');",
            lake.display()
        ))
        .unwrap();
    let zip_rows: i64 = verify
        .query_row(
            &format!(
                "SELECT count(*) FROM ({}) WHERE city IS NOT NULL",
                zip.join_sql
            ),
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(zip_rows, 2);
    let cik_rows: i64 = verify
        .query_row(
            &format!(
                "SELECT count(*) FROM ({}) WHERE company_name IS NOT NULL",
                cik.join_sql
            ),
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cik_rows, 2);
}

#[test]
fn multiple_lakes_combine_and_respect_explicit_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let lake_a = build_reference_lake(dir.path(), "public_a.duckdb");

    // Second lake holding country codes.
    let lake_b = dir.path().join("public_b.duckdb");
    Connection::open(&lake_b)
        .unwrap()
        .execute_batch(
            "CREATE SCHEMA meta;
             CREATE TABLE meta.descriptors (table_name VARCHAR, descriptor JSON);
             CREATE TABLE meta.fields (
                 table_name VARCHAR, column_name VARCHAR, ordinal INTEGER,
                 type VARCHAR, finetype_label VARCHAR, description VARCHAR,
                 constraints JSON, is_key BOOLEAN
             );
             CREATE SCHEMA naturalearth;
             CREATE TABLE naturalearth.countries (iso_a3 VARCHAR, name VARCHAR);
             INSERT INTO naturalearth.countries VALUES
                 ('USA', 'United States'),
                 ('AUS', 'Australia'),
                 ('GBR', 'United Kingdom');
             INSERT INTO meta.descriptors VALUES (
                 'naturalearth.countries',
                 '{\"title\":\"Countries\",\"resources\":[{\"name\":\"countries\",\"schema\":{\"primaryKey\":\"iso_a3\"}}]}'::JSON
             );
             INSERT INTO meta.fields VALUES
                 ('naturalearth.countries', 'iso_a3', 0, 'string', 'geography.location.country_code', 'ISO-3 code', '{\"pattern\":\"^[A-Z]{3}$\",\"minLength\":3,\"maxLength\":3}'::JSON, true),
                 ('naturalearth.countries', 'name', 1, 'string', 'geography.location.country', 'Country name', '{}'::JSON, false);",
        )
        .unwrap();

    let session = Session::from_sql(
        "CREATE TABLE accounts (zip VARCHAR, iso VARCHAR);
         INSERT INTO accounts VALUES ('10001', 'USA'), ('90210', 'AUS'), ('94105', 'GBR');",
        TypingRequest::Floor,
    )
    .unwrap();

    let lakes = vec![
        LakeSpec::parse(&format!("ref_us={}", lake_a.display())).unwrap(),
        LakeSpec::parse(&format!("ref_world={}", lake_b.display())).unwrap(),
    ];
    let run = enrich_session(&session, &lakes, &EnrichOptions::default()).unwrap();

    assert_eq!(run.lakes_attached, 2);
    assert!(run
        .suggestions
        .iter()
        .any(|s| s.lake_alias == "ref_us" && s.target_table == "geo.postal_codes"));
    assert!(run
        .suggestions
        .iter()
        .any(|s| s.lake_alias == "ref_world" && s.target_table == "naturalearth.countries"));
}

#[test]
fn missing_meta_tables_or_missing_targets_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let bad_lake = dir.path().join("no_meta.duckdb");
    Connection::open(&bad_lake)
        .unwrap()
        .execute_batch("CREATE TABLE plain (id INTEGER);")
        .unwrap();

    let session = Session::from_sql(
        "CREATE TABLE t (x VARCHAR); INSERT INTO t VALUES ('10001');",
        TypingRequest::Floor,
    )
    .unwrap();

    let err = enrich_session(
        &session,
        &[LakeSpec::parse(bad_lake.to_str().unwrap()).unwrap()],
        &EnrichOptions::default(),
    )
    .unwrap_err();
    assert!(
        matches!(err, EnrichError::Lake { .. }) && err.to_string().contains("meta.descriptors"),
        "expected missing meta.descriptors error, got: {err}"
    );

    // Missing file fails closed.
    let missing = dir.path().join("does_not_exist.duckdb");
    let err = enrich_session(
        &session,
        &[LakeSpec::parse(missing.to_str().unwrap()).unwrap()],
        &EnrichOptions::default(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("does not exist"), "{err}");

    // Missing table or column in source DB fails closed.
    let good_lake = build_reference_lake(dir.path(), "open.duckdb");
    let err = enrich_session(
        &session,
        &[LakeSpec::parse(good_lake.to_str().unwrap()).unwrap()],
        &EnrichOptions {
            table: Some("no_such_table".into()),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("no_such_table"), "{err}");

    let err = enrich_session(
        &session,
        &[LakeSpec::parse(good_lake.to_str().unwrap()).unwrap()],
        &EnrichOptions {
            column: Some("no_such_col".into()),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("no_such_col"), "{err}");

    // Detached cleanly even after errors.
    let attached: i64 = session
        .conn()
        .query_row(
            "SELECT count(*) FROM duckdb_databases() WHERE database_name IN ('no_meta', 'open')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(attached, 0);
}

#[test]
fn sampled_runs_are_deterministic_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();
    let lake = build_reference_lake(dir.path(), "open.duckdb");
    let db = dir.path().join("sample.duckdb");
    Connection::open(&db)
        .unwrap()
        .execute_batch(
            "CREATE TABLE t (zip VARCHAR);
             INSERT INTO t VALUES ('10001'), ('90210'), ('94105'), ('60601'), ('02139');",
        )
        .unwrap();

    let opts = EnrichOptions {
        sample_size: 3,
        ..Default::default()
    };
    let lakes = [LakeSpec::parse(lake.to_str().unwrap()).unwrap()];
    let a = serde_json::to_string_pretty(
        &enrich_path(&db, &lakes, &opts, TypingRequest::Floor).unwrap(),
    )
    .unwrap();
    let b = serde_json::to_string_pretty(
        &enrich_path(&db, &lakes, &opts, TypingRequest::Floor).unwrap(),
    )
    .unwrap();
    assert_eq!(a, b);
}

#[test]
fn date_keyed_reference_table_matches_date_column_and_runs_join_sql() {
    let dir = tempfile::tempdir().unwrap();
    let lake = dir.path().join("cal.duckdb");
    Connection::open(&lake)
        .unwrap()
        .execute_batch(
            "CREATE SCHEMA meta;
             CREATE TABLE meta.descriptors (table_name VARCHAR, descriptor JSON);
             CREATE TABLE meta.fields (
                 table_name VARCHAR, column_name VARCHAR, ordinal INTEGER,
                 type VARCHAR, finetype_label VARCHAR, description VARCHAR,
                 constraints JSON, is_key BOOLEAN
             );
             CREATE SCHEMA calendar;
             CREATE TABLE calendar.holidays (holiday_date DATE, holiday_name VARCHAR);
             INSERT INTO calendar.holidays VALUES
                 (DATE '2026-01-01', 'New Year'),
                 (DATE '2026-07-04', 'Independence Day'),
                 (DATE '2026-12-25', 'Christmas');
             INSERT INTO meta.descriptors VALUES (
                 'calendar.holidays',
                 '{\"title\":\"Holidays\",\"resources\":[{\"name\":\"holidays\",\"schema\":{\"primaryKey\":\"holiday_date\"}}]}'::JSON
             );
             INSERT INTO meta.fields VALUES
                 ('calendar.holidays', 'holiday_date', 0, 'date', 'datetime.date.iso', 'Holiday date', '{}'::JSON, true),
                 ('calendar.holidays', 'holiday_name', 1, 'string', 'representation.text.plain_text', 'Name', '{}'::JSON, false);",
        )
        .unwrap();

    let mut session = Session::from_sql(
        "CREATE TABLE events (event_day DATE);
         INSERT INTO events VALUES (DATE '2026-01-01'), (DATE '2026-12-25');",
        TypingRequest::Floor,
    )
    .unwrap();
    let mut known = BTreeMap::new();
    known.insert(
        (
            "events".to_string(),
            "event_day".to_string(),
            "DATE".to_string(),
        ),
        Some("datetime.date.iso".to_string()),
    );
    session.set_known_labels(known);

    let run = enrich_session(
        &session,
        &[LakeSpec::parse(lake.to_str().unwrap()).unwrap()],
        &EnrichOptions::default(),
    )
    .unwrap();

    assert_eq!(run.suggestions.len(), 1);
    let s = &run.suggestions[0];
    assert_eq!(s.target_table, "calendar.holidays");
    assert_eq!(s.status, EnrichStatus::Confirmed);
    assert!(
        s.join_sql.contains("r.* EXCLUDE (\"holiday_date\")"),
        "{}",
        s.join_sql
    );

    let verify = Connection::open_in_memory().unwrap();
    verify
        .execute_batch(&format!(
            "ATTACH '{}' AS cal (READ_ONLY);
             CREATE TABLE events (event_day DATE);
             INSERT INTO events VALUES (DATE '2026-01-01'), (DATE '2026-12-25');",
            lake.display()
        ))
        .unwrap();
    let names: Vec<String> = verify
        .prepare(&s.join_sql)
        .unwrap()
        .query_map([], |r| r.get::<_, String>(1))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(names, ["New Year", "Christmas"]);
}

#[test]
fn unsupported_re2_pattern_records_warning_instead_of_failing_silently() {
    let dir = tempfile::tempdir().unwrap();
    let lake = dir.path().join("regex.duckdb");
    Connection::open(&lake)
        .unwrap()
        .execute_batch(
            "CREATE SCHEMA meta;
             CREATE TABLE meta.descriptors (table_name VARCHAR, descriptor JSON);
             CREATE TABLE meta.fields (
                 table_name VARCHAR, column_name VARCHAR, ordinal INTEGER,
                 type VARCHAR, finetype_label VARCHAR, description VARCHAR,
                 constraints JSON, is_key BOOLEAN
             );
             CREATE SCHEMA codes;
             CREATE TABLE codes.special (code VARCHAR, name VARCHAR);
             INSERT INTO codes.special VALUES ('10001', 'Alpha'), ('10002', 'Beta');
             INSERT INTO meta.descriptors VALUES (
                 'codes.special',
                 '{\"title\":\"Special\",\"resources\":[{\"name\":\"special\",\"schema\":{\"primaryKey\":\"code\"}}]}'::JSON
             );
             INSERT INTO meta.fields VALUES
                 ('codes.special', 'code', 0, 'string', NULL, 'Code', '{\"pattern\":\"^(?=[0-9])[0-9]{5}$\"}'::JSON, true),
                 ('codes.special', 'name', 1, 'string', NULL, 'Name', '{}'::JSON, false);",
        )
        .unwrap();

    let session = Session::from_sql(
        "CREATE TABLE items (k VARCHAR); INSERT INTO items VALUES ('10001'), ('10002');",
        TypingRequest::Floor,
    )
    .unwrap();

    let run = enrich_session(
        &session,
        &[LakeSpec::parse(lake.to_str().unwrap()).unwrap()],
        &EnrichOptions::default(),
    )
    .unwrap();

    assert!(run.suggestions.is_empty());
    assert_eq!(run.warnings.len(), 1);
    assert!(
        run.warnings[0].contains("codes.special.code")
            && run.warnings[0].contains("could not be evaluated"),
        "{:?}",
        run.warnings
    );
}
