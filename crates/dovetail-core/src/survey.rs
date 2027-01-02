//! survey orchestration — tie detection, the fallback-ladder rung decision,
//! SQL emission, and Data Package assembly into one outcome per input, plus the
//! human-facing report.
//!
//! This module is the home of three behaviours:
//! - **Rung reporting:** every input reports the chosen rung and why.
//! - **Detection-quality gate:** an under-confident detection routes to
//!   suggest-and-confirm instead of emit-and-trust.
//! - **Duplicate-column policy:** duplicates are surfaced with the
//!   explicit policy applied, never dropped silently.
//!
//! A JSON, NDJSON, GeoJSON, Parquet or XML file goes to [`crate::landing`]
//! first: one with a nested column or an envelope (and any GeoJSON or XML
//! file) is landed through DuckDB, and the rest fall through to the detector
//! unchanged.

use std::path::{Path, PathBuf};

use crate::datapackage::{assemble, assemble_landed, DataPackage, DataPackageError};
use crate::detect::{Detector, SampledInput};
use crate::emit::{emit_sql, DuplicatePolicy};
use crate::landing::{land, lands_extension, Landing, LandingError, LandingStep};
use crate::nominations::Nominations;
use crate::structure::{Column, Detection, Format, Structure};

#[derive(Debug, thiserror::Error)]
pub enum SurveyError {
    #[error(transparent)]
    Sample(#[from] crate::detect::SampleError),
    #[error(transparent)]
    DataPackage(#[from] DataPackageError),
}

/// The emitted-output rung. The survey MVP only reaches the SQL rung; the
/// arcform `.yaml` rung arrives with jaq escalation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rung {
    Sql,
}

impl Rung {
    fn label(self) -> &'static str {
        match self {
            Rung::Sql => "sql",
        }
    }
}

/// Per-input confidence floor for the detection-quality gate. A detection below
/// this routes to suggest-and-confirm. The corpus-level ≥90% bar is asserted
/// separately by the eval.
pub const DETECTION_CONFIDENCE_FLOOR: f32 = 0.5;

/// What survey decided for one input.
#[derive(Debug, Clone)]
pub enum Outcome {
    /// Confident detection: an emitted load and descriptor.
    Emitted {
        rung: Rung,
        sql: String,
        descriptor: DataPackage,
    },
    /// Under-confident detection: survey proposes rather than emits, and asks
    /// the analyst to confirm (the kill-condition pivot).
    SuggestConfirm { reason: String },
}

/// The full result of surveying one file.
#[derive(Debug, Clone)]
pub struct SurveyReport {
    pub source: PathBuf,
    pub detection: Detection,
    pub policy: DuplicatePolicy,
    pub outcome: Outcome,
    /// How the file was landed through DuckDB, when it was.
    pub landing: Option<Landing>,
    /// Steps taken before landing failed (for example, downloading and loading
    /// `webbed` before DuckDB rejected a malformed XML file). Empty when
    /// `landing` is `Some` or no landing steps ran.
    pub failed_landing_steps: Vec<LandingStep>,
    /// Warnings raised while surveying (from either a succeeded or failed
    /// landing, such as `webbed` changing version or hash).
    pub warnings: Vec<String>,
    /// Why the landing probe could not read a file the detector then surveyed
    /// on its own, when it could not.
    pub probe_error: Option<String>,
}

/// What the landing step made of a file.
enum Landed {
    /// Landed, held, or refused: this is the report.
    Report(Box<SurveyReport>),
    /// Left to the detector, with the probe's error when it could not read
    /// the file.
    Detector(Option<String>),
}

