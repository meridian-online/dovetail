//! FineType's DuckDB extension, loaded from the file attached to the finetype
//! release dovetail pins, with the floor typing as the fallback.
//!
//! The typing a run uses is requested ([`TypingRequest`]) and reported
//! ([`TypingSource`]). [`TypingRequest::Best`] loads the extension named by
//! `DOVETAIL_FINETYPE_EXTENSION` and its model from `FINETYPE_MODEL_DIR`, and
//! keeps it only when every check passes; any failure is the floor, with a
//! reason naming what was expected and what was found. The extension is never
//! installed from a repository, which cannot honour a pin, and with
//! `FINETYPE_MODEL_DIR` checked first it never fetches a model itself.
//! `scripts/fetch-finetype.sh` fetches both files and prints the two variables.
//!
//! The extension's answers, as FineType's `crates/finetype-duckdb` defines them
//! at the pinned release:
//!
//! - `finetype_version()` is `VARCHAR` `finetype <version>` (optionally
//!   followed by ` (<model provenance>)` from v0.6.70), with no leading `v`.
//! - `finetype_detail(col)` is an aggregate returning a `VARCHAR` holding a JSON
//!   object: `type` (the label, such as `identity.person.email`), `confidence`,
//!   `duckdb_type`, `samples`, `votes` (an object of up to five labels to their
//!   vote shares), and `disambiguation` when a rule decided. A group with
//!   nothing to classify is `{"type":"unknown",...,"samples":0}`, and a failed
//!   classification (a model that would not load, say) is the same with an
//!   `error` key naming why.
//! - `finetype_profile(col)` is the same classification as
//!   `STRUCT(type, confidence, duckdb_type)`.
//!
//! The extension loads its model once per process, on its first
//! classification, and keeps it.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// The variable naming the release's `.duckdb_extension` file.
pub const EXTENSION_VAR: &str = "DOVETAIL_FINETYPE_EXTENSION";
/// The variable naming the model directory; the extension reads it too.
pub const MODEL_DIR_VAR: &str = "FINETYPE_MODEL_DIR";

/// The files FineType's extension requires in its model directory.
const MODEL_FILES: &[&str] = &["model.safetensors", "label_map.json", "config.json"];

/// The name the extension must be loaded under: DuckDB derives the entry point
/// (`finetype_init_c_api`) from the file name, so the release's own name,
/// `finetype-<tag>-<target>.duckdb_extension`, does not load.
const LOAD_NAME: &str = "finetype.duckdb_extension";

/// Five addresses the extension must type as an email.
const PROBE_SQL: &str = "SELECT finetype_detail(v) FROM (VALUES \
     ('alice@example.com'), ('bob.smith@example.org'), ('carol@mail.example.net'), \
     ('dave_92@example.co.uk'), ('erin+news@example.com')) AS probe(v)";

/// The finetype release tag the workspace pins, such as `v0.6.70`.
pub fn finetype_tag() -> &'static str {
    env!("DOVETAIL_FINETYPE_TAG")
}

/// The finetype commit the workspace pins on `finetype-core` and
/// `finetype-model`, which is what dovetail's in-process finetype crates were
/// built from.
pub fn finetype_commit() -> &'static str {
    env!("DOVETAIL_FINETYPE_COMMIT")
}

/// Which typing a run asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypingRequest {
    /// FineType's profile when the pinned extension and its model load and
    /// answer as expected, else the floor.
    Best,
    /// The floor only; the extension is not touched.
    Floor,
}

/// Which typing a run got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypingSource {
    /// The pinned extension loaded and passed the known-answer probe.
    Profiled {
        /// What `finetype_version()` reported, such as `finetype 0.6.70 (model sha256:..., 244 labels, local)`.
        extension_version: String,
        /// SHA-256 over the model directory, as [`load`] describes. The
        /// extension keeps the first model it loads for the life of the
        /// process, so this describes the directory named at the process's
        /// first successful load.
        model_sha256: String,
    },
    /// The model-free floor typing, and why.
    Floor { reason: String },
    /// Labels read from the data packages beside the database; a field with
    /// none is untyped.
    Packages,
}

