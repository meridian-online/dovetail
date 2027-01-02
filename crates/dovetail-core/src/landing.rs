//! Stage 1: landing a wrapped or nested file as rows.
//!
//! survey's detector reads a file's head and emits a plain load. A file whose
//! rows sit inside an envelope, whose objects explode into hundreds of struct
//! fields, or whose payload changes shape with an event's kind needs DuckDB to
//! look at it first. [`land`] runs a bounded probe in an in-memory DuckDB, in
//! this order:
//!
//! 1. **Reader.** `read_parquet` for Parquet, `read_json` with
//!    `format = 'newline_delimited'` for NDJSON, and `read_json` for JSON. A
//!    GeoJSON `FeatureCollection` is read with `geojson = true` under either
//!    name, so a `.json` and a `.geojson` copy land the same rows.
//! 2. **Envelope.** When a `.json` file is one document whose first byte is
//!    `{` and it holds a list of objects, the rows are that list's elements,
//!    and the envelope's other fields fold onto every row as one `header`
//!    struct. A one-element array, NDJSON and GeoJSON are never envelopes.
//!    A document holding a second list of objects with at least
//!    [`ENVELOPE_MIN_RATIO`] elements, the bar unpicking's envelope rule sets
//!    on a one-row table, is not unwrapped, since one row per element of one
//!    list would copy the other onto every row: it lands as its one row, and
//!    a [`LandingStep::NotUnwrapped`] step says which lists stopped it. A
//!    shorter second list rides in the header.
//! 3. **Explosion re-probe.** When a struct has [`EXPLOSION_MIN_FIELDS`] or
//!    more fields, the file is read again with `map_inference_threshold = 1`;
//!    that load is kept when it shrinks those columns' type text by
//!    [`COLLAPSE_MIN_RATIO`] or more.
//! 4. **Discriminated union.** A struct column whose fields are mostly NULL,
//!    and whose populated fields a low-cardinality text column predicts, is
//!    read as `JSON` and cast to `VARIANT`, so each row keeps its own keys.
//!    Several mostly NULL struct columns that such a column predicts are
//!    tagged with it and landed as they are.
//! 5. **Records by key.** A struct column not read as a union, whose fields
//!    are records sharing most of their own field names but not one
//!    type (a catalogue's overrides by platform), is a map DuckDB could not
//!    infer: it is read as `MAP(VARCHAR, JSON)`, so its names are data and
//!    each record keeps its own keys. It is taken out of any tagged union.
//!    The one read past the probed rows checks that every value in the file
//!    reads as such a map; if not, the struct lands as inferred.
//!
//! The probe reads at most [`PROBE_ROWS`] rows, with `sample_size` pinned to
//! the same number, and every other decision is made on those rows. The emitted load
//! infers over the whole file (`sample_size = -1` for JSON, `inference_mode := 'sax'`
//! for XML) wherever its reader infers,
//! so a key first seen after the probed rows still lands; the descriptor lists
//! the probe's columns, and the header and the report say the table may hold
//! more, and that a column's type may differ. The VARIANT and map reads pin
//! only their own columns, in a second read of the file joined by position,
//! so the other columns infer over the whole file too; that load sets
//! `preserve_insertion_order = true` first, and its header says so. A probe that cannot
//! read every row it reads tries again with `ignore_errors = true`, drops the
//! all-NULL rows that leaves, and says so; the load never ignores errors.
//!
//! Non-XML probes never install or autoload an extension. XML is the one
//! exception: [`land`] chooses the repeating row element from a bounded scan of
//! the file's tag tree, downloads DuckDB's community `webbed` extension on
//! first use (saying so, recording its version and SHA-256, and warning when
//! they change), and reads every record as text (`all_varchar := true`). Where
//! `webbed` has no build (such as Intel Macs) or cannot be installed, XML stays
//! unread.

use std::fmt;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use duckdb::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::nested_evidence::VALUE_NAMES_MIN_FIELDS;
use crate::nested_type::{parse_type, path_sql, path_text, NestedType};
use crate::relate::quote;
use crate::unpick_run::ENVELOPE_MIN_RATIO;
use crate::xml_record::{pick_record_element, XmlRecordChoice};

/// Rows the probe reads.
pub const PROBE_ROWS: u64 = 10_000;
/// A struct with this many fields or more triggers the explosion re-probe.
pub const EXPLOSION_MIN_FIELDS: usize = 20;
/// Type-text length before over after for the re-probe's load to be kept.
pub const COLLAPSE_MIN_RATIO: f64 = 4.0;
/// The share of a struct's fields that must be sparse (over
/// [`SPARSE_NULL_SHARE`] NULL) for it to be read as a union.
pub const UNION_MIN_SPARSE_SHARE: f64 = 0.8;
/// The share of a union's populated values that must fall in the one kind
/// each field (or column) is most populated in.
pub const UNION_MIN_EXPLAINED: f64 = 0.9;
/// A field, or a whole struct column, is sparse when more than this share of
/// rows leave it NULL.
pub const SPARSE_NULL_SHARE: f64 = 0.8;
/// The most distinct values a discriminator may take on the probe. It must
/// also take fewer than half as many values as the probe has rows. A NULL
/// discriminator is not a kind.
pub const UNION_MAX_KINDS: usize = 64;
/// The share of a struct's records' field names that must be common to at
/// least half of the records for its own field names to be read as map keys.
pub const KEYED_MIN_SHARED: f64 = 0.8;
/// The type such a struct is read as. The values stay `JSON` so that a key or
/// a shape first seen after the probed rows still lands.
const KEYED_TYPE: &str = "MAP(VARCHAR, JSON)";
/// How many non-NULL values of each landed scalar column the probe keeps for
/// survey to type, as many as the detector types a column from.
pub const TYPING_SAMPLE_VALUES: usize = 50;

/// The version of DuckDB's community `webbed` extension this build was tested
/// with. Community extensions cannot be pinned by URL, so dovetail records the
/// version and SHA-256 it loads and warns when they change.
pub const WEBBED_TESTED_VERSION: &str = "v2.19.0";

/// Environment variable overriding the file where dovetail records the last
/// seen `webbed` version and SHA-256. Defaults to `$XDG_STATE_HOME/dovetail/webbed.json`
/// (or `$HOME/.local/state/dovetail/webbed.json` on Unix,
/// `$LOCALAPPDATA/dovetail/webbed.json` on Windows).
pub const WEBBED_STATE_ENV: &str = "DOVETAIL_WEBBED_STATE";

/// Serialises `INSTALL webbed FROM community` and state-file updates across
/// threads in the same process so parallel callers do not race on a cold cache.
static WEBBED_LOCK: Mutex<()> = Mutex::new(());

/// One decision the probe made, in the order it made them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LandingStep {
    /// The table function the load reads with.
    Reader { call: String },
    /// A DuckDB community extension loaded for the read (`webbed` for XML).
    Extension {
        name: String,
        version: String,
        sha256: Option<String>,
        downloaded: bool,
    },
    /// The repeating XML element path chosen as the rows (`record_element`),
    /// or the root element when the document stays one row. When `crowded` is
    /// non-empty, those repeating lists each hold records so picking one would
    /// drop the rest. When `omitted` is non-empty, those non-`xmlns` ancestor
    /// attributes and sibling elements along the ancestor path lie outside the
    /// chosen record element and are not loaded. When `scan_truncated` is true,
    /// the bounded tag scan stopped before EOF so `omitted` covers only the
    /// scanned prefix.
    RecordElement {
        path: String,
        crowded: Vec<String>,
        omitted: Vec<String>,
        scan_truncated: bool,
    },
    /// The rows are the elements of the list at `path`; the envelope's other
    /// top-level fields are folded onto every row in a `header` struct.
    Unwrapped { path: String, header: Vec<String> },
    /// The document is one row holding more than one list of records with
    /// at least [`ENVELOPE_MIN_RATIO`] elements: unwrapping one would copy
    /// the others onto every row, so it lands as the one row it is. The
    /// largest list first.
    NotUnwrapped { lists: Vec<String> },
    /// `map_inference_threshold = 1` won the re-probe. It applies to the whole
    /// file, so these are every column whose shape it changed, the exploded
    /// ones and any small struct that became a map beside them.
    MapInference { columns: Vec<String> },
    /// `column` is read as JSON and cast to VARIANT; `discriminator` tells
    /// its shapes apart.
    Variant {
        column: String,
        discriminator: String,
    },
    /// Mutually exclusive struct columns, landed as they are and tagged with
    /// the column that tells them apart.
    TaggedUnion {
        columns: Vec<String>,
        discriminator: String,
    },
    /// `column` is a struct of like records under names that are data, read as
    /// a map from name to record.
    KeyedRecords { column: String, keys: usize },
    /// A GeoJSON `FeatureCollection`: one row per feature, its geometry as
    /// DuckDB's core `GEOMETRY`.
    GeoJsonFeatures,
}

impl LandingStep {
    /// Stable, machine-independent text written to the `.sql` provenance header
    /// (omits run-specific facts such as whether the extension was downloaded
    /// on this run).
    fn sql_header_text(&self) -> String {
        match self {
            LandingStep::Extension {
                name,
                version,
                sha256,
                ..
            } => match sha256 {
                Some(hash) => format!("extension: {name} {version} (sha256: {hash})"),
                None => format!("extension: {name} {version}"),
            },
            other => other.to_string(),
        }
    }
}

