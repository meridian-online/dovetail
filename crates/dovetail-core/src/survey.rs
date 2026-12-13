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
//! A JSON, NDJSON, GeoJSON or Parquet file goes to [`crate::landing`] first:
//! one with a nested column or an envelope is landed through DuckDB, and the
//! rest fall through to the detector unchanged. XML is held.

use std::path::{Path, PathBuf};

use crate::datapackage::{assemble, assemble_landed, DataPackage, DataPackageError};
use crate::detect::{Detector, SampledInput};
use crate::emit::{emit_sql, DuplicatePolicy};
use crate::landing::{land, lands_extension, Landing, LandingError};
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
    // A missing file falls through to the detector's read, which reports it.
    if lands_extension(path) && path.is_file() {
        if let Some(report) = survey_landed(path, &name, policy, created.clone(), nominations)? {
            return Ok(report);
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
    })
}

/// Land `path` through DuckDB when [`land`] takes it. `None` leaves the file to
/// the detector: a flat file, or a JSON or Parquet file DuckDB could not read,
/// which the detector then reports on as it always has. A GeoJSON file DuckDB
/// could not read, and XML, route to suggest-and-confirm with the reason.
fn survey_landed(
    path: &Path,
    name: &str,
    policy: DuplicatePolicy,
    created: Option<String>,
    nominations: Option<&Nominations>,
) -> Result<Option<SurveyReport>, SurveyError> {
    let format = path
        .extension()
        .and_then(|e| e.to_str())
        .and_then(Format::from_extension)
        .unwrap_or(Format::Json);
    let held = |reason: String| SurveyReport {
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
    };
    let landing = match land(path, name) {
        Ok(Some(landing)) => landing,
        Ok(None) => return Ok(None),
        Err(LandingError::Held(reason)) => return Ok(Some(held(reason))),
        Err(LandingError::Duckdb(e)) if format == Format::GeoJson => {
            return Ok(Some(held(format!(
                "DuckDB could not read it as GeoJSON: {e}"
            ))))
        }
        Err(LandingError::Duckdb(_)) => return Ok(None),
    };

    let unwrapped = landing
        .steps
        .iter()
        .any(|s| matches!(s, crate::landing::LandingStep::Unwrapped { .. }));
    let structure = match format {
        Format::Json if unwrapped => Structure::RecordsArray,
        Format::Json if first_is_array(path) => Structure::RecordsArray,
        Format::Json => Structure::SingleObject,
        _ => Structure::FlatTable,
    };
    let detection = Detection {
        format,
        structure,
        columns: landing
            .columns
            .iter()
            .map(|(n, _)| Column::untyped(n.clone()))
            .collect(),
        confidence: 1.0,
        duplicate_columns: Vec::new(),
    };
    let descriptor = assemble_landed(
        format,
        &landing.columns,
        path,
        name,
        Some(&format!("{name}.sql")),
        created,
        nominations,
    )?;
    Ok(Some(SurveyReport {
        source: path.to_path_buf(),
        detection,
        policy,
        outcome: Outcome::Emitted {
            rung: Rung::Sql,
            sql: landing.sql.clone(),
            descriptor,
        },
        landing: Some(landing),
    }))
}

fn first_is_array(path: &Path) -> bool {
    SampledInput::from_path(path)
        .map(|i| {
            i.head_str()
                .trim_start()
                .trim_start_matches('\u{feff}')
                .starts_with('[')
        })
        .unwrap_or(false)
}

impl SurveyReport {
    /// The human-facing report line(s): the chosen rung and why, any duplicate
    /// columns and the policy applied, or the suggest-and-confirm reason.
    pub fn render(&self) -> String {
        let mut s = String::new();
        let src = self.source.display();
        match (&self.outcome, &self.landing) {
            (Outcome::Emitted { rung, .. }, Some(landing)) => {
                s.push_str(&format!(
                    "{src}: rung={}; nested or wrapped {:?}, read by DuckDB first and landed as {} columns\n",
                    rung.label(),
                    self.detection.format,
                    landing.columns.len(),
                ));
                for step in &landing.steps {
                    s.push_str(&format!("  step: {step}\n"));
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
            }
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