/// Load FineType's extension into `conn` as `request` asks.
///
/// With [`TypingRequest::Best`], in order: the extension file and the model
/// directory must exist, the model directory must hold the extension's model
/// files, the connection must allow unsigned extensions, the file must load,
/// `finetype_version()` must be the pinned tag's version, and
/// `finetype_detail` must type five email addresses with a label ending
/// `.email`. The first that fails is the floor's reason.
///
/// The release extension is unsigned, and DuckDB refuses `SET
/// allow_unsigned_extensions` once a database is running, so `conn` must have
/// been opened with `duckdb::Config::default().allow_unsigned_extensions()`;
/// one that was not falls back to the floor, saying so.
///
/// The model's identity is a SHA-256 over every file under the directory,
/// taken in order of their `/`-separated relative paths, each contributing its
/// path, a zero byte, its length as a little-endian `u64`, and its bytes. The
/// extension keeps the first model it loads for the life of the process, so a
/// later `load` naming another directory hashes that directory while the
/// extension still classifies with the first.
pub fn load(conn: &duckdb::Connection, request: TypingRequest) -> TypingSource {
    if request == TypingRequest::Floor {
        return floor("floor requested");
    }
    match load_best(conn) {
        Ok(source) => source,
        Err(reason) => TypingSource::Floor { reason },
    }
}

fn floor(reason: &str) -> TypingSource {
    TypingSource::Floor {
        reason: reason.to_string(),
    }
}

fn load_best(conn: &duckdb::Connection) -> Result<TypingSource, String> {
    let tag = finetype_tag();
    let extension = std::env::var_os(EXTENSION_VAR).map(PathBuf::from).ok_or_else(|| {
        format!("{EXTENSION_VAR} is not set; expected the path of FineType {tag}'s release .duckdb_extension")
    })?;
    if !extension.is_file() {
        return Err(format!(
            "{EXTENSION_VAR} names {}, which is not a file; expected FineType {tag}'s release .duckdb_extension",
            extension.display()
        ));
    }

    let model_dir = std::env::var_os(MODEL_DIR_VAR)
        .map(PathBuf::from)
        .ok_or_else(|| {
            format!("{MODEL_DIR_VAR} is not set; expected the directory of FineType's model")
        })?;
    check_model_dir(&model_dir)?;

    allow_unsigned(conn)?;
    let (staging, loadable) = loadable_path(&extension)?;
    let quoted = loadable.display().to_string().replace('\'', "''");
    let loaded = conn.execute_batch(&format!("LOAD '{quoted}'"));
    // DuckDB has mapped the library once LOAD returns; the staged copy can go.
    drop(staging);
    loaded.map_err(|e| {
        format!(
            "FineType {tag}'s extension at {} did not load: {e}",
            extension.display()
        )
    })?;

    let reported: String = conn
        .query_row("SELECT finetype_version()", [], |row| row.get(0))
        .map_err(|e| {
            format!(
                "expected finetype_version() to answer after loading the extension; it failed: {e}"
            )
        })?;
    check_version(tag, &reported)?;

    let model_sha256 = hash_model_dir(&model_dir)?;
    probe(conn)?;
    Ok(TypingSource::Profiled {
        extension_version: reported,
        model_sha256,
    })
}

/// The model directory exists and holds the files the extension loads.
fn check_model_dir(dir: &Path) -> Result<(), String> {
    if !dir.is_dir() {
        return Err(format!(
            "{MODEL_DIR_VAR} names {}, which is not a directory; expected FineType's model",
            dir.display()
        ));
    }
    let missing: Vec<&str> = MODEL_FILES
        .iter()
        .copied()
        .filter(|file| !dir.join(file).is_file())
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut found: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    let found = if found.is_empty() {
        "nothing".to_string()
    } else {
        found.join(", ")
    };
    Err(format!(
        "{MODEL_DIR_VAR} names {}, which does not hold FineType's model: expected {}, missing {}, found {found}",
        dir.display(),
        MODEL_FILES.join(", "),
        missing.join(", ")
    ))
}