impl fmt::Display for LandingStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LandingStep::Reader { call } => write!(f, "reader: {call}"),
            LandingStep::Extension {
                name,
                version,
                sha256,
                downloaded,
            } => {
                let prefix = if *downloaded {
                    "downloaded DuckDB community extension "
                } else {
                    ""
                };
                match sha256 {
                    Some(hash) => write!(f, "extension: {prefix}{name} {version} (sha256: {hash})"),
                    None => write!(f, "extension: {prefix}{name} {version}"),
                }
            }
            LandingStep::RecordElement {
                path,
                crowded,
                omitted,
                scan_truncated,
            } if crowded.is_empty() && omitted.is_empty() => {
                if *scan_truncated {
                    write!(
                        f,
                        "record element: {path} (scanned prefix only; elements after the scan limit are not listed)"
                    )
                } else {
                    write!(f, "record element: {path}")
                }
            }
            LandingStep::RecordElement {
                path,
                crowded,
                omitted,
                scan_truncated,
            } if crowded.is_empty() => {
                const SHOW: usize = 8;
                let label = if *scan_truncated {
                    "leaves out, from scanned prefix"
                } else {
                    "leaves out"
                };
                if omitted.len() <= SHOW {
                    write!(
                        f,
                        "record element: {path} ({label}: {})",
                        omitted.join(", ")
                    )
                } else {
                    write!(
                        f,
                        "record element: {path} ({label}: {}, and {} more)",
                        omitted[..SHOW].join(", "),
                        omitted.len() - SHOW
                    )
                }
            }
            LandingStep::RecordElement { path, crowded, .. } => write!(
                f,
                "record element: {path} (document stays one row; {} each repeat, so choosing one would drop the rest)",
                crowded.join(", ")
            ),
            LandingStep::Unwrapped { path, header } if header.is_empty() => {
                write!(f, "unwrapped: one row per element of {path}")
            }
            LandingStep::Unwrapped { path, header } => write!(
                f,
                "unwrapped: one row per element of {path}; header holds {}",
                header.join(", ")
            ),
            LandingStep::NotUnwrapped { lists } => write!(
                f,
                "not unwrapped: {} each hold at least {ENVELOPE_MIN_RATIO} records, and one row per element of one would copy the others onto every row, so the document lands as one row",
                lists.join(", ")
            ),
            LandingStep::MapInference { columns } => write!(
                f,
                "map inference: map_inference_threshold = 1 applies to the whole file and changes the shape of {}",
                columns.join(", ")
            ),
            LandingStep::Variant {
                column,
                discriminator,
            } => write!(
                f,
                "variant: {column} is read as JSON and cast to VARIANT; {discriminator} tells its shapes apart"
            ),
            LandingStep::TaggedUnion {
                columns,
                discriminator,
            } => write!(
                f,
                "tagged union: {} hold one kind each, told apart by {discriminator}; landed as they are",
                columns.join(", ")
            ),
            LandingStep::KeyedRecords { column, keys } => write!(
                f,
                "records by key: the {keys} fields of {column} are records of one kind whose types differ, so {column} is read as {KEYED_TYPE}, one entry per field"
            ),
            LandingStep::GeoJsonFeatures => {
                write!(f, "geojson: one row per feature, geometry as GEOMETRY")
            }
        }
    }
}

/// A landed file: the load SQL, the table it makes and how the probe got there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Landing {
    /// The whole `.sql`: a provenance header, then `CREATE OR REPLACE TABLE`.
    pub sql: String,
    /// The landed table's (name, DuckDB type), in order.
    pub columns: Vec<(String, String)>,
    pub steps: Vec<LandingStep>,
    /// Up to [`TYPING_SAMPLE_VALUES`] non-NULL values of each scalar column
    /// (not `GEOMETRY`), as text, from the probed rows, for survey to type.
    pub samples: Vec<(String, Vec<String>)>,
    /// The strict probe could not read the file, so it probed again skipping
    /// the rows it could not read.
    pub probe_skipped_rows: bool,
    /// Warnings raised while landing (such as a community extension changing
    /// version or hash).
    pub warnings: Vec<String>,
}

impl Landing {
    /// What the load does beyond what the probe saw, one line each; the
    /// header and the report both carry them.
    pub fn notes(&self) -> Vec<String> {
        notes(&self.steps, self.probe_skipped_rows)
    }
}

fn notes(steps: &[LandingStep], skipped: bool) -> Vec<String> {
    let xml = steps
        .iter()
        .any(|s| matches!(s, LandingStep::Reader { call } if call.starts_with("read_xml(")));
    if xml {
        return vec![format!(
            "the descriptor lists the columns DuckDB found in the first {PROBE_ROWS} rows (or the whole file when smaller); the load scans every record as text (inference_mode := 'sax', all_varchar := true) so a late field is not lost"
        )];
    }
    let json = steps
        .iter()
        .any(|s| matches!(s, LandingStep::Reader { call } if call.starts_with("read_json(")));
    if !json {
        return Vec::new();
    }
    let mut out = vec![format!(
        "the descriptor lists the columns DuckDB found in the first {PROBE_ROWS} rows; the load infers over and reads every row, so the table may hold columns or fields the descriptor does not list, and a column's type may differ from the descriptor's"
    )];
    if steps
        .iter()
        .any(|s| matches!(s, LandingStep::Variant { .. }))
    {
        out.push(
            "the file is read twice, once inferring every column and once taking the union columns as JSON, and each payload is joined to its row by position, with preserve_insertion_order set so both reads keep the file's order".to_string(),
        );
    }
    if steps
        .iter()
        .any(|s| matches!(s, LandingStep::KeyedRecords { .. }))
    {
        out.push(
            "the columns of records by key are taken as maps from a second read of the file and joined to their rows by position, with preserve_insertion_order set so both reads keep the file's order".to_string(),
        );
    }
    if skipped {
        out.push(
            format!("while probing, DuckDB met rows that did not fit the shape of the first {PROBE_ROWS} rows or could not be parsed, and the probe skipped them; the load skips no row, infers over the whole file, and stops only on a row that cannot be parsed"),
        );
    }
    out
}

