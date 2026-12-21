//! The DuckDB engine dovetail links is the one it is pinned to. relate and the
//! extensions it loads depend on the engine's exact version string: DuckDB
//! fetches extensions from a path named after it, so a build that names itself
//! anything else cannot install them.

#[test]
fn the_bundled_duckdb_is_2_0_1() {
    let conn = duckdb::Connection::open_in_memory().unwrap();
    let version: String = conn
        .query_row("SELECT version()", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        version, "v2.0.1",
        "the bundled DuckDB reports {version}, not the release dovetail pins; a CXXFLAGS \
         in the environment that defines DUCKDB_VERSION renames the build"
    );
}

/// The finetype tag dovetail pins, without its leading `v`.
fn pinned_finetype_version() -> &'static str {
    let tag = dovetail_core::finetype_ext::finetype_tag();
    tag.strip_prefix('v').unwrap_or(tag)
}

/// The FineType DuckDB extension that dovetail loads is the release of the
/// version dovetail links. Point `DOVETAIL_FINETYPE_EXTENSION` at that release's
/// `.duckdb_extension` file to run it.
#[test]
fn the_release_extension_reports_the_pinned_version() {
    let Some(extension) =
        std::env::var_os("DOVETAIL_FINETYPE_EXTENSION").map(std::path::PathBuf::from)
    else {
        eprintln!(
            "skipped: set DOVETAIL_FINETYPE_EXTENSION to a FineType release's .duckdb_extension file"
        );
        return;
    };
    assert!(
        extension.is_file(),
        "DOVETAIL_FINETYPE_EXTENSION names {}, which is not a file",
        extension.display()
    );

    // DuckDB derives the extension's entry point from its file name, so the
    // release's own name (finetype-vX.Y.Z-<target>.duckdb_extension) does not load.
    let dir = std::env::temp_dir().join(format!("dovetail-ft-extension-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let copy = dir.join("finetype.duckdb_extension");
    std::fs::copy(&extension, &copy).unwrap();

    let config = duckdb::Config::default()
        .allow_unsigned_extensions()
        .unwrap();
    let conn = duckdb::Connection::open_in_memory_with_flags(config).unwrap();
    conn.execute_batch(&format!("LOAD '{}'", copy.display()))
        .unwrap();
    let version: String = conn
        .query_row("SELECT finetype_version()", [], |row| row.get(0))
        .unwrap();
    std::fs::remove_dir_all(&dir).ok();

    assert_eq!(
        dovetail_core::finetype_ext::parse_reported_version(&version),
        Some(pinned_finetype_version()),
        "unexpected finetype_version(): {version}"
    );
}

/// A discovery session, as landing's probe, never installs or autoloads an
/// extension.
#[test]
fn a_discovery_session_installs_and_autoloads_nothing() {
    use dovetail_core::evidence::Session;
    use dovetail_core::finetype_ext::TypingRequest;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.duckdb");
    duckdb::Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE t AS SELECT 1 AS id;")
        .unwrap();
    let settings = |s: &Session| -> Vec<bool> {
        ["autoinstall_known_extensions", "autoload_known_extensions"]
            .iter()
            .map(|setting| {
                s.conn()
                    .query_row(&format!("SELECT current_setting('{setting}')"), [], |r| {
                        r.get(0)
                    })
                    .unwrap()
            })
            .collect()
    };
    // What a plain in-memory DuckDB has: the defaults an enrich session keeps.
    let defaults: Vec<bool> = ["autoinstall_known_extensions", "autoload_known_extensions"]
        .iter()
        .map(|setting| {
            duckdb::Connection::open_in_memory()
                .unwrap()
                .query_row(&format!("SELECT current_setting('{setting}')"), [], |r| {
                    r.get(0)
                })
                .unwrap()
        })
        .collect();
    assert!(defaults.iter().any(|&on| on), "{defaults:?}");
    let relate = Session::attach(&path, TypingRequest::Floor).unwrap();
    assert_eq!(settings(&relate), [false, false]);
    let built =
        Session::from_sql("CREATE TABLE t AS SELECT 1 AS id;", TypingRequest::Floor).unwrap();
    assert_eq!(settings(&built), [false, false]);
    let enrich = Session::attach_for_lakes(&path, TypingRequest::Floor).unwrap();
    assert_eq!(settings(&enrich), defaults);
}