/// Survey one file: detect, gate on confidence, then emit + assemble (or route
/// to suggest-and-confirm). `created` is injected for descriptor provenance.
/// `nominations`, when given, is consulted by `assemble` for this file's
/// declared columns.
pub fn survey_file(
    path: &Path,
    detector: &dyn Detector,
    policy: DuplicatePolicy,
    created: Option<String>,
    nominations: Option<&Nominations>,
) -> Result<SurveyReport, SurveyError> {
    let name = resource_name(path);
    let mut probe_error = None;
    // A missing file falls through to the detector's read, which reports it.
    if lands_extension(path) && path.is_file() {
        match survey_landed(path, &name, detector, policy, created.clone(), nominations)? {
            Landed::Report(report) => return Ok(*report),
            Landed::Detector(error) => probe_error = error,
        }
    }

    let input = SampledInput::from_path(path)?;
    let detection = detector.detect(&input);

    let outcome = if detection.confidence < DETECTION_CONFIDENCE_FLOOR
        || detection.columns.is_empty()
    {
        Outcome::SuggestConfirm {
            reason: format!(
                "detection confidence {:.0}% below the {:.0}% floor — proposing a recipe for you to confirm rather than emitting blind",
                detection.confidence * 100.0,
                DETECTION_CONFIDENCE_FLOOR * 100.0,
            ),
        }
    } else {
        let source = path.to_string_lossy();
        let sql = emit_sql(&detection, &source, &name, policy);
        let descriptor = assemble(
            &detection,
            path,
            &name,
            Some(&format!("{name}.sql")),
            created,
            nominations,
        )?;
        Outcome::Emitted {
            rung: Rung::Sql,
            sql,
            descriptor,
        }
    };

    Ok(SurveyReport {
        source: path.to_path_buf(),
        detection,
        policy,
        outcome,
        landing: None,
        failed_landing_steps: Vec::new(),
        warnings: Vec::new(),
        probe_error,
    })
}

/// Land `path` through DuckDB when [`land`] takes it. `None` leaves the file to
/// the detector: a flat file, or a JSON or Parquet file DuckDB could not read,
/// which the detector then reports on as it always has. A GeoJSON or XML file
/// DuckDB could not read, or XML where `webbed` has no build, routes to
/// suggest-and-confirm with the reason.
///
/// A landed file's scalar columns are typed as the detector types them: a
/// column the detector saw at the top level of the file and typed keeps the
/// detector's semantic type, and any other (an envelope's rows, a GeoJSON
/// feature's properties, an XML column, a Parquet column, which the detector
/// does not sample, or a column the detector saw but could not type) is typed
/// by [`Detector::type_values`] over the values the probe read.
fn survey_landed(
    path: &Path,
    name: &str,
    detector: &dyn Detector,
    policy: DuplicatePolicy,
    created: Option<String>,
    nominations: Option<&Nominations>,
) -> Result<Landed, SurveyError> {
    let format = path
        .extension()
        .and_then(|e| e.to_str())
        .and_then(Format::from_extension)
        .unwrap_or(Format::Json);
    let held = |reason: String, failed_landing_steps: Vec<LandingStep>, warnings: Vec<String>| {
        SurveyReport {
            source: path.to_path_buf(),
            detection: Detection {
                format,
                structure: Structure::SingleObject,
                columns: Vec::new(),
                confidence: 0.0,
                duplicate_columns: Vec::new(),
            },
            policy,
            outcome: Outcome::SuggestConfirm { reason },
            landing: None,
            failed_landing_steps,
            warnings,
            probe_error: None,
        }
    };
    let landing = match land(path, name) {
        Ok(Some(landing)) => landing,
        Ok(None) => return Ok(Landed::Detector(None)),
        Err(LandingError::Held(reason)) => {
            return Ok(Landed::Report(Box::new(held(
                reason,
                Vec::new(),
                Vec::new(),
            ))))
        }
        Err(LandingError::DuckdbWithContext {
            error,
            steps,
            warnings,
        }) if format == Format::Xml => {
            return Ok(Landed::Report(Box::new(held(
                format!("DuckDB could not read it as XML: {error}"),
                steps,
                warnings,
            ))))
        }
        Err(LandingError::DuckdbWithContext { error, .. }) => {
            return Ok(Landed::Detector(Some(error.to_string())))
        }
        Err(LandingError::Duckdb(e)) if format == Format::GeoJson => {
            return Ok(Landed::Report(Box::new(held(
                format!("DuckDB could not read it as GeoJSON: {e}"),
                Vec::new(),
                Vec::new(),
            ))))
        }
        Err(LandingError::Duckdb(e)) if format == Format::Xml => {
            return Ok(Landed::Report(Box::new(held(
                format!("DuckDB could not read it as XML: {e}"),
                Vec::new(),
                Vec::new(),
            ))))
        }
        Err(LandingError::Duckdb(e)) => return Ok(Landed::Detector(Some(e.to_string()))),
    };

    let unwrapped = landing
        .steps
        .iter()
        .any(|s| matches!(s, crate::landing::LandingStep::Unwrapped { .. }));
    // A feature collection lands its features whatever the file is named, so
    // the landing step, not the extension, says what the rows are.
    let features = landing
        .steps
        .contains(&crate::landing::LandingStep::GeoJsonFeatures);
    let structure = match format {
        _ if features => Structure::FlatTable,
        Format::Json if unwrapped => Structure::RecordsArray,
        Format::Json if crate::landing::first_byte(path) == Some(b'[') => Structure::RecordsArray,
        Format::Json => Structure::SingleObject,
        _ => Structure::FlatTable,
    };

    // The detector's own types for the columns it saw at the file's top
    // level, when that level is the rows.
    let seen: Vec<Column> =
        if unwrapped || features || matches!(format, Format::GeoJson | Format::Xml) {
            Vec::new()
        } else {
            detector.detect(&SampledInput::from_path(path)?).columns
        };
    let typed: Vec<(Column, String)> = landing
        .columns
        .iter()
        .map(|(n, ty)| {
            let sampled = landing.samples.iter().find(|(s, _)| s == n);
            let semantic_type = match (seen.iter().find(|c| c.name == *n), sampled) {
                // Only a scalar column is typed; a nested one has no sample.
                (_, None) => None,
                (Some(c), Some((_, values))) => c
                    .semantic_type
                    .clone()
                    .or_else(|| detector.type_values(n, values)),
                (None, Some((_, values))) => detector.type_values(n, values),
            };
            (
                Column {
                    name: n.clone(),
                    semantic_type,
                },
                ty.clone(),
            )
        })
        .collect();
    let detection = Detection {
        format,
        structure,
        columns: typed.iter().map(|(c, _)| c.clone()).collect(),
        confidence: 1.0,
        duplicate_columns: Vec::new(),
    };
    let descriptor = assemble_landed(
        format,
        &typed,
        path,
        name,
        Some(&format!("{name}.sql")),
        created,
        nominations,
    )?;
    let warnings = landing.warnings.clone();
    Ok(Landed::Report(Box::new(SurveyReport {
        source: path.to_path_buf(),
        detection,
        policy,
        outcome: Outcome::Emitted {
            rung: Rung::Sql,
            sql: landing.sql.clone(),
            descriptor,
        },
        landing: Some(landing),
        failed_landing_steps: Vec::new(),
        warnings,
        probe_error: None,
    })))
}