#[derive(Debug, thiserror::Error)]
pub enum LandingError {
    #[error("DuckDB: {0}")]
    Duckdb(#[from] duckdb::Error),
    #[error("{0}")]
    Held(String),
    /// DuckDB loaded the extension needed for the file (such as `webbed` for
    /// XML) but then failed to read it. Carries the steps taken and warnings
    /// raised before the failure so download notices and extension-change
    /// warnings are never lost.
    #[error("DuckDB: {error}")]
    DuckdbWithContext {
        #[source]
        error: duckdb::Error,
        steps: Vec<LandingStep>,
        warnings: Vec<String>,
    },
}

/// The file extensions survey hands to [`land`] before its detector.
pub fn lands_extension(path: &Path) -> bool {
    matches!(
        extension(path).as_deref(),
        Some("json" | "jsonl" | "ndjson" | "geojson" | "parquet" | "xml")
    )
}

fn extension(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
}

/// Whether survey lands `path` through DuckDB: `.geojson` and `.xml` always,
/// `.json`/`.jsonl`/`.ndjson`/`.parquet` when the probe finds a nested column
/// or a wrapper. `None` leaves the file to survey's detector. `table` names
/// the table the SQL creates.
pub fn land(path: &Path, table: &str) -> Result<Option<Landing>, LandingError> {
    let kind = match extension(path).as_deref() {
        Some("xml") => Kind::Xml,
        Some("parquet") => Kind::Parquet,
        Some("ndjson" | "jsonl") => Kind::Json("newline_delimited"),
        Some("geojson") => Kind::GeoJson,
        Some("json") => Kind::Json(if first_byte(path) == Some(b'[') {
            "array"
        } else {
            "auto"
        }),
        _ => return Ok(None),
    };
    if kind == Kind::Xml {
        return land_xml(path, table, None, true, None);
    }
    match land_as(path, table, kind, false) {
        // A row the reader cannot read stops the strict probe. Probe again
        // skipping such rows, and say so; the load never skips them.
        // A lenient probe that finds the file flat leaves it to the detector
        // as before; only when it fails too does the strict error stand, so
        // survey can say the probe could not read the file.
        Err(strict @ LandingError::Duckdb(_)) if kind.is_json() => {
            match land_as(path, table, kind, true) {
                Err(_) => Err(strict),
                landed => landed,
            }
        }
        landed => landed,
    }
}

/// [`land`] with the reader kind decided. `lenient` probes with
/// `ignore_errors = true` and drops the all-NULL rows that leaves where a row
/// could not be read, so they count in no measure.
fn land_as(
    path: &Path,
    table: &str,
    kind: Kind,
    lenient: bool,
) -> Result<Option<Landing>, LandingError> {
    let source = path.to_string_lossy().into_owned();
    let probe = Probe::open()?;

    let mut steps = Vec::new();
    let mut plan = Plan::new(kind, &source);
    plan.read.lenient = lenient;

    // 1. Reader, with a .json FeatureCollection read as GeoJSON.
    if matches!(kind, Kind::Json("auto")) && probe.is_feature_collection(&plan)? {
        plan.read.kind = Kind::GeoJson;
    }
    if plan.read.kind == Kind::GeoJson {
        steps.push(LandingStep::GeoJsonFeatures);
    }

    // 2. Envelope: only a .json file that is one document opening with `{`.
    let mut columns = probe.describe(&plan)?;
    let mut crowded = None;
    if plan.read.kind == Kind::Json("auto") && first_byte(path) == Some(b'{') {
        match probe.envelope(&columns)? {
            Envelope::Unwrap(unwrap) => {
                plan.unwrap = Some(unwrap);
                columns = probe.describe(&plan)?;
            }
            Envelope::Crowded(lists) => crowded = Some(LandingStep::NotUnwrapped { lists }),
            Envelope::None => {}
        }
    }

    // 3. Explosion re-probe.
    let mut map_inference = None;
    let exploded = columns
        .iter()
        .any(|(_, ty)| widest_struct(ty) >= EXPLOSION_MIN_FIELDS);
    if plan.read.kind.is_json() && exploded {
        if let Some((better, collapsed)) = probe.reprobe(&plan, &columns)? {
            plan = better;
            map_inference = Some(collapsed);
        }
        // The re-probe read into the shared relation whether or not it won:
        // describe the plan again so the union step measures the rows its
        // columns describe.
        columns = probe.describe(&plan)?;
    }

    // 4. Discriminated unions, on a read that was not unwrapped.
    let mut unions = Vec::new();
    if plan.read.kind.is_json() && plan.unwrap.is_none() {
        let (mut variants, mut tagged) = probe.unions(&columns)?;
        // 5. Records by key, among the structs not read as unions. A column
        // read as a map is no longer one of several tagged structs.
        let keyed: Vec<(String, usize)> = columns
            .iter()
            .filter(|(name, _)| !variants.iter().any(|(v, _)| v == name))
            .filter_map(|(name, ty)| Some((name.clone(), keyed_records(ty)?)))
            .filter(|(name, _)| probe.reads_as_map(&plan, name))
            .collect();
        if !keyed.is_empty() {
            let mut typed = plan.clone();
            typed.keyed = keyed.iter().map(|(c, _)| c.clone()).collect();
            // If the map does not read the probe's rows, the struct lands as
            // it is.
            if let Ok(again) = probe.describe(&typed) {
                plan = typed;
                columns = again;
                (variants, tagged) = probe.unions(&columns)?;
                unions.extend(
                    keyed
                        .into_iter()
                        .map(|(column, keys)| LandingStep::KeyedRecords { column, keys }),
                );
            }
        }
        if !variants.is_empty() {
            let mut typed = plan.clone();
            typed.variants = variants.iter().map(|(c, _)| c.clone()).collect();
            // If the cast does not read the probe's rows, the struct lands as
            // it is.
            if probe.describe(&typed).is_ok() {
                plan = typed;
                for (column, discriminator) in variants {
                    unions.push(LandingStep::Variant {
                        column,
                        discriminator,
                    });
                }
            }
        }
        if let Some((tagged, discriminator)) = tagged {
            unions.push(LandingStep::TaggedUnion {
                columns: tagged,
                discriminator,
            });
        }
    }

    let landed = probe.describe_text(&plan)?;
    let nested = landed
        .iter()
        .any(|(_, ty)| parse_type(ty).map(|t| t.is_nested()).unwrap_or(false));
    if plan.read.kind != Kind::GeoJson && plan.unwrap.is_none() && !nested {
        return Ok(None);
    }

    let samples = probe.samples(&landed)?;
    let mut all = vec![LandingStep::Reader {
        call: plan.read.call(Mode::Load),
    }];
    all.extend(steps);
    all.extend(crowded);
    if let Some(unwrap) = &plan.unwrap {
        all.push(LandingStep::Unwrapped {
            path: path_text(&unwrap.path),
            header: unwrap.header.iter().map(|(n, _)| n.clone()).collect(),
        });
    }
    if let Some(columns) = map_inference {
        all.push(LandingStep::MapInference { columns });
    }
    all.extend(unions);

    let sql = render_sql(&probe.version()?, &source, table, &plan, &all, lenient, &[]);
    Ok(Some(Landing {
        sql,
        columns: landed,
        steps: all,
        samples,
        probe_skipped_rows: lenient,
        warnings: Vec::new(),
    }))
}

/// Land an XML file through DuckDB's community `webbed` extension.
///
/// `home_dir`, `allow_community` and `state_path` take defaults in production
/// runs (`None`, `true`, `None`) and are overridden by unit tests to isolate
/// extension installation, simulate missing platform builds or test
/// version-change warnings without touching the user's home directory.
fn land_xml(
    path: &Path,
    table: &str,
    home_dir: Option<&Path>,
    allow_community: bool,
    state_path: Option<&Path>,
) -> Result<Option<Landing>, LandingError> {
    let source = path.to_string_lossy().into_owned();
    let probe = Probe::open_xml(home_dir, allow_community)?;
    let (ext_step, warnings) = probe.ensure_webbed(state_path)?;

    let choice = pick_record_element(path);
    let mut plan = Plan::new(Kind::Xml, &source);
    let mut steps = vec![ext_step];
    if let Some(choice) = choice {
        plan.read.record_element = Some(choice.path().to_string());
        let (crowded, omitted, scan_truncated) = match &choice {
            XmlRecordChoice::Crowded { lists, .. } => (lists.clone(), Vec::new(), false),
            XmlRecordChoice::Repeating {
                omitted,
                scan_truncated,
                ..
            } => (Vec::new(), omitted.clone(), *scan_truncated),
            XmlRecordChoice::Root { .. } => (Vec::new(), Vec::new(), false),
        };
        steps.push(LandingStep::RecordElement {
            path: choice.path().to_string(),
            crowded,
            omitted,
            scan_truncated,
        });
    }

    let landed = match probe.describe_text(&plan) {
        Ok(cols) => cols,
        Err(error) => {
            return Err(LandingError::DuckdbWithContext {
                error,
                steps,
                warnings: warnings.all(),
            });
        }
    };
    let samples = match probe.samples(&landed) {
        Ok(samples) => samples,
        Err(error) => {
            return Err(LandingError::DuckdbWithContext {
                error,
                steps,
                warnings: warnings.all(),
            });
        }
    };
    let mut all = vec![LandingStep::Reader {
        call: plan.read.call(Mode::Load),
    }];
    all.extend(steps);

    // Only stable provenance warnings (such as differing from the tested
    // version) go into the emitted `.sql` header; run-specific change warnings
    // stay on the report and stderr so re-surveying emits identical SQL.
    let sql = render_sql(
        &probe.version()?,
        &source,
        table,
        &plan,
        &all,
        false,
        &warnings.stable,
    );
    Ok(Some(Landing {
        sql,
        columns: landed,
        steps: all,
        samples,
        probe_skipped_rows: false,
        warnings: warnings.all(),
    }))
}

/// The file's first byte after any UTF-8 byte-order mark and whitespace.
pub(crate) fn first_byte(path: &Path) -> Option<u8> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = [0u8; 4096];
    let n = file.read(&mut buf).ok()?;
    // Skip a UTF-8 byte-order mark and leading whitespace.
    let bytes = buf[..n].strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&buf[..n]);
    bytes.iter().copied().find(|b| !b.is_ascii_whitespace())
}

/// The table function family a file is read with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Parquet,
    /// `read_json` with this `format`.
    Json(&'static str),
    GeoJson,
    /// `read_xml` via DuckDB's community `webbed` extension.
    Xml,
}

impl Kind {
    fn is_json(self) -> bool {
        matches!(self, Kind::Json(_) | Kind::GeoJson)
    }
}

/// The reader call, as the emitted SQL writes it.
#[derive(Debug, Clone)]
struct Read {
    kind: Kind,
    source: String,
    map_threshold_one: bool,
    /// Every column with its type, when the reader is told them.
    columns: Option<Vec<(String, String)>>,
    /// Probe with `ignore_errors = true`.
    lenient: bool,
    /// Chosen XML `record_element` path (local names from root, e.g. `/rss/channel/item`).
    record_element: Option<String>,
}

/// Whether a query is for the bounded probe or the emitted load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Infer from, and read, at most [`PROBE_ROWS`] rows.
    Probe,
    /// Infer over the whole file wherever the reader infers.
    Load,
}

impl Read {
    fn call(&self, mode: Mode) -> String {
        let path = literal(&self.source);
        let mut args = vec![path];
        match self.kind {
            Kind::Parquet => return format!("read_parquet({})", args[0]),
            Kind::Xml => {
                if let Some(el) = &self.record_element {
                    args.push(format!("record_element := {}", literal(el)));
                }
                match mode {
                    Mode::Probe => args.push(format!("sample_size := {PROBE_ROWS}")),
                    Mode::Load => args.push("inference_mode := 'sax'".to_string()),
                }
                args.push("all_varchar := true".to_string());
                return format!("read_xml({})", args.join(", "));
            }
            Kind::Json(format) => args.push(format!("format = '{format}'")),
            Kind::GeoJson => args.push("geojson = true".to_string()),
        }
        match (mode, &self.columns) {
            (Mode::Probe, _) => {
                args.push(format!("sample_size = {PROBE_ROWS}"));
                if self.lenient {
                    args.push("ignore_errors = true".to_string());
                }
            }
            (Mode::Load, None) => args.push("sample_size = -1".to_string()),
            // A reader told every column infers nothing.
            (Mode::Load, Some(_)) => {}
        }
        if self.map_threshold_one {
            args.push("map_inference_threshold = 1".to_string());
        }
        if let Some(columns) = &self.columns {
            let pairs: Vec<String> = columns
                .iter()
                .map(|(name, ty)| format!("{}: {}", literal(name), literal(ty)))
                .collect();
            args.push(format!("columns = {{{}}}", pairs.join(", ")));
        }
        format!("read_json({})", args.join(", "))
    }
}

