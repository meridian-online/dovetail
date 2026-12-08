//! CLI-level proof of `dovetail enrich`: text summary, JSON output, column
//! filtering and fail-closed errors.

use std::path::{Path, PathBuf};
use std::process::Command;

use duckdb::Connection;

fn build_fixture(dir: &Path) -> (PathBuf, PathBuf) {
    let lake = dir.join("open.duckdb");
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
             CREATE SCHEMA bls;
             CREATE TABLE bls.soc_2018 (code VARCHAR, title VARCHAR);
             INSERT INTO bls.soc_2018 VALUES
                 ('11-1011', 'Chief Executives'),
                 ('13-2011', 'Accountants and Auditors'),
                 ('15-1252', 'Software Developers');
             INSERT INTO meta.descriptors VALUES (
                 'bls.soc_2018',
                 '{\"title\":\"SOC 2018\",\"description\":\"Occupation codes.\",\"resources\":[{\"name\":\"soc_2018\",\"schema\":{\"primaryKey\":\"code\"}}]}'::JSON
             );
             INSERT INTO meta.fields VALUES
                 ('bls.soc_2018', 'code', 0, 'string', 'representation.identifier.numeric_code', 'SOC code', '{\"pattern\":\"^[0-9]{2}-[0-9]{4}$\",\"minLength\":7,\"maxLength\":7}'::JSON, true),
                 ('bls.soc_2018', 'title', 1, 'string', 'representation.text.plain_text', 'Title', '{}'::JSON, false);",
        )
        .unwrap();

    let db = dir.join("protocol.duckdb");
    Connection::open(&db)
        .unwrap()
        .execute_batch(
            "CREATE TABLE jobs (occ_code VARCHAR, note VARCHAR);
             INSERT INTO jobs VALUES
                 ('11-1011', 'exec'),
                 ('13-2011', 'finance'),
                 ('15-1252', 'eng');",
        )
        .unwrap();

    (db, lake)
}

#[test]
fn enrich_cli_prints_human_summary_and_json() {
    let dir = std::env::temp_dir().join(format!("dovetail-cli-enrich-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (db, lake) = build_fixture(&dir);

    let out = Command::new(env!("CARGO_BIN_EXE_dovetail"))
        .arg("enrich")
        .arg(&db)
        .arg("--lake")
        .arg(format!("meridian={}", lake.display()))
        .arg("--table")
        .arg("jobs")
        .arg("--column")
        .arg("occ_code")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("CONFIRM  jobs.occ_code -> meridian.bls.soc_2018.code"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("adds: title"), "stdout:\n{stdout}");
    assert!(
        stderr.contains("1 confirmed, 0 suggested"),
        "stderr:\n{stderr}"
    );

    let json_out = Command::new(env!("CARGO_BIN_EXE_dovetail"))
        .arg("enrich")
        .arg(&db)
        .arg("--lake")
        .arg(&lake)
        .arg("--json")
        .output()
        .unwrap();
    assert!(json_out.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(parsed["suggestions"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["suggestions"][0]["target_table"], "bls.soc_2018");
    assert_eq!(parsed["suggestions"][0]["status"], "confirmed");

    // Missing --lake exits with usage error code 2.
    let bad = Command::new(env!("CARGO_BIN_EXE_dovetail"))
        .arg("enrich")
        .arg(&db)
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));

    let _ = std::fs::remove_dir_all(&dir);
}
