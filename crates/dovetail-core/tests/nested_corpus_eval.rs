//! The nested baseline: brewtrend landed by survey, unpicked with the
//! proposer's weights as built, and scored against its answer key.
//!
//! `brewtrend_baseline` is local-only. It needs the files
//! `scripts/fetch-role-corpus.sh brewtrend` fetches into `DOVETAIL_CORPUS`;
//! without them it says why and returns. It lands each of the six files into
//! one DuckDB file, runs roles with unpicking under the floor's typing, scores
//! the run with `score_nested` and prints `render_nested`. With
//! `DOVETAIL_UPDATE_RESULTS` set it rewrites the nested section of
//! `tests/role-corpus/RESULTS.md`, from its heading to the end.
//!
//! The weights are not tuned against this set, so it asserts only what must
//! hold with untuned weights, in this order: every landing's SQL runs;
//! unpicking ran to the end (not abandoned, no round failed, no rewrite kept
//! with guard `failed`) and proposed at least one derived table; every
//! derived table's SQL runs against the file alone; at least one proposed
//! table matched the key, so the checks that follow cannot pass on an empty
//! run; no kept column is split out; and table precision is at least
//! [`MIN_TABLE_PRECISION`]. Recall and the rest of the table are recorded,
//! not asserted. The record is written before the quality checks, so a
//! failing run is still recorded.

use std::path::{Path, PathBuf};
use std::process::Command;

use dovetail_core::finetype_ext::TypingRequest;
use dovetail_core::landing::land;
use dovetail_core::nested_eval::{render_nested, score_nested, NESTED_HEADING};
use dovetail_core::nested_key::load_nested_key;
use dovetail_core::role_key::load_answer_key;
use dovetail_core::roles::run_path_with;
use dovetail_core::unpick::Action;
use dovetail_core::unpick_run::FAILED;

/// The least share of proposed tables that must be in the key.
const MIN_TABLE_PRECISION: f64 = 0.8;