/// What the envelope step found in a one-row document.
enum Envelope {
    /// No list of records to unwrap.
    None,
    /// The rows are the elements of this list.
    Unwrap(Unwrap),
    /// More than one list of records holding at least [`ENVELOPE_MIN_RATIO`]
    /// elements, the largest first: none is unwrapped.
    Crowded(Vec<String>),
}

/// Rows from a list inside a single-row envelope.
#[derive(Debug, Clone)]
struct Unwrap {
    /// The list's path from a top-level column, through structs.
    path: Vec<String>,
    /// The header struct's fields: (name, SQL expression).
    header: Vec<(String, String)>,
    /// The header column's name: `header`, or with a suffix when an element
    /// already has a field of that name.
    header_name: String,
}

/// The landing's query, built up step by step.
#[derive(Debug, Clone)]
struct Plan {
    read: Read,
    unwrap: Option<Unwrap>,
    /// Columns read as JSON and cast to VARIANT.
    variants: Vec<String>,
    /// Columns read as [`KEYED_TYPE`].
    keyed: Vec<String>,
}

impl Plan {
    fn new(kind: Kind, source: &str) -> Self {
        Plan {
            read: Read {
                kind,
                source: source.to_string(),
                map_threshold_one: false,
                columns: None,
                lenient: false,
                record_element: None,
            },
            unwrap: None,
            variants: Vec::new(),
            keyed: Vec::new(),
        }
    }

    /// The `SELECT` that produces the landed rows.
    fn select(&self, mode: Mode) -> String {
        let call = self.read.call(mode);
        if let Some(unwrap) = &self.unwrap {
            let list = path_sql(&unwrap.path);
            if unwrap.header.is_empty() {
                return format!(
                    "SELECT unnest(\"row\")\nFROM (SELECT unnest({list}) AS \"row\" FROM {call})"
                );
            }
            let header = struct_pack(&unwrap.header);
            let name = quote(&unwrap.header_name);
            return format!(
                "SELECT unnest(\"row\"), {name}\nFROM (SELECT unnest({list}) AS \"row\", {header} AS {name} FROM {call})"
            );
        }
        if self.variants.is_empty() && self.keyed.is_empty() {
            return format!("SELECT *\nFROM {call}");
        }
        // Every other column is inferred over the whole file as usual; the
        // union columns come from a second read of the same file that takes
        // them as JSON, and the records by key as maps, so each row keeps its
        // own keys. Two reads of one file line up row for row in a positional
        // join.
        let mut as_json = self.read.clone();
        as_json.columns = Some(
            self.variants
                .iter()
                .map(|c| (c.clone(), "JSON".to_string()))
                .chain(
                    self.keyed
                        .iter()
                        .map(|c| (c.clone(), KEYED_TYPE.to_string())),
                )
                .collect(),
        );
        let casts: Vec<String> = self
            .variants
            .iter()
            .map(|c| format!("CAST(\"as_json\".{} AS VARIANT) AS {}", quote(c), quote(c)))
            .chain(
                self.keyed
                    .iter()
                    .map(|c| format!("\"as_json\".{} AS {}", quote(c), quote(c))),
            )
            .collect();
        format!(
            "SELECT \"landed\".* REPLACE ({})\nFROM {call} AS \"landed\"\nPOSITIONAL JOIN {} AS \"as_json\"",
            casts.join(", "),
            as_json.call(mode)
        )
    }
}

fn struct_pack(fields: &[(String, String)]) -> String {
    let parts: Vec<String> = fields
        .iter()
        .map(|(name, expr)| format!("{} := {expr}", quote(name)))
        .collect();
    format!("struct_pack({})", parts.join(", "))
}

/// A single-quoted SQL string literal.
fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// An in-memory, single-threaded DuckDB that cannot install or autoload an
/// extension.
struct Probe {
    conn: Connection,
}