/// The connection allows unsigned extensions. DuckDB fixes the setting when the
/// database starts (`SET allow_unsigned_extensions` on a running one is an
/// error), so this only reads it.
fn allow_unsigned(conn: &duckdb::Connection) -> Result<(), String> {
    let enabled: String = conn
        .query_row(
            "SELECT CAST(current_setting('allow_unsigned_extensions') AS VARCHAR)",
            [],
            |row| row.get(0),
        )
        .map_err(|e| format!("could not read allow_unsigned_extensions: {e}"))?;
    if enabled.eq_ignore_ascii_case("true") {
        Ok(())
    } else {
        Err(format!(
            "expected a connection opened with allow_unsigned_extensions, as FineType's release \
             extension is unsigned; found allow_unsigned_extensions = {enabled}"
        ))
    }
}

/// A path to the extension under the name DuckDB loads it by: the file itself
/// when it already has that name, else a copy in a fresh private directory
/// (unpredictable name, owner-only on Unix), which the returned guard removes
/// when dropped. The guard must outlive the `LOAD`.
fn loadable_path(extension: &Path) -> Result<(Option<tempfile::TempDir>, PathBuf), String> {
    if extension.file_name().is_some_and(|name| name == LOAD_NAME) {
        return Ok((None, extension.to_path_buf()));
    }
    let staged = |e: std::io::Error| {
        format!(
            "could not stage {} as {LOAD_NAME} for loading: {e}",
            extension.display()
        )
    };
    let dir = tempfile::Builder::new()
        .prefix("dovetail-finetype-")
        .tempdir()
        .map_err(staged)?;
    let target = dir.path().join(LOAD_NAME);
    std::fs::copy(extension, &target).map_err(staged)?;
    Ok((Some(dir), target))
}

/// Extract the bare `<version>` from `finetype_version()`'s output: either
/// `finetype <version>` (FineType up to v0.6.69) or
/// `finetype <version> (<model provenance>)` (FineType from v0.6.70).
pub fn parse_reported_version(reported: &str) -> Option<&str> {
    let rest = reported.strip_prefix("finetype ")?;
    match rest.split_once(' ') {
        None if !rest.is_empty() => Some(rest),
        Some((version, detail))
            if !version.is_empty()
                && detail.starts_with('(')
                && detail.ends_with(')')
                && detail.len() > 2 =>
        {
            Some(version)
        }
        _ => None,
    }
}

/// `reported` is `finetype <version>` (optionally followed by ` (<details>)`)
/// and the version is `tag`'s, less its `v`.
fn check_version(tag: &str, reported: &str) -> Result<(), String> {
    let expected = tag.strip_prefix('v').unwrap_or(tag);
    let Some(version) = parse_reported_version(reported) else {
        return Err(format!(
            "expected finetype_version() to report `finetype {expected}` (the pinned tag {tag}); found `{reported}`, \
             which is not of the form `finetype <version>`"
        ));
    };
    if version == expected {
        Ok(())
    } else {
        Err(format!(
            "expected finetype_version() to report `finetype {expected}` (the pinned tag {tag}); found `{reported}`"
        ))
    }
}

/// SHA-256 over the model directory, as [`load`] describes.
fn hash_model_dir(dir: &Path) -> Result<String, String> {
    let mut files = Vec::new();
    collect_files(dir, "", &mut files)
        .map_err(|e| format!("could not hash the model directory {}: {e}", dir.display()))?;
    files.sort();
    let mut hasher = Sha256::new();
    for relative in &files {
        let bytes = std::fs::read(dir.join(relative))
            .map_err(|e| format!("could not read model file {relative}: {e}"))?;
        hasher.update(relative.as_bytes());
        hasher.update([0u8]);
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    Ok(hex(&hasher.finalize()))
}

/// Every file under `dir`, as `/`-separated paths relative to it. A symlinked
/// directory is refused rather than followed, so the hash cannot reach outside
/// the model directory or loop.
fn collect_files(dir: &Path, prefix: &str, out: &mut Vec<String>) -> Result<(), String> {
    let unreadable = |e: std::io::Error| format!("could not read {}: {e}", dir.display());
    for entry in std::fs::read_dir(dir).map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let relative = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let path = entry.path();
        let kind = entry.file_type().map_err(unreadable)?;
        if kind.is_dir() {
            collect_files(&path, &relative, out)?;
        } else if kind.is_symlink() && path.is_dir() {
            return Err(format!(
                "expected the model directory to hold only files and directories; found {relative}, \
                 a symlink to a directory"
            ));
        } else {
            out.push(relative);
        }
    }
    Ok(())
}

