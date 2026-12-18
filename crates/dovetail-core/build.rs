//! Embeds the FineType release tag (`DOVETAIL_FINETYPE_TAG`) and pinned commit
//! (`DOVETAIL_FINETYPE_COMMIT`) from the workspace `Cargo.toml`, so the
//! FineType DuckDB extension dovetail loads is checked against the same release
//! its in-process `finetype-core` and `finetype-model` crates are built from,
//! and the role corpus's profile cache is stamped with the exact commit.
//!
//! Assumes the workspace layout: this crate at `crates/dovetail-core`, with the
//! workspace `Cargo.toml` two directories up.

use std::path::Path;

fn main() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml");
    println!("cargo:rerun-if-changed={}", manifest.display());
    let text = std::fs::read_to_string(&manifest)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", manifest.display()));

    let mut section = String::new();
    let mut tag: Option<String> = None;
    let mut core_rev: Option<String> = None;
    let mut model_rev: Option<String> = None;

    for raw in text.lines() {
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_string();
            continue;
        }
        match section.as_str() {
            "workspace.metadata.finetype" => {
                if let Some(val) = quoted_value(line, "tag") {
                    tag = Some(val.to_string());
                }
            }
            "workspace.dependencies" => {
                if line.starts_with("finetype-core") && key_matches(line, "finetype-core") {
                    core_rev = extract_inline_field(line, "rev").map(str::to_string);
                } else if line.starts_with("finetype-model") && key_matches(line, "finetype-model")
                {
                    model_rev = extract_inline_field(line, "rev").map(str::to_string);
                }
            }
            _ => {}
        }
    }

    let tag = tag.expect("the workspace Cargo.toml declares [workspace.metadata.finetype] tag");
    assert!(
        is_release_tag(&tag),
        "[workspace.metadata.finetype] tag must be v<major>.<minor>.<patch>, found {tag:?}"
    );

    let core_rev =
        core_rev.expect("the workspace Cargo.toml pins finetype-core by rev = \"<40-char-sha>\"");
    let model_rev =
        model_rev.expect("the workspace Cargo.toml pins finetype-model by rev = \"<40-char-sha>\"");
    assert!(
        is_full_sha(&core_rev),
        "finetype-core rev must be a 40-char lowercase hex commit SHA, found {core_rev:?}"
    );
    assert_eq!(
        core_rev, model_rev,
        "finetype-core ({core_rev}) and finetype-model ({model_rev}) must pin the same commit"
    );

    println!("cargo:rustc-env=DOVETAIL_FINETYPE_TAG={tag}");
    println!("cargo:rustc-env=DOVETAIL_FINETYPE_COMMIT={core_rev}");
}

/// Drop a trailing `# ...` comment outside double quotes.
fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

/// True when `line` starts with `key` followed by whitespace or `=`.
fn key_matches(line: &str, key: &str) -> bool {
    line.strip_prefix(key)
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_whitespace() || c == '='))
}

/// Parse `key = "value"` on a standalone assignment line.
fn quoted_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(key)?;
    if !rest.starts_with(|c: char| c.is_ascii_whitespace() || c == '=') {
        return None;
    }
    let after_eq = rest.trim_start().strip_prefix('=')?.trim_start();
    let after_open = after_eq.strip_prefix('"')?;
    let end = after_open.find('"')?;
    Some(&after_open[..end])
}

/// Extract `field = "value"` from an inline TOML table `{ ... }`.
fn extract_inline_field<'a>(line: &'a str, field: &str) -> Option<&'a str> {
    let open = line.find('{')?;
    let close = line.rfind('}')?;
    if close <= open {
        return None;
    }
    for entry in line[open + 1..close].split(',') {
        if let Some(val) = quoted_value(entry.trim(), field) {
            return Some(val);
        }
    }
    None
}

fn is_release_tag(tag: &str) -> bool {
    let Some(rest) = tag.strip_prefix('v') else {
        return false;
    };
    let mut parts = rest.split('.');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(a), Some(b), Some(c), None)
            if !a.is_empty()
                && !b.is_empty()
                && !c.is_empty()
                && a.bytes().all(|x| x.is_ascii_digit())
                && b.bytes().all(|x| x.is_ascii_digit())
                && c.bytes().all(|x| x.is_ascii_digit())
    )
}

fn is_full_sha(sha: &str) -> bool {
    sha.len() == 40
        && sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