impl Probe {
    fn open() -> Result<Self, duckdb::Error> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "SET threads = 1;
             SET autoinstall_known_extensions = false;
             SET autoload_known_extensions = false;",
        )?;
        Ok(Probe { conn })
    }

    /// Open a probe for XML: autoinstall and autoload stay off so DuckDB never
    /// fetches anything silently, while [`Probe::ensure_webbed`] installs and
    /// loads `webbed` explicitly.
    fn open_xml(home_dir: Option<&Path>, allow_community: bool) -> Result<Self, duckdb::Error> {
        let probe = Self::open()?;
        if let Some(dir) = home_dir {
            probe.conn.execute_batch(&format!(
                "SET home_directory = {};",
                literal(&dir.to_string_lossy())
            ))?;
        }
        if !allow_community {
            probe
                .conn
                .execute_batch("SET allow_community_extensions = false;")?;
        }
        Ok(probe)
    }

    /// Ensure DuckDB's community `webbed` extension is installed and loaded,
    /// downloading it on first use, hashing the installed file, and comparing
    /// its version and hash against the last recorded state.
    fn ensure_webbed(
        &self,
        state_override: Option<&Path>,
    ) -> Result<(LandingStep, WebbedWarnings), LandingError> {
        let _guard = WEBBED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let installed = self.webbed_installed()?;
        let downloaded = if !installed {
            self.conn
                .execute_batch("INSTALL webbed FROM community;")
                .map_err(|e| {
                    LandingError::Held(format!(
                        "XML stays unread: could not install DuckDB's community webbed extension \
                         (no build for this platform, such as Intel Macs, or offline): {e}"
                    ))
                })?;
            true
        } else {
            false
        };
        self.conn.execute_batch("LOAD webbed;").map_err(|e| {
            LandingError::Held(format!(
                "XML stays unread: could not load DuckDB's community webbed extension: {e}"
            ))
        })?;

        let (version, install_path) = self.webbed_metadata()?;
        let sha256 = if !install_path.is_empty() {
            sha256_file(Path::new(&install_path)).ok()
        } else {
            None
        };
        let state_path = state_override
            .map(PathBuf::from)
            .or_else(default_webbed_state_path);
        let warnings = check_and_record_webbed_state(
            state_path.as_deref(),
            &WebbedRecord {
                version: version.clone(),
                sha256: sha256.clone(),
            },
        );
        Ok((
            LandingStep::Extension {
                name: "webbed".to_string(),
                version,
                sha256,
                downloaded,
            },
            warnings,
        ))
    }

    fn webbed_installed(&self) -> Result<bool, duckdb::Error> {
        let mut stmt = self
            .conn
            .prepare("SELECT installed FROM duckdb_extensions() WHERE extension_name = 'webbed'")?;
        let mut rows = stmt.query([])?;
        if let Some(row) = rows.next()? {
            Ok(row.get::<_, bool>(0)?)
        } else {
            Ok(false)
        }
    }

    fn webbed_metadata(&self) -> Result<(String, String), duckdb::Error> {
        let mut stmt = self.conn.prepare(
            "SELECT coalesce(extension_version, ''), coalesce(install_path, '') \
             FROM duckdb_extensions() WHERE extension_name = 'webbed'",
        )?;
        let mut rows = stmt.query([])?;
        if let Some(row) = rows.next()? {
            Ok((row.get(0)?, row.get(1)?))
        } else {
            Ok((String::new(), String::new()))
        }
    }

    /// DuckDB's version and source id, as `pragma_version()` gives them.
    fn version(&self) -> Result<(String, String), duckdb::Error> {
        self.conn.query_row(
            "SELECT library_version, source_id FROM pragma_version()",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    }

    /// Materialise at most [`PROBE_ROWS`] of the plan's rows as `probe`, and
    /// return their columns' type text.
    fn describe_text(&self, plan: &Plan) -> Result<Vec<(String, String)>, duckdb::Error> {
        self.conn.execute_batch(&format!(
            "CREATE OR REPLACE TEMP TABLE probe AS SELECT * FROM ({}) LIMIT {PROBE_ROWS};",
            plan.select(Mode::Probe)
        ))?;
        let mut stmt = self.conn.prepare(
            "SELECT column_name, data_type FROM information_schema.columns \
             WHERE table_name = 'probe' AND table_schema = 'main' AND table_catalog = 'temp' \
             ORDER BY ordinal_position",
        )?;
        let rows: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        // A row a lenient read could not read comes back NULL in every
        // column; it is no row of the file, so it does not count. A real
        // empty object (`{}`) reads the same and is dropped with them: DuckDB
        // gives no cheap way to tell the two apart, and an empty row carries
        // nothing the probe measures but NULL shares.
        if plan.read.lenient && !rows.is_empty() {
            let all_null: Vec<String> = rows
                .iter()
                .map(|(n, _)| format!("{} IS NULL", quote(n)))
                .collect();
            self.conn.execute_batch(&format!(
                "DELETE FROM probe WHERE {};",
                all_null.join(" AND ")
            ))?;
        }
        Ok(rows)
    }

    /// As [`Probe::describe_text`], each type parsed.
    fn describe(&self, plan: &Plan) -> Result<Vec<(String, NestedType)>, duckdb::Error> {
        self.describe_text(plan)?
            .into_iter()
            .map(|(name, ty)| {
                let parsed = parse_type(&ty).unwrap_or(NestedType::Scalar(ty));
                Ok((name, parsed))
            })
            .collect()
    }

    /// Up to [`TYPING_SAMPLE_VALUES`] non-NULL values, as text, of each scalar
    /// column but `GEOMETRY` in the probed rows.
    #[allow(clippy::type_complexity)]
    fn samples(
        &self,
        columns: &[(String, String)],
    ) -> Result<Vec<(String, Vec<String>)>, duckdb::Error> {
        let mut out = Vec::new();
        for (name, ty) in columns {
            let scalar = parse_type(ty).map(|t| !t.is_nested()).unwrap_or(false);
            if !scalar || ty.starts_with("GEOMETRY") {
                continue;
            }
            let q = quote(name);
            // The probe table was written by one thread, so its scan order is
            // the file's order; no ORDER BY is needed for the same values on
            // every run.
            let mut stmt = self.conn.prepare(&format!(
                "SELECT CAST({q} AS VARCHAR) FROM probe WHERE {q} IS NOT NULL LIMIT {TYPING_SAMPLE_VALUES}"
            ))?;
            let values = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            out.push((name.clone(), values));
        }
        Ok(out)
    }

    fn count(&self, sql: &str) -> Result<i64, duckdb::Error> {
        self.conn.query_row(sql, [], |r| r.get(0))
    }

    /// Whether every value of `column` in the whole file reads as
    /// [`KEYED_TYPE`]. One that does not (an array, text) would stop
    /// the load, which inferring the column would not.
    fn reads_as_map(&self, plan: &Plan, column: &str) -> bool {
        let mut read = plan.read.clone();
        read.columns = Some(vec![(column.to_string(), KEYED_TYPE.to_string())]);
        self.conn
            .execute_batch(&format!(
                "SELECT sum(cardinality({})) FROM {};",
                quote(column),
                read.call(Mode::Load)
            ))
            .is_ok()
    }

    /// Whether a `.json` file is one GeoJSON `FeatureCollection`.
    fn is_feature_collection(&self, plan: &Plan) -> Result<bool, duckdb::Error> {
        let columns = self.describe(plan)?;
        let has = |name: &str, list: bool| {
            columns.iter().any(|(n, ty)| {
                n == name
                    && if list {
                        matches!(ty, NestedType::List(_))
                    } else {
                        matches!(ty, NestedType::Scalar(t) if t == "VARCHAR")
                    }
            })
        };
        if !(has("type", false) && has("features", true)) {
            return Ok(false);
        }
        self.conn.query_row(
            "SELECT count(*) = 1 AND count(*) FILTER (WHERE \"type\" = 'FeatureCollection') = 1 FROM probe",
            [],
            |r| r.get(0),
        )
    }

    /// Step 2: a single-row read holding a list of structs is an envelope.
    /// The list with the most elements holds the rows.
    fn envelope(&self, columns: &[(String, NestedType)]) -> Result<Envelope, duckdb::Error> {
        if self.count("SELECT count(*) FROM probe")? != 1 {
            return Ok(Envelope::None);
        }
        let mut lists = Vec::new();
        for (name, ty) in columns {
            struct_lists(&mut vec![name.clone()], ty, &mut lists);
        }
        let mut best: Option<(i64, Vec<String>)> = None;
        for path in lists {
            let n = self.count(&format!(
                "SELECT coalesce(sum(len({})), 0) FROM probe",
                path_sql(&path)
            ))?;
            if n >= 2 && best.as_ref().is_none_or(|(m, _)| n > *m) {
                best = Some((n, path));
            }
        }
        let Some((_, path)) = best else {
            return Ok(Envelope::None);
        };

        // A second list of records as long as an envelope's would be copied
        // onto every row in the header, a cross product of the two: land the
        // document as one row instead. It is the bar unpicking's envelope
        // rule sets on a one-row table, so the two stages agree; a shorter
        // list (a page's few links) rides in the header.
        let mut others = Vec::new();
        for (name, ty) in columns {
            record_lists(&mut vec![name.clone()], ty, &path, &mut others);
        }
        let mut crowded = Vec::new();
        for other in others {
            let n = self.count(&format!(
                "SELECT coalesce(sum(len({})), 0) FROM probe",
                path_sql(&other)
            ))?;
            if n >= ENVELOPE_MIN_RATIO {
                crowded.push(path_text(&other));
            }
        }
        if !crowded.is_empty() {
            let mut lists = vec![path_text(&path)];
            lists.extend(crowded);
            return Ok(Envelope::Crowded(lists));
        }

        let element_fields = element_fields(columns, &path);
        // DuckDB's column names ignore case, so a field `Header` is taken.
        let taken = |name: &str| element_fields.iter().any(|f| f.eq_ignore_ascii_case(name));
        let mut header_name = "header".to_string();
        let mut k = 2;
        while taken(&header_name) {
            header_name = format!("header_{k}");
            k += 1;
        }
        let header = header_fields(columns, &path, &[]);
        Ok(Envelope::Unwrap(Unwrap {
            path,
            header,
            header_name,
        }))
    }

    /// Step 3: when a struct has [`EXPLOSION_MIN_FIELDS`] fields or more,
    /// read again with `map_inference_threshold = 1` and keep that read when
    /// it shrinks the exploded columns' type text by [`COLLAPSE_MIN_RATIO`].
    /// Returns the new plan and the columns whose type changed.
    fn reprobe(
        &self,
        plan: &Plan,
        columns: &[(String, NestedType)],
    ) -> Result<Option<(Plan, Vec<String>)>, duckdb::Error> {
        let exploded: Vec<&String> = columns
            .iter()
            .filter(|(_, ty)| widest_struct(ty) >= EXPLOSION_MIN_FIELDS)
            .map(|(n, _)| n)
            .collect();
        if exploded.is_empty() {
            return Ok(None);
        }

        let mut again = plan.clone();
        again.read.map_threshold_one = true;
        again.unwrap = None;
        let mut after = self.describe(&again)?;
        if plan.unwrap.is_some() {
            match self.envelope(&after)? {
                Envelope::Unwrap(unwrap) => {
                    again.unwrap = Some(unwrap);
                    after = self.describe(&again)?;
                }
                Envelope::None | Envelope::Crowded(_) => return Ok(None),
            }
        }

        let text = |cols: &[(String, NestedType)]| -> Option<usize> {
            exploded
                .iter()
                .map(|name| {
                    cols.iter()
                        .find(|(n, _)| n == *name)
                        .map(|(_, ty)| ty.to_sql().len())
                })
                .sum()
        };
        let (Some(before_len), Some(after_len)) = (text(columns), text(&after)) else {
            return Ok(None);
        };
        if (before_len as f64) < COLLAPSE_MIN_RATIO * after_len.max(1) as f64 {
            return Ok(None);
        }
        let changed = after
            .iter()
            .filter(|(name, ty)| {
                columns.iter().find(|(n, _)| n == name).map(|(_, t)| t) != Some(ty)
            })
            .map(|(n, _)| n.clone())
            .collect();
        Ok(Some((again, changed)))
    }

    /// Step 4: which struct columns are discriminated unions. Returns each
    /// column to read as VARIANT with its discriminator, and the struct
    /// columns to tag with a shared discriminator.
    #[allow(clippy::type_complexity)]
    fn unions(
        &self,
        columns: &[(String, NestedType)],
    ) -> Result<(Vec<(String, String)>, Option<(Vec<String>, String)>), duckdb::Error> {
        let rows = self.count("SELECT count(*) FROM probe")?;
        let discriminators: Vec<&String> = columns
            .iter()
            .filter(|(_, ty)| matches!(ty, NestedType::Scalar(t) if t == "VARCHAR"))
            .map(|(n, _)| n)
            .collect();
        if rows == 0 || discriminators.is_empty() {
            return Ok((Vec::new(), None));
        }

        let mut variants = Vec::new();
        for (name, ty) in columns {
            let NestedType::Struct(fields) = ty else {
                continue;
            };
            if fields.len() < 2 {
                continue;
            }
            let exprs: Vec<String> = fields
                .iter()
                .map(|(f, _)| format!("struct_extract({}, {})", quote(name), literal(f)))
                .collect();
            if let Some(d) = self.best_discriminator(&discriminators, &exprs, rows, true)? {
                variants.push((name.clone(), d));
            }
        }

        let sparse: Vec<&String> = columns
            .iter()
            .filter(|(n, ty)| {
                matches!(ty, NestedType::Struct(_)) && !variants.iter().any(|(v, _)| v == n)
            })
            .map(|(n, _)| n)
            .collect();
        let mut tagged = None;
        if sparse.len() >= 2 {
            let exprs: Vec<String> = sparse.iter().map(|n| quote(n)).collect();
            let shares = self.null_shares(&exprs, rows)?;
            let kept: Vec<(&String, String)> = sparse
                .iter()
                .zip(exprs)
                .zip(shares)
                .filter(|(_, share)| *share > SPARSE_NULL_SHARE)
                .map(|((n, e), _)| (*n, e))
                .collect();
            if kept.len() >= 2 {
                let exprs: Vec<String> = kept.iter().map(|(_, e)| e.clone()).collect();
                if let Some(d) = self.best_discriminator(&discriminators, &exprs, rows, false)? {
                    tagged = Some((kept.iter().map(|(n, _)| (*n).clone()).collect(), d));
                }
            }
        }
        Ok((variants, tagged))
    }

    fn null_shares(&self, exprs: &[String], rows: i64) -> Result<Vec<f64>, duckdb::Error> {
        let counts: Vec<String> = exprs.iter().map(|e| format!("count({e})")).collect();
        let sql = format!("SELECT {} FROM probe", counts.join(", "));
        let filled: Vec<i64> = self.conn.query_row(&sql, [], |r| {
            (0..exprs.len()).map(|i| r.get::<_, i64>(i)).collect()
        })?;
        Ok(filled
            .iter()
            .map(|&n| 1.0 - n as f64 / rows as f64)
            .collect())
    }

    /// The discriminator that best explains which of `exprs` are populated:
    /// for each expression, the share of its populated values that fall in
    /// the one kind it is most populated in, pooled over the expressions.
    /// Those kinds must be at least two: what is all populated in one kind is
    /// one shape.
    /// With `need_sparse`, at least [`UNION_MIN_SPARSE_SHARE`] of the
    /// expressions must be over [`SPARSE_NULL_SHARE`] NULL. Ties go to the
    /// earlier column.
    fn best_discriminator(
        &self,
        discriminators: &[&String],
        exprs: &[String],
        rows: i64,
        need_sparse: bool,
    ) -> Result<Option<String>, duckdb::Error> {
        if need_sparse {
            let shares = self.null_shares(exprs, rows)?;
            let sparse = shares.iter().filter(|s| **s > SPARSE_NULL_SHARE).count();
            if (sparse as f64) < UNION_MIN_SPARSE_SHARE * exprs.len() as f64 {
                return Ok(None);
            }
        }
        let counts: Vec<String> = exprs.iter().map(|e| format!("count({e})")).collect();
        let mut best: Option<(f64, String)> = None;
        for d in discriminators {
            // NULL is not a kind, but what rows without a kind populate counts
            // as unexplained.
            let sql = format!(
                "SELECT {}, {} IS NULL FROM probe GROUP BY {} ORDER BY {} NULLS LAST",
                counts.join(", "),
                quote(d),
                quote(d),
                quote(d)
            );
            let n = exprs.len();
            let mut stmt = self.conn.prepare(&sql)?;
            let all: Vec<(Vec<i64>, bool)> = stmt
                .query_map([], |r| {
                    let counts = (0..n)
                        .map(|i| r.get::<_, i64>(i))
                        .collect::<Result<Vec<_>, _>>()?;
                    Ok((counts, r.get::<_, bool>(n)?))
                })?
                .collect::<Result<_, _>>()?;
            let unkinded: Vec<i64> = (0..n)
                .map(|i| {
                    all.iter()
                        .filter(|(_, null)| *null)
                        .map(|(g, _)| g[i])
                        .sum()
                })
                .collect();
            let groups: Vec<Vec<i64>> = all
                .into_iter()
                .filter(|(_, null)| !null)
                .map(|(g, _)| g)
                .collect();
            let kinds = groups.len();
            if !(2..=UNION_MAX_KINDS).contains(&kinds) || (kinds as i64) * 2 >= rows {
                continue;
            }
            let mut populated = 0i64;
            let mut explained = 0i64;
            let mut owners = std::collections::BTreeSet::new();
            for i in 0..exprs.len() {
                let filled = groups.iter().map(|g| g[i]).sum::<i64>() + unkinded[i];
                let Some((owner, most)) = groups
                    .iter()
                    .enumerate()
                    .map(|(k, g)| (k, g[i]))
                    .max_by_key(|&(k, n)| (n, std::cmp::Reverse(k)))
                else {
                    continue;
                };
                populated += filled;
                explained += most;
                // A kind owns a field only when it populates it; what rows
                // without a kind populate stays in the denominator alone.
                if most > 0 {
                    owners.insert(owner);
                }
            }
            // Everything populated in one kind is one shape, not a union.
            if populated == 0 || owners.len() < 2 {
                continue;
            }
            let share = explained as f64 / populated as f64;
            if share >= UNION_MIN_EXPLAINED && best.as_ref().is_none_or(|(b, _)| share > *b) {
                best = Some((share, (*d).clone()));
            }
        }
        Ok(best.map(|(_, d)| d))
    }
}