/// Whether the loaded FineType extension types a nested value in place:
/// `finetype_detail` binds over a `STRUCT`. The pinned release takes `VARCHAR`
/// only, so this is false for it, and false when no extension is loaded.
/// Binding is all it tries, so nothing runs.
pub fn nested_support(conn: &duckdb::Connection) -> bool {
    conn.prepare("SELECT finetype_detail(x) FROM (SELECT {'a': 'x'} AS x)")
        .is_ok()
}

/// `finetype_detail` types five email addresses with a label ending `.email`.
fn probe(conn: &duckdb::Connection) -> Result<(), String> {
    let expected =
        "expected finetype_detail over five email addresses to give a label ending `.email`";
    let detail: String = conn
        .query_row(PROBE_SQL, [], |row| row.get(0))
        .map_err(|e| format!("{expected}; the query failed: {e}"))?;
    let parsed: serde_json::Value = serde_json::from_str(&detail)
        .map_err(|e| format!("{expected}; found output that is not JSON ({e}): {detail}"))?;
    match parsed.get("type").and_then(|t| t.as_str()) {
        Some(label) if label.ends_with(".email") => Ok(()),
        Some(label) => {
            let error = parsed
                .get("error")
                .and_then(|e| e.as_str())
                .map(|e| format!(" (the extension said: {e})"))
                .unwrap_or_default();
            Err(format!("{expected}; found `{label}`{error}"))
        }
        None => Err(format!("{expected}; found no `type` in {detail}")),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::{check_version, hash_model_dir};

    #[test]
    fn the_model_hash_covers_nested_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.json"), b"{}").unwrap();
        std::fs::create_dir(dir.path().join("model2vec")).unwrap();
        let nested = dir.path().join("model2vec/tokenizer.json");
        std::fs::write(&nested, b"one").unwrap();

        let first = hash_model_dir(dir.path()).unwrap();
        assert_eq!(first, hash_model_dir(dir.path()).unwrap());
        std::fs::write(&nested, b"two").unwrap();
        assert_ne!(first, hash_model_dir(dir.path()).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_directory_is_refused() {
        let outside = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("model2vec")).unwrap();
        let err = hash_model_dir(dir.path()).unwrap_err();
        assert!(
            err.contains("model2vec") && err.contains("symlink"),
            "{err}"
        );
    }

    #[test]
    fn version_matching_the_tag_passes() {
        assert_eq!(check_version("v0.6.64", "finetype 0.6.64"), Ok(()));
        assert_eq!(
            check_version(
                "v0.6.70",
                "finetype 0.6.70 (model sha256:fe0a65a85088, 244 labels, local)"
            ),
            Ok(())
        );
        assert_eq!(
            check_version("v0.6.70", "finetype 0.6.70 (model local, not loaded)"),
            Ok(())
        );
    }

    #[test]
    fn a_different_version_names_both() {
        let err = check_version("v0.6.64", "finetype 0.6.65").unwrap_err();
        assert!(err.contains("0.6.64") && err.contains("0.6.65"), "{err}");
        let err = check_version(
            "v0.6.70",
            "finetype 0.6.71 (model sha256:fe0a65a85088, 244 labels, local)",
        )
        .unwrap_err();
        assert!(err.contains("0.6.70") && err.contains("0.6.71"), "{err}");
    }

    #[test]
    fn an_unexpected_shape_is_refused() {
        let err = check_version("v0.6.64", "0.6.64").unwrap_err();
        assert!(err.contains("finetype <version>"), "{err}");
        let err = check_version("v0.6.70", "finetype 0.6.70 trailing").unwrap_err();
        assert!(err.contains("finetype <version>"), "{err}");
        let err = check_version("v0.6.70", "finetype 0.6.70 ()").unwrap_err();
        assert!(err.contains("finetype <version>"), "{err}");
    }
}