/// Each landed table and the file, under the set's directory, it lands from.
const FILES: &[(&str, &str)] = &[
    ("formula", "formula/formula.json"),
    ("cask", "cask/cask.json"),
    ("formula_30d", "formula/30d.json"),
    ("formula_90d", "formula/90d.json"),
    ("cask_30d", "cask/30d.json"),
    ("cask_90d", "cask/90d.json"),
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

fn quote(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn dovetail_commit() -> String {
    Command::new("git")
        .args(["describe", "--always", "--dirty"])
        .current_dir(repo_root())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

/// The day the set was fetched: the oldest modification date of its files,
/// in UTC.
fn fetched_on(data: &Path) -> String {
    let oldest = FILES
        .iter()
        .filter_map(|(_, f)| std::fs::metadata(data.join(f)).ok()?.modified().ok())
        .min()
        .expect("a fetched file");
    let secs = oldest
        .duration_since(std::time::UNIX_EPOCH)
        .expect("a time after the epoch")
        .as_secs();
    let conn = duckdb::Connection::open_in_memory().expect("an in-memory DuckDB");
    conn.query_row(
        &format!(
            "SELECT CAST(DATE '1970-01-01' + {} AS VARCHAR)",
            secs / 86_400
        ),
        [],
        |r| r.get(0),
    )
    .expect("format the fetch date")
}

#[test]
fn brewtrend_baseline() {
    let Some(corpus) = std::env::var_os("DOVETAIL_CORPUS").map(PathBuf::from) else {
        eprintln!("skipping: DOVETAIL_CORPUS is not set; fetch with scripts/fetch-role-corpus.sh brewtrend (local only)");
        return;
    };
    let data = corpus.join("brewtrend");
    let missing: Vec<&str> = FILES
        .iter()
        .map(|(_, f)| *f)
        .filter(|f| !data.join(f).is_file())
        .collect();
    if !missing.is_empty() {
        eprintln!(
            "skipping: {} lacks {missing:?}; fetch with scripts/fetch-role-corpus.sh brewtrend (local only)",
            data.display()
        );
        return;
    }

    // Land each file as survey would, into one DuckDB file.
    let dir = tempfile::tempdir().expect("a temporary directory");
    let db = dir.path().join("brewtrend.duckdb");
    {
        let conn = duckdb::Connection::open(&db).expect("open the DuckDB file");
        for (table, file) in FILES {
            let path = data.join(file);
            let landing = land(&path, table)
                .unwrap_or_else(|e| panic!("{file}: {e}"))
                .unwrap_or_else(|| panic!("{file} was left to the detector"));
            conn.execute_batch(&landing.sql)
                .unwrap_or_else(|e| panic!("{file}: the landing SQL failed: {e}"));
        }
    }

    let model = run_path_with(&db, TypingRequest::Floor, true).expect("run roles over brewtrend");
    let run = &model.unpick;
    // What was decided, for a reader of the run: every role and every
    // nested column's decision with its deciding sentence.
    println!("{}", model.render_summary());
    let warnings = run.warnings();
    assert!(
        run.abandoned.is_none() && run.failed.is_none(),
        "unpicking stopped short: {warnings:?}"
    );
    let failed: Vec<String> = run
        .decisions
        .iter()
        .filter(|d| d.action == Action::KeepNested && d.guard == Some(FAILED))
        .map(|d| format!("{}.{}: {}", d.table, d.column_path, d.evidence.join("; ")))
        .collect();
    assert!(failed.is_empty(), "rewrites failed:\n{}", failed.join("\n"));
    assert!(
        !run.derived.is_empty(),
        "unpicking proposed no table: {warnings:?}"
    );

    // Every derived table's SQL runs against the file alone.
    let conn = duckdb::Connection::open(&db).expect("open the DuckDB file");
    for d in &run.derived {
        let sql = run
            .sql_for(&d.name, &|t| quote(t))
            .unwrap_or_else(|| panic!("no SQL for {}", d.name));
        conn.query_row(&format!("SELECT count(*) FROM ({sql})"), [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap_or_else(|e| panic!("{}: {e}\n{sql}", d.name));
    }
    drop(conn);

    let key_path = repo_root().join("tests/role-corpus/nested/brewtrend.json");
    let key = load_nested_key(&key_path).expect("the brewtrend key");
    let roles = load_answer_key(&key_path).expect("the brewtrend role key");
    let result = score_nested(run, &model, &key, &roles);
    let table = render_nested(std::slice::from_ref(&result));
    println!("{table}");

    if std::env::var_os("DOVETAIL_UPDATE_RESULTS").is_some() {
        let stamp = format!(
            "fetched {}, floor typing, dovetail {}",
            fetched_on(&data),
            dovetail_commit()
        );
        let mut section = format!("{NESTED_HEADING}\n\n");
        section.push_str("brewtrend landed by survey, unpicked with the proposer's weights as built (not tuned against this set) and scored against `nested/brewtrend.json`. Written by the `nested_corpus_eval` test's `brewtrend_baseline` with `DOVETAIL_UPDATE_RESULTS=1`; Homebrew publishes only the current day's files, so a later fetch may move the counts.\n\n");
        section.push_str(&format!("Stamp: {stamp}\n\n"));
        section.push_str(&table);
        let path = repo_root().join("tests/role-corpus/RESULTS.md");
        let existing = std::fs::read_to_string(&path).expect("read RESULTS.md");
        let head = existing
            .match_indices(NESTED_HEADING)
            .find(|(i, _)| *i == 0 || existing[..*i].ends_with('\n'))
            .map_or(existing.as_str(), |(i, _)| &existing[..i]);
        let whole = format!("{}\n\n{section}", head.trim_end());
        std::fs::write(&path, whole).expect("write RESULTS.md");
    }

    let t = &result.tables;
    assert!(
        t.true_pos > 0,
        "no proposed table matched the key: extra {:?}",
        result.extra_tables
    );
    assert!(
        result.over_split.is_empty(),
        "kept columns split out: {:?}",
        result.over_split
    );
    // At least one true positive, so no division by zero.
    let precision = t.true_pos as f64 / (t.true_pos + t.false_pos) as f64;
    assert!(
        precision >= MIN_TABLE_PRECISION,
        "table precision {precision:.2} is below {MIN_TABLE_PRECISION}: extra {:?}",
        result.extra_tables
    );
}