/// Every path to a list of structs reachable from `ty` down a wrapper chain:
/// a struct is walked into only when exactly one of its fields is nested, so
/// `{data: {items: [...], cursor}}` reaches `data.items` but a struct of many
/// sibling objects is not a wrapper.
fn struct_lists(prefix: &mut Vec<String>, ty: &NestedType, out: &mut Vec<Vec<String>>) {
    match ty {
        NestedType::List(inner) if matches!(**inner, NestedType::Struct(_)) => {
            out.push(prefix.clone())
        }
        NestedType::Struct(fields) => {
            let nested: Vec<&(String, NestedType)> =
                fields.iter().filter(|(_, t)| t.is_nested()).collect();
            if let [(name, field)] = nested.as_slice() {
                prefix.push(name.clone());
                struct_lists(prefix, field, out);
                prefix.pop();
            }
        }
        _ => {}
    }
}

/// Every path to a list of structs or maps in `ty`, walking every struct but
/// not into a list, `skip` and what lies beneath it excluded.
fn record_lists(
    prefix: &mut Vec<String>,
    ty: &NestedType,
    skip: &[String],
    out: &mut Vec<Vec<String>>,
) {
    if prefix.as_slice() == skip {
        return;
    }
    match ty {
        NestedType::List(inner)
            if matches!(**inner, NestedType::Struct(_) | NestedType::Map(..)) =>
        {
            out.push(prefix.clone())
        }
        NestedType::Struct(fields) => {
            for (name, field) in fields {
                prefix.push(name.clone());
                record_lists(prefix, field, skip, out);
                prefix.pop();
            }
        }
        _ => {}
    }
}

/// The field names of the list's elements at `path`.
fn element_fields(columns: &[(String, NestedType)], path: &[String]) -> Vec<String> {
    let mut ty = columns.iter().find(|(n, _)| *n == path[0]).map(|(_, t)| t);
    for part in &path[1..] {
        ty = match ty {
            Some(NestedType::Struct(fields)) => {
                fields.iter().find(|(n, _)| n == part).map(|(_, t)| t)
            }
            _ => None,
        };
    }
    match ty {
        Some(NestedType::List(inner)) => match &**inner {
            NestedType::Struct(fields) => fields.iter().map(|(n, _)| n.clone()).collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// The header struct's fields: everything in the envelope but the list at
/// `path`. A struct on the way to the list keeps its other fields; one with
/// none left is dropped.
fn header_fields(
    fields: &[(String, NestedType)],
    path: &[String],
    prefix: &[String],
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (name, ty) in fields {
        let mut here = prefix.to_vec();
        here.push(name.clone());
        if *name != path[0] {
            out.push((name.clone(), path_sql(&here)));
            continue;
        }
        if path.len() > 1 {
            if let NestedType::Struct(inner) = ty {
                let rest = header_fields(inner, &path[1..], &here);
                if !rest.is_empty() {
                    out.push((name.clone(), struct_pack(&rest)));
                }
            }
        }
    }
    out
}

/// How many fields a struct has when they are records of one kind under names
/// that are data: at least [`VALUE_NAMES_MIN_FIELDS`] fields, all structs (or
/// all-NULL), whose own field names are shared ([`KEYED_MIN_SHARED`]). `None`
/// for any other type, and for fields of exactly one type, which unpicking
/// already reads as rows.
fn keyed_records(ty: &NestedType) -> Option<usize> {
    let NestedType::Struct(fields) = ty else {
        return None;
    };
    if fields.iter().all(|(_, t)| *t == fields[0].1) {
        return None;
    }
    let mut records = 0usize;
    let mut seen: std::collections::BTreeMap<String, usize> = Default::default();
    for (_, field) in fields {
        match field {
            NestedType::Struct(inner) => {
                records += 1;
                for (name, _) in inner {
                    *seen.entry(name.to_lowercase()).or_default() += 1;
                }
            }
            NestedType::Scalar(t) if t == "\"NULL\"" => {}
            _ => return None,
        }
    }
    if records < VALUE_NAMES_MIN_FIELDS {
        return None;
    }
    let all: usize = seen.values().sum();
    let shared: usize = seen.values().filter(|n| **n * 2 >= records).sum();
    (shared as f64 >= KEYED_MIN_SHARED * all as f64).then_some(fields.len())
}

/// The most fields any struct in `ty` has.
fn widest_struct(ty: &NestedType) -> usize {
    match ty {
        NestedType::Struct(fields) | NestedType::Union(fields) => fields
            .iter()
            .map(|(_, t)| widest_struct(t))
            .max()
            .unwrap_or(0)
            .max(if matches!(ty, NestedType::Struct(_)) {
                fields.len()
            } else {
                0
            }),
        NestedType::List(inner) | NestedType::Array(inner, _) => widest_struct(inner),
        NestedType::Map(key, value) => widest_struct(key).max(widest_struct(value)),
        NestedType::Scalar(_) | NestedType::Json | NestedType::Variant => 0,
    }
}

/// The last `webbed` version and SHA-256 dovetail recorded, persisted so a
/// change in the community registry raises a warning on the next survey.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct WebbedRecord {
    version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
}

impl WebbedRecord {
    fn label(&self) -> String {
        let ver = if self.version.is_empty() {
            "unknown"
        } else {
            &self.version
        };
        match &self.sha256 {
            Some(hash) => format!("{ver} (sha256: {})", &hash[..hash.len().min(12)]),
            None => ver.to_string(),
        }
    }
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

fn default_webbed_state_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(WEBBED_STATE_ENV) {
        if !path.is_empty() {
            return Some(PathBuf::from(path));
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("dovetail").join("webbed.json"));
        }
    }
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        if !local.is_empty() {
            return Some(PathBuf::from(local).join("dovetail").join("webbed.json"));
        }
    }
    let home = std::env::var_os("HOME")?;
    if home.is_empty() {
        return None;
    }
    Some(
        PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("dovetail")
            .join("webbed.json"),
    )
}