impl SurveyReport {
    /// The human-facing report line(s): the chosen rung and why, any duplicate
    /// columns and the policy applied, or the suggest-and-confirm reason.
    pub fn render(&self) -> String {
        let mut s = String::new();
        let src = self.source.display();
        match (&self.outcome, &self.landing) {
            (Outcome::Emitted { rung, .. }, Some(landing)) => {
                let what = if self.detection.format == Format::Xml {
                    "XML".to_string()
                } else {
                    format!("nested or wrapped {:?}", self.detection.format)
                };
                s.push_str(&format!(
                    "{src}: rung={}; {what}, read by DuckDB first and landed as {} columns\n",
                    rung.label(),
                    landing.columns.len(),
                ));
                for step in &landing.steps {
                    s.push_str(&format!("  step: {step}\n"));
                }
                for note in landing.notes() {
                    s.push_str(&format!("  note: {note}\n"));
                }
                for warning in &self.warnings {
                    s.push_str(&format!("  warning: {warning}\n"));
                }
            }
            (Outcome::Emitted { rung, .. }, None) => {
                s.push_str(&format!(
                    "{src}: rung={} — {:?} {:?} detected at {:.0}% confidence; loadable by DuckDB natively\n",
                    rung.label(),
                    self.detection.format,
                    self.detection.structure,
                    self.detection.confidence * 100.0,
                ));
                if !self.detection.duplicate_columns.is_empty() {
                    s.push_str(&format!(
                        "  duplicate columns {:?} → policy {:?} (no data dropped)\n",
                        self.detection.duplicate_columns, self.policy,
                    ));
                }
            }
            (Outcome::SuggestConfirm { reason }, _) => {
                s.push_str(&format!("{src}: suggest-and-confirm — {reason}\n"));
                for step in &self.failed_landing_steps {
                    s.push_str(&format!("  step: {step}\n"));
                }
                for warning in &self.warnings {
                    s.push_str(&format!("  warning: {warning}\n"));
                }
            }
        }
        if let Some(error) = &self.probe_error {
            s.push_str(&format!(
                "  landing: DuckDB's probe could not read it ({}); surveyed by the detector alone\n",
                error.replace('\n', " ")
            ));
        }
        s
    }
}

/// Resource/table name from a file stem, sanitised to a SQL-safe identifier.
fn resource_name(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("resource");
    let cleaned: String = stem
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if cleaned
        .chars()
        .next()
        .map(|c| c.is_ascii_digit())
        .unwrap_or(true)
    {
        format!("t_{cleaned}")
    } else {
        cleaned
    }
}