fn write_webbed_state(path: &Path, record: &WebbedRecord) -> std::io::Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(dir) = parent {
        std::fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_string_pretty(record)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let mut tmp = match parent {
        Some(dir) => tempfile::NamedTempFile::new_in(dir)?,
        None => tempfile::NamedTempFile::new_in(Path::new("."))?,
    };
    tmp.write_all(json.as_bytes())?;
    tmp.write_all(b"\n")?;
    tmp.flush()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Warnings from checking `webbed`'s version and hash, split between
/// run-specific state transitions (shown in the report and stderr only) and
/// stable version mismatches against [`WEBBED_TESTED_VERSION`] (also stamped
/// in the emitted `.sql` header).
#[derive(Debug, Default, PartialEq, Eq)]
struct WebbedWarnings {
    transient: Vec<String>,
    stable: Vec<String>,
}

impl WebbedWarnings {
    fn all(self) -> Vec<String> {
        let mut out = self.transient;
        out.extend(self.stable);
        out
    }
}

/// Compare `current` against any previously recorded `webbed` version/SHA-256
/// and against [`WEBBED_TESTED_VERSION`], returning warnings when either
/// differs, and persist `current` so future runs see it. Only a missing state
/// file (`ErrorKind::NotFound`) is treated as a silent first run; unreadable,
/// corrupt, unwritable or unresolvable state paths emit a transient warning so
/// change tracking never disables itself silently.
fn check_and_record_webbed_state(
    state_path: Option<&Path>,
    current: &WebbedRecord,
) -> WebbedWarnings {
    let mut warnings = WebbedWarnings::default();
    let previous: Option<WebbedRecord> = match state_path {
        None => {
            warnings.transient.push(
                "could not resolve a state file path for webbed; version and hash changes will not be tracked"
                    .to_string(),
            );
            None
        }
        Some(path) => match std::fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str(&text) {
                Ok(record) => Some(record),
                Err(e) => {
                    warnings.transient.push(format!(
                        "could not parse webbed state at {}: {e}; previous version could not be checked",
                        path.display()
                    ));
                    None
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                warnings.transient.push(format!(
                    "could not read webbed state at {}: {e}; previous version could not be checked",
                    path.display()
                ));
                None
            }
        },
    };
    let changed = match &previous {
        Some(prev) if prev != current => {
            warnings.transient.push(format!(
                "webbed changed from {} to {}; a different version of the community extension may read the same XML file differently",
                prev.label(),
                current.label()
            ));
            true
        }
        Some(_) => false,
        None => true,
    };
    if !current.version.is_empty() && current.version != WEBBED_TESTED_VERSION {
        warnings.stable.push(format!(
            "webbed is {} (dovetail was tested with {WEBBED_TESTED_VERSION}); a different version of the community extension may read XML differently (run `FORCE INSTALL webbed FROM community;` in DuckDB to refresh it)",
            current.version
        ));
    }
    if changed {
        if let Some(path) = state_path {
            if let Err(e) = write_webbed_state(path, current) {
                warnings.transient.push(format!(
                    "could not record webbed state at {}: {e}; future version changes will not be detected",
                    path.display()
                ));
            }
        }
    }
    warnings
}

/// The emitted `.sql`: a provenance header naming what produced it, then the
/// load.
fn render_sql(
    version: &(String, String),
    source: &str,
    table: &str,
    plan: &Plan,
    steps: &[LandingStep],
    skipped: bool,
    warnings: &[String],
) -> String {
    let one_line = |s: &str| s.replace('\r', "\\r").replace('\n', "\\n");
    let mut sql = String::new();
    sql.push_str("-- Generated by dovetail survey: landed through DuckDB\n");
    sql.push_str(&format!("-- dovetail {}\n", env!("CARGO_PKG_VERSION")));
    sql.push_str(&format!(
        "-- duckdb {} (source id {})\n",
        version.0, version.1
    ));
    sql.push_str(&format!("-- source: {}\n", one_line(source)));
    sql.push_str("-- rung: sql\n");
    for step in steps {
        sql.push_str(&format!("-- step: {}\n", one_line(&step.sql_header_text())));
    }
    for note in notes(steps, skipped) {
        sql.push_str(&format!("-- note: {note}\n"));
    }
    for warning in warnings {
        sql.push_str(&format!("-- warning: {}\n", one_line(warning)));
    }
    sql.push('\n');
    if plan.read.kind == Kind::Xml {
        sql.push_str("INSTALL webbed FROM community;\n");
        sql.push_str("LOAD webbed;\n");
    }
    if !plan.variants.is_empty() || !plan.keyed.is_empty() {
        sql.push_str("SET preserve_insertion_order = true;\n");
    }
    sql.push_str(&format!(
        "CREATE OR REPLACE TABLE {} AS\n{};\n",
        quote(table),
        plan.select(Mode::Load)
    ));
    sql
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ty(text: &str) -> NestedType {
        parse_type(text).unwrap()
    }

    #[test]
    fn widest_struct_finds_the_widest_level() {
        assert_eq!(widest_struct(&ty("VARCHAR")), 0);
        assert_eq!(
            widest_struct(&ty(
                "STRUCT(a INTEGER, b STRUCT(c INTEGER, d INTEGER, e INTEGER))[]"
            )),
            3
        );
        assert_eq!(widest_struct(&ty("MAP(VARCHAR, STRUCT(a INTEGER))")), 1);
    }

    #[test]
    fn like_records_under_differing_types_are_keyed() {
        // The same records, one with a field of another type and one sparse.
        let platforms =
            "STRUCT(tahoe STRUCT(url VARCHAR, sha VARCHAR, files MAP(VARCHAR, JSON)[]), \
             sonoma STRUCT(url VARCHAR, sha VARCHAR, files STRUCT(app VARCHAR)[]), \
             linux STRUCT(url VARCHAR), bsd \"NULL\")";
        assert_eq!(keyed_records(&ty(platforms)), Some(4));
        // One type throughout is unpicking's to read.
        assert_eq!(
            keyed_records(&ty(
                "STRUCT(a STRUCT(x INTEGER), b STRUCT(x INTEGER), c STRUCT(x INTEGER))"
            )),
            None
        );
        // Named attributes: records of different kinds, a scalar beside them,
        // or too few to tell.
        for other in [
            "STRUCT(code STRUCT(text VARCHAR), subject STRUCT(ref VARCHAR), period STRUCT(s DATE, e DATE))",
            "STRUCT(a STRUCT(x INTEGER), b STRUCT(x VARCHAR), c STRUCT(x DATE), n INTEGER)",
            "STRUCT(a STRUCT(x INTEGER), b STRUCT(x VARCHAR))",
            "MAP(VARCHAR, STRUCT(x INTEGER))",
        ] {
            assert_eq!(keyed_records(&ty(other)), None, "{other}");
        }
    }

    #[test]
    fn lists_of_structs_are_found_through_structs_only() {
        let mut out = Vec::new();
        let t = ty("STRUCT(cursor VARCHAR, inner STRUCT(n INTEGER, items STRUCT(x INTEGER)[]))");
        struct_lists(&mut vec!["data".into()], &t, &mut out);
        assert_eq!(
            out,
            vec![["data", "inner", "items"].map(String::from).to_vec()]
        );

        // A struct with several nested fields is not a wrapper.
        let mut out = Vec::new();
        let t = ty("STRUCT(a STRUCT(x INTEGER)[], b STRUCT(y INTEGER)[])");
        struct_lists(&mut vec!["facts".into()], &t, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn the_header_keeps_what_the_list_leaves() {
        let columns = vec![
            ("meta".to_string(), ty("STRUCT(total BIGINT)")),
            (
                "data".to_string(),
                ty("STRUCT(items STRUCT(x INTEGER)[], cursor VARCHAR)"),
            ),
            ("only".to_string(), ty("STRUCT(rows STRUCT(x INTEGER)[])")),
        ];
        let header = header_fields(&columns, &["data".into(), "items".into()], &[]);
        assert_eq!(
            header,
            vec![
                ("meta".to_string(), "\"meta\"".to_string()),
                (
                    "data".to_string(),
                    "struct_pack(\"cursor\" := \"data\".\"cursor\")".to_string()
                ),
                ("only".to_string(), "\"only\"".to_string()),
            ]
        );
        let header = header_fields(&columns, &["only".into(), "rows".into()], &[]);
        assert_eq!(header.len(), 2, "a struct holding only the list is dropped");
    }

    #[test]
    fn a_reader_call_quotes_its_path_and_infers_over_the_file_on_load() {
        let mut plan = Plan::new(Kind::Json("auto"), "it's.json");
        assert_eq!(
            plan.read.call(Mode::Probe),
            "read_json('it''s.json', format = 'auto', sample_size = 10000)"
        );
        assert_eq!(
            plan.read.call(Mode::Load),
            "read_json('it''s.json', format = 'auto', sample_size = -1)"
        );
        plan.read.columns = Some(vec![("a".into(), "JSON".into())]);
        assert_eq!(
            plan.read.call(Mode::Load),
            "read_json('it''s.json', format = 'auto', columns = {'a': 'JSON'})"
        );
        plan.read.kind = Kind::Parquet;
        assert_eq!(plan.read.call(Mode::Load), "read_parquet('it''s.json')");
        plan.read.kind = Kind::Xml;
        plan.read.record_element = Some("/rss/channel/item".into());
        assert_eq!(
            plan.read.call(Mode::Probe),
            "read_xml('it''s.json', record_element := '/rss/channel/item', sample_size := 10000, all_varchar := true)"
        );
        assert_eq!(
            plan.read.call(Mode::Load),
            "read_xml('it''s.json', record_element := '/rss/channel/item', inference_mode := 'sax', all_varchar := true)"
        );
    }

    #[test]
    fn webbed_state_records_version_and_warns_when_it_changes() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("webbed.json");
        let v1 = WebbedRecord {
            version: WEBBED_TESTED_VERSION.to_string(),
            sha256: Some("aaaa1111bbbb2222".to_string()),
        };
        // First run records the version with no warning.
        assert!(check_and_record_webbed_state(Some(&state), &v1)
            .all()
            .is_empty());
        // Same version and hash again: silent.
        assert!(check_and_record_webbed_state(Some(&state), &v1)
            .all()
            .is_empty());

        // Same version string, different binary hash: warns about the change
        // (transient only, never polluting the deterministic `.sql` header).
        let v1_rebuilt = WebbedRecord {
            version: WEBBED_TESTED_VERSION.to_string(),
            sha256: Some("cccc3333dddd4444".to_string()),
        };
        let warnings = check_and_record_webbed_state(Some(&state), &v1_rebuilt);
        assert_eq!(warnings.transient.len(), 1, "{warnings:?}");
        assert!(warnings.stable.is_empty(), "{warnings:?}");
        assert!(
            warnings.transient[0].contains("webbed changed from"),
            "{warnings:?}"
        );
        assert!(
            warnings.transient[0].contains("aaaa1111bbbb"),
            "{warnings:?}"
        );
        assert!(
            warnings.transient[0].contains("cccc3333dddd"),
            "{warnings:?}"
        );

        // Older or newer version string: transient change warning + stable
        // version warning with refresh instructions (accurate in either direction).
        for version in ["v2.17.0", "v2.99.0"] {
            let other = WebbedRecord {
                version: version.to_string(),
                sha256: Some(format!("hash-{version}")),
            };
            let warnings = check_and_record_webbed_state(Some(&state), &other);
            assert_eq!(warnings.transient.len(), 1, "{version}: {warnings:?}");
            assert_eq!(warnings.stable.len(), 1, "{version}: {warnings:?}");
            assert!(
                warnings.transient[0].contains("webbed changed from"),
                "{version}: {warnings:?}"
            );
            assert!(
                warnings.stable[0].contains(version)
                    && warnings.stable[0].contains(WEBBED_TESTED_VERSION)
                    && warnings.stable[0].contains("a different version")
                    && warnings.stable[0].contains("FORCE INSTALL webbed FROM community;"),
                "{version}: {warnings:?}"
            );
        }

        // Corrupt state file emits a transient warning (never silently treated
        // as a first run) while staying out of stable `.sql` header warnings.
        let corrupt = dir.path().join("corrupt.json");
        std::fs::write(&corrupt, "{not valid json").unwrap();
        let warnings = check_and_record_webbed_state(Some(&corrupt), &v1);
        assert!(
            warnings
                .transient
                .iter()
                .any(|w| w.contains("could not parse webbed state")),
            "{warnings:?}"
        );
        assert!(warnings.stable.is_empty(), "{warnings:?}");

        // Unwritable state path (under a regular file) emits transient
        // warnings rather than silently disabling drift detection.
        let blocker = dir.path().join("regular-file");
        std::fs::write(&blocker, "x").unwrap();
        let unwritable = blocker.join("webbed.json");
        let warnings = check_and_record_webbed_state(Some(&unwritable), &v1);
        assert!(
            warnings
                .transient
                .iter()
                .any(|w| w.contains("could not record webbed state")),
            "{warnings:?}"
        );
        assert!(warnings.stable.is_empty(), "{warnings:?}");

        // Unresolvable state path (`None`) warns once transiently.
        let warnings = check_and_record_webbed_state(None, &v1);
        assert!(
            warnings
                .transient
                .iter()
                .any(|w| w.contains("could not resolve a state file path")),
            "{warnings:?}"
        );
        assert!(warnings.stable.is_empty(), "{warnings:?}");
    }

    #[test]
    fn xml_sql_header_is_identical_whether_webbed_was_downloaded_or_cached() {
        let mut plan = Plan::new(Kind::Xml, "feed.xml");
        plan.read.record_element = Some("/rss/channel/item".into());
        let version = ("v2.0.1".to_string(), "8d78114e90".to_string());
        let make_steps = |downloaded: bool| {
            vec![
                LandingStep::Reader {
                    call: plan.read.call(Mode::Load),
                },
                LandingStep::Extension {
                    name: "webbed".into(),
                    version: WEBBED_TESTED_VERSION.into(),
                    sha256: Some("abcd1234".into()),
                    downloaded,
                },
                LandingStep::RecordElement {
                    path: "/rss/channel/item".into(),
                    crowded: Vec::new(),
                    omitted: vec!["/rss/channel/title".into()],
                    scan_truncated: false,
                },
            ]
        };
        let cold = render_sql(
            &version,
            "feed.xml",
            "feed",
            &plan,
            &make_steps(true),
            false,
            &[],
        );
        let warm = render_sql(
            &version,
            "feed.xml",
            "feed",
            &plan,
            &make_steps(false),
            false,
            &[],
        );
        assert_eq!(cold, warm);
        assert!(!cold.contains("downloaded"), "{cold}");
        assert!(
            make_steps(true)[1].to_string().contains("downloaded"),
            "report still announces the first-use download"
        );
    }

    #[test]
    fn record_element_display_distinguishes_prefix_truncation_and_omissions() {
        let plain_whole = LandingStep::RecordElement {
            path: "/records/record".into(),
            crowded: Vec::new(),
            omitted: Vec::new(),
            scan_truncated: false,
        }
        .to_string();
        assert_eq!(plain_whole, "record element: /records/record");

        let plain_truncated = LandingStep::RecordElement {
            path: "/export/item".into(),
            crowded: Vec::new(),
            omitted: Vec::new(),
            scan_truncated: true,
        }
        .to_string();
        assert!(
            plain_truncated.contains("scanned prefix only"),
            "{plain_truncated}"
        );
        assert!(!plain_truncated.contains("leaves out"), "{plain_truncated}");

        let omitted_whole = LandingStep::RecordElement {
            path: "/rss/channel/item".into(),
            crowded: Vec::new(),
            omitted: vec!["/rss/channel/title".into()],
            scan_truncated: false,
        }
        .to_string();
        assert_eq!(
            omitted_whole,
            "record element: /rss/channel/item (leaves out: /rss/channel/title)"
        );

        let omitted_truncated = LandingStep::RecordElement {
            path: "/rss/channel/item".into(),
            crowded: Vec::new(),
            omitted: vec!["/rss/channel/title".into()],
            scan_truncated: true,
        }
        .to_string();
        assert_eq!(
            omitted_truncated,
            "record element: /rss/channel/item (leaves out, from scanned prefix: /rss/channel/title)"
        );
    }

    #[test]
    fn missing_webbed_build_holds_xml_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("empty-home");
        std::fs::create_dir_all(&home).unwrap();
        let xml = dir.path().join("sample.xml");
        std::fs::write(&xml, "<records><record><id>1</id></record></records>").unwrap();
        // Disabling community extensions with an empty home directory simulates
        // an environment where `INSTALL webbed FROM community` cannot succeed
        // (such as a platform with no build, like Intel Macs, or an offline
        // machine without a cached extension).
        let err = land_xml(
            &xml,
            "sample",
            Some(&home),
            false,
            Some(&dir.path().join("webbed.json")),
        )
        .unwrap_err();
        match err {
            LandingError::Held(msg) => {
                assert!(msg.contains("webbed"), "{msg}");
                assert!(msg.contains("XML stays unread"), "{msg}");
            }
            other => panic!("expected Held, got {other:?}"),
        }
    }

    /// A field populated only in rows without a kind gives no kind a second
    /// shape: one kind's struct beside it is not a union.
    #[test]
    fn rows_without_a_kind_own_no_field() {
        let probe = Probe::open().unwrap();
        probe
            .conn
            .execute_batch(
                "CREATE TEMP TABLE probe AS
                 SELECT 'a' AS kind, {'x': NULL::INTEGER, 'y': NULL::INTEGER} AS s FROM range(20)
                 UNION ALL
                 SELECT 'b', {'x': 1, 'y': NULL::INTEGER} FROM range(20)
                 UNION ALL
                 SELECT NULL, {'x': NULL::INTEGER, 'y': 1};",
            )
            .unwrap();
        let kind = "kind".to_string();
        let exprs = ["x", "y"].map(|f| format!("struct_extract(\"s\", '{f}')"));
        assert_eq!(
            probe
                .best_discriminator(&[&kind], &exprs, 41, false)
                .unwrap(),
            None
        );
    }
}
