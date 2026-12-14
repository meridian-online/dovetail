//! enrich — read one or more DuckLake catalogues' `meta.descriptors` and
//! `meta.fields` tables to suggest reference tables that enrich a database's
//! columns.
//!
//! Every DuckLake catalogue arc publishes holds two metadata tables in its
//! reserved `meta` schema:
//!
//! - `meta.descriptors(table_name VARCHAR, descriptor JSON)` — one row per
//!   published table, its whole Frictionless `datapackage.json`.
//! - `meta.fields(table_name VARCHAR, column_name VARCHAR, ordinal INTEGER,
//!   type VARCHAR, finetype_label VARCHAR, description VARCHAR,
//!   constraints JSON, is_key BOOLEAN)` — one row per column.
//!
//! Enriching works in three stages, all read-only inside DuckDB:
//!
//! 1. **Type the source columns** via [`Session`] (FineType's DuckDB extension
//!    when available, packages when supplied, or the model-free floor).
//! 2. **Narrow candidates from `meta.fields` alone** (zero lake data reads):
//!    find key columns (`is_key = true`) across the attached lakes whose type
//!    family is compatible and whose `finetype_label` or `constraints`
//!    (`pattern`, `enum`, `minLength`, `maxLength`) fit a deterministic sample
//!    of the source column's distinct non-null values.
//! 3. **Confirm each candidate by sampled semi-join** against the lake table's
//!    key column (casting only the small local probe, never the lake column, so
//!    Parquet row-group statistics still prune over remote storage) and attach
//!    the table's title, description, homepage and enrichment columns from
//!    `meta.descriptors` and `meta.fields`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use duckdb::Connection;
use serde::Serialize;
use serde_json::Value;

use crate::evidence::{
    list_columns, measure_columns, ColumnEvidence, EvidenceError, ListedColumn, Session,
    SESSION_PREFIX,
};
use crate::finetype_ext::TypingRequest;
use crate::relate::{quote, type_family};
use crate::sql_tables::typing_name;

/// Default maximum number of distinct non-null values sampled per source column
/// for local constraint checks and the remote semi-join probe.
pub const DEFAULT_SAMPLE_SIZE: usize = 200;

/// Default minimum fraction of sampled distinct values that must appear in the
/// lake key for a suggestion to be emitted.
pub const DEFAULT_MIN_OVERLAP: f64 = 0.5;

/// Overlap threshold for a sole-key match with at least two matched distinct
/// values to be marked [`EnrichStatus::Confirmed`].
pub const CONFIRMED_OVERLAP: f64 = 0.8;

/// Catalog names reserved by DuckDB or dovetail's [`Session`] that a lake alias
/// must not collide with.
const RESERVED_ALIASES: &[&str] = &["src", "memory", "temp", "full", "system"];

/// FineType label prefixes that are generic representations rather than a
/// specific domain code (e.g., `representation.identifier.numeric_code`). A
/// column carrying one of these can still match a domain-specific lake key
/// through `constraints.pattern` or `constraints.enum`, and vice versa.
const GENERIC_LABEL_PREFIXES: &[&str] = &[
    "representation.identifier.",
    "representation.numeric.",
    "representation.text.",
];

#[derive(Debug, thiserror::Error)]
pub enum EnrichError {
    #[error("DuckDB: {0}")]
    Duckdb(#[from] duckdb::Error),
    #[error("{0}")]
    Evidence(#[from] EvidenceError),
    #[error("{0}")]
    Invalid(String),
    #[error("lake {lake}: {message}")]
    Lake { lake: String, message: String },
}

/// One lake catalogue to attach read-only during enrichment discovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LakeSpec {
    /// Optional caller-supplied catalog alias. Derived from [`Self::source`]
    /// when `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    /// File path, `http(s)://` URL, or `ducklake:<path-or-url>`.
    pub source: String,
}

impl LakeSpec {
    /// Parse `[alias=]path-or-url`. Only splits on `=` when it precedes any `/`
    /// or `:`, so URLs carrying query strings are never misread as aliases.
    pub fn parse(raw: &str) -> Result<Self, EnrichError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(EnrichError::Invalid("lake path cannot be empty".into()));
        }
        let split_at = trimmed.find('=').filter(|&eq| {
            let prefix = &trimmed[..eq];
            !prefix.contains('/') && !prefix.contains(':') && !prefix.contains('\\')
        });
        let (alias, source) = match split_at {
            Some(eq) => {
                let a = trimmed[..eq].trim();
                let s = trimmed[eq + 1..].trim();
                if a.is_empty() {
                    return Err(EnrichError::Invalid(format!(
                        "lake specification {raw:?} has an empty alias before `=`"
                    )));
                }
                if s.is_empty() {
                    return Err(EnrichError::Invalid(format!(
                        "lake specification {raw:?} has no catalogue path or URL after `=`"
                    )));
                }
                validate_alias(a)?;
                (Some(a.to_string()), s.to_string())
            }
            None => (None, trimmed.to_string()),
        };
        Ok(Self { alias, source })
    }

    /// The raw local path if this lake refers to a local file rather than an
    /// `http(s)://` URL. Strips a leading `ducklake:` prefix if present.
    pub fn local_path(&self) -> Option<&Path> {
        let target = self
            .source
            .strip_prefix("ducklake:")
            .unwrap_or(&self.source);
        if is_http_url(target) {
            None
        } else {
            Some(Path::new(target))
        }
    }
}

/// Controls which source columns are checked and how the sampled semi-join runs.
#[derive(Debug, Clone, PartialEq)]
pub struct EnrichOptions {
    /// Restrict discovery to this source table in `src.main`, when set.
    pub table: Option<String>,
    /// Restrict discovery to this source column name, when set.
    pub column: Option<String>,
    /// Maximum distinct non-null values sampled per source column.
    pub sample_size: usize,
    /// Minimum overlap in `(0.0, 1.0]` to include a suggestion.
    pub min_overlap: f64,
}

impl Default for EnrichOptions {
    fn default() -> Self {
        Self {
            table: None,
            column: None,
            sample_size: DEFAULT_SAMPLE_SIZE,
            min_overlap: DEFAULT_MIN_OVERLAP,
        }
    }
}

/// Subset of Frictionless Table Schema field `constraints` used for local
/// candidate filtering before probing a lake's data files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FieldConstraints {
    pub pattern: Option<String>,
    pub min_length: Option<usize>,
    pub max_length: Option<usize>,
    pub enum_values: Option<Vec<String>>,
}

impl FieldConstraints {
    /// Parse the JSON object stored in `meta.fields.constraints`.
    pub fn from_json(value: &Value) -> Self {
        let Some(obj) = value.as_object() else {
            return Self::default();
        };
        let pattern = obj
            .get("pattern")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let min_length = obj
            .get("minLength")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok());
        let max_length = obj
            .get("maxLength")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok());
        let enum_values = obj
            .get("enum")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(json_scalar_to_string)
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty());
        Self {
            pattern,
            min_length,
            max_length,
            enum_values,
        }
    }

    /// True when the constraint carries a `pattern` or non-empty `enum` that
    /// can selectively identify values without a FineType label match.
    pub fn has_restrictive_constraint(&self) -> bool {
        self.pattern.is_some() || self.enum_values.as_ref().is_some_and(|v| !v.is_empty())
    }

    /// True when any value-level constraint (`pattern`, `enum`, `minLength`,
    /// `maxLength`) is present.
    pub fn has_any_constraint(&self) -> bool {
        self.has_restrictive_constraint() || self.min_length.is_some() || self.max_length.is_some()
    }
}

/// One column described by a lake's `meta.fields`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LakeField {
    pub column_name: String,
    pub ordinal: i32,
    pub field_type: String,
    pub finetype_label: Option<String>,
    pub description: Option<String>,
    pub constraints: FieldConstraints,
    pub is_key: bool,
}

/// One published table in an attached lake, assembled from `meta.descriptors`
/// and `meta.fields`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LakeTable {
    pub lake_alias: String,
    pub lake_source: String,
    pub table_name: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub homepage: Option<String>,
    pub key_columns: Vec<String>,
    pub fields: Vec<LakeField>,
}

impl LakeTable {
    /// Whether `column` is the sole primary key of this table (no composite
    /// fan-out on a join).
    pub fn is_sole_key(&self, column: &str) -> bool {
        self.key_columns.len() == 1 && self.key_columns[0] == column
    }

    /// The non-key columns joining on `key_column` would bring in, in ordinal
    /// order.
    pub fn enrichment_columns(&self, key_column: &str) -> Vec<String> {
        self.fields
            .iter()
            .filter(|f| f.column_name != key_column)
            .map(|f| f.column_name.clone())
            .collect()
    }
}

/// How metadata from `meta.fields` nominated a lake key as a candidate before
/// the sampled semi-join ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchBasis {
    LabelAndConstraint,
    Label,
    Constraint,
}

impl MatchBasis {
    pub fn as_str(self) -> &'static str {
        match self {
            MatchBasis::LabelAndConstraint => "label_and_constraint",
            MatchBasis::Label => "label",
            MatchBasis::Constraint => "constraint",
        }
    }
}

/// Verdict for a lake enrichment suggestion after the sampled semi-join.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EnrichStatus {
    /// High overlap (`>= 0.80`) on a sole primary key with at least two
    /// distinct matched values.
    Confirmed,
    /// Overlap clears the threshold, but either partial (`< 0.80`), composite
    /// key (potential row fan-out), or a single distinct value.
    Suggested,
}

impl EnrichStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            EnrichStatus::Confirmed => "confirmed",
            EnrichStatus::Suggested => "suggested",
        }
    }
}

/// One suggested reference-table enrichment for a source column.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EnrichSuggestion {
    pub source_table: String,
    pub source_column: String,
    pub source_finetype: Option<String>,
    pub source_distinct: i64,
    pub lake_alias: String,
    pub lake_source: String,
    pub target_table: String,
    pub target_column: String,
    pub target_finetype: Option<String>,
    pub target_description: Option<String>,
    pub table_title: Option<String>,
    pub table_description: Option<String>,
    pub table_homepage: Option<String>,
    pub sole_key: bool,
    pub enrichment_columns: Vec<String>,
    pub match_basis: MatchBasis,
    pub constraint_fit: Option<f64>,
    pub sample_distinct: usize,
    pub matched_distinct: usize,
    pub overlap: f64,
    pub status: EnrichStatus,
    pub join_sql: String,
    pub reason: String,
}

/// Complete outcome of one enrichment discovery run.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EnrichRun {
    pub typing: String,
    pub lakes_attached: usize,
    pub tables_indexed: usize,
    pub key_columns_indexed: usize,
    pub candidates_checked: usize,
    pub suggestions: Vec<EnrichSuggestion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Attach `db` read-only with `typing`, then run [`enrich_session`] across
/// `lakes`. The session keeps DuckDB's extension autoinstall and autoload
/// defaults ([`Session::attach_for_lakes`]), so a lake that needs an
/// extension loaded on demand still attaches.
pub fn enrich_path(
    db: &Path,
    lakes: &[LakeSpec],
    options: &EnrichOptions,
    typing: TypingRequest,
) -> Result<EnrichRun, EnrichError> {
    let session = Session::attach_for_lakes(db, typing)?;
    enrich_session(&session, lakes, options)
}

/// Discover reference-table enrichments for `session`'s `src` tables across
/// `lakes`, leaving `session` detached from the lakes when done.
pub fn enrich_session(
    session: &Session,
    lakes: &[LakeSpec],
    options: &EnrichOptions,
) -> Result<EnrichRun, EnrichError> {
    validate_options(lakes, options)?;

    // 1. List and filter source columns before typing so single-column queries
    //    do not profile unrelated tables.
    let all_columns = list_columns(session.conn(), "src")?;
    let selected = select_source_columns(&all_columns, options)?;
    let source_evidence = measure_columns(session, &selected)?;

    // 2. Attach each lake read-only and read meta.descriptors + meta.fields.
    let resolved = resolve_aliases(lakes)?;
    let attached = AttachedLakes::attach(session.conn(), &resolved)?;

    let mut tables = Vec::new();
    for (alias, source) in &resolved {
        let display_source = redact_source(source);
        let mut lake_tables = read_lake_metadata(session.conn(), alias, &display_source)?;
        tables.append(&mut lake_tables);
    }

    let tables_indexed = tables.len();
    let key_columns_indexed: usize = tables
        .iter()
        .map(|t| t.fields.iter().filter(|f| f.is_key).count())
        .sum();

    // 3. For each non-empty source column, sample distinct values once, filter
    //    lake keys by metadata + local constraints, then confirm by semi-join.
    let mut candidates_checked = 0usize;
    let mut suggestions = Vec::new();
    let mut warnings: BTreeSet<String> = BTreeSet::new();
    let mut lake_col_types: BTreeMap<(String, String, String), String> = BTreeMap::new();

    for col in &source_evidence {
        if col.non_null <= 0 || col.distinct <= 0 {
            continue;
        }
        // Only sample if at least one lake key has a compatible type and could
        // possibly match on label or constraints.
        let plausible_keys: Vec<(&LakeTable, &LakeField)> = tables
            .iter()
            .flat_map(|t| t.fields.iter().filter(|f| f.is_key).map(move |f| (t, f)))
            .filter(|(_, k)| {
                types_compatible(&col.duckdb_type, &k.field_type)
                    && metadata_compatible(col.label.as_deref(), k)
            })
            .collect();

        if plausible_keys.is_empty() {
            continue;
        }

        let sample =
            sample_distinct_values(session.conn(), &col.table, &col.column, options.sample_size)?;
        if sample.is_empty() {
            continue;
        }

        for (table, key_field) in plausible_keys {
            let Some((match_basis, constraint_fit)) = evaluate_candidate(
                session.conn(),
                col,
                table,
                key_field,
                &sample,
                options.min_overlap,
                &mut warnings,
            )?
            else {
                continue;
            };

            let target_sql_type = lookup_lake_column_type(
                session.conn(),
                &mut lake_col_types,
                &table.lake_alias,
                &table.table_name,
                &key_field.column_name,
            )?;

            candidates_checked += 1;
            let matched = sampled_semi_join(
                session.conn(),
                &table.lake_alias,
                &table.table_name,
                &key_field.column_name,
                &target_sql_type,
                &sample,
            )?;

            let sample_distinct = sample.len();
            let overlap = matched as f64 / sample_distinct as f64;
            if matched == 0 || overlap < options.min_overlap {
                continue;
            }

            let sole_key = table.is_sole_key(&key_field.column_name);
            let status = if sole_key && overlap >= CONFIRMED_OVERLAP && matched >= 2 {
                EnrichStatus::Confirmed
            } else {
                EnrichStatus::Suggested
            };
            let enrichment_columns = table.enrichment_columns(&key_field.column_name);
            let join_sql = build_join_sql(
                &col.table,
                &col.column,
                &col.duckdb_type,
                table,
                &key_field.column_name,
                &target_sql_type,
                &enrichment_columns,
            );
            let reason = build_reason(
                match_basis,
                col.label.as_deref(),
                key_field.finetype_label.as_deref(),
                sole_key,
                matched,
                sample_distinct,
                overlap,
            );

            suggestions.push(EnrichSuggestion {
                source_table: col.table.clone(),
                source_column: col.column.clone(),
                source_finetype: col.label.clone(),
                source_distinct: col.distinct,
                lake_alias: table.lake_alias.clone(),
                lake_source: table.lake_source.clone(),
                target_table: table.table_name.clone(),
                target_column: key_field.column_name.clone(),
                target_finetype: key_field.finetype_label.clone(),
                target_description: key_field.description.clone(),
                table_title: table.title.clone(),
                table_description: table.description.clone(),
                table_homepage: table.homepage.clone(),
                sole_key,
                enrichment_columns,
                match_basis,
                constraint_fit,
                sample_distinct,
                matched_distinct: matched,
                overlap,
                status,
                join_sql,
                reason,
            });
        }
    }

    drop(attached);

    sort_suggestions(&mut suggestions);

    Ok(EnrichRun {
        typing: typing_name(&session.typing),
        lakes_attached: resolved.len(),
        tables_indexed,
        key_columns_indexed,
        candidates_checked,
        suggestions,
        warnings: warnings.into_iter().collect(),
    })
}

/// Read `meta.descriptors` and `meta.fields` from an already-attached lake
/// catalogue named `alias`. Fails closed if either table is missing or
/// unreadable.
pub fn read_lake_metadata(
    conn: &Connection,
    alias: &str,
    source: &str,
) -> Result<Vec<LakeTable>, EnrichError> {
    for required in ["descriptors", "fields"] {
        let present: bool = conn
            .query_row(
                "SELECT count(*) > 0 FROM duckdb_tables() \
                 WHERE database_name = ? AND schema_name = 'meta' AND table_name = ?",
                [alias, required],
                |r| r.get(0),
            )
            .map_err(|e| EnrichError::Lake {
                lake: source.to_string(),
                message: format!("inspecting meta.{required}: {e}"),
            })?;
        if !present {
            return Err(EnrichError::Lake {
                lake: source.to_string(),
                message: format!("catalogue has no meta.{required} table"),
            });
        }
    }

    // Read meta.descriptors into a deterministic map by table_name.
    let mut descriptors: BTreeMap<String, DescriptorSummary> = BTreeMap::new();
    {
        let sql = format!(
            "SELECT table_name, descriptor::VARCHAR FROM {}.meta.descriptors ORDER BY table_name",
            quote(alias)
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| EnrichError::Lake {
            lake: source.to_string(),
            message: format!("reading meta.descriptors: {e}"),
        })?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| EnrichError::Lake {
                lake: source.to_string(),
                message: format!("reading meta.descriptors: {e}"),
            })?;
        for row in rows {
            let (table_name, text) = row.map_err(|e| EnrichError::Lake {
                lake: source.to_string(),
                message: format!("reading meta.descriptors row: {e}"),
            })?;
            let value: Value = serde_json::from_str(&text).map_err(|e| EnrichError::Lake {
                lake: source.to_string(),
                message: format!("meta.descriptors row for '{table_name}' is not valid JSON: {e}"),
            })?;
            descriptors.insert(table_name, DescriptorSummary::from_value(&value));
        }
    }

    // Read meta.fields grouped by table_name in ordinal order.
    let mut fields_by_table: BTreeMap<String, Vec<LakeField>> = BTreeMap::new();
    {
        let sql = format!(
            "SELECT table_name, column_name, ordinal, type, finetype_label, \
             description, constraints::VARCHAR, is_key \
             FROM {}.meta.fields \
             ORDER BY table_name, ordinal, column_name",
            quote(alias)
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| EnrichError::Lake {
            lake: source.to_string(),
            message: format!("reading meta.fields: {e}"),
        })?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i32>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<bool>>(7)?,
                ))
            })
            .map_err(|e| EnrichError::Lake {
                lake: source.to_string(),
                message: format!("reading meta.fields: {e}"),
            })?;
        for row in rows {
            let (
                table_name,
                column_name,
                ordinal,
                field_type,
                finetype_label,
                description,
                constraints_text,
                is_key,
            ) = row.map_err(|e| EnrichError::Lake {
                lake: source.to_string(),
                message: format!("reading meta.fields row: {e}"),
            })?;
            let constraints = match constraints_text {
                Some(ref s) if !s.trim().is_empty() => {
                    let parsed: Value = serde_json::from_str(s).map_err(|e| EnrichError::Lake {
                        lake: source.to_string(),
                        message: format!(
                            "meta.fields constraints for '{table_name}.{column_name}' is not valid JSON: {e}"
                        ),
                    })?;
                    FieldConstraints::from_json(&parsed)
                }
                _ => FieldConstraints::default(),
            };
            fields_by_table
                .entry(table_name)
                .or_default()
                .push(LakeField {
                    column_name,
                    ordinal,
                    field_type,
                    finetype_label: finetype_label.filter(|s| !s.is_empty()),
                    description: description.filter(|s| !s.is_empty()),
                    constraints,
                    is_key: is_key.unwrap_or(false),
                });
        }
    }

    let mut tables = Vec::with_capacity(fields_by_table.len());
    for (table_name, mut fields) in fields_by_table {
        let summary = descriptors.remove(&table_name).unwrap_or_default();
        if !fields.iter().any(|f| f.is_key) && !summary.primary_key.is_empty() {
            for f in &mut fields {
                if summary.primary_key.iter().any(|k| k == &f.column_name) {
                    f.is_key = true;
                }
            }
        }
        let key_columns: Vec<String> = fields
            .iter()
            .filter(|f| f.is_key)
            .map(|f| f.column_name.clone())
            .collect();
        tables.push(LakeTable {
            lake_alias: alias.to_string(),
            lake_source: source.to_string(),
            table_name,
            title: summary.title,
            description: summary.description,
            homepage: summary.homepage,
            key_columns,
            fields,
        });
    }

    Ok(tables)
}

/// Format an [`EnrichRun`] as concise, scannable plain text for the CLI.
pub fn render_summary(run: &EnrichRun) -> String {
    let mut out = String::new();
    for s in &run.suggestions {
        let mark = match s.status {
            EnrichStatus::Confirmed => "CONFIRM",
            EnrichStatus::Suggested => "SUGGEST",
        };
        let target = format!("{}.{}.{}", s.lake_alias, s.target_table, s.target_column);
        let title = s
            .table_title
            .as_deref()
            .map(|t| format!(" - {t}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "{mark}  {}.{} -> {target}{title}\n       {}\n",
            s.source_table, s.source_column, s.reason
        ));
        if !s.enrichment_columns.is_empty() {
            out.push_str(&format!(
                "       adds: {}\n",
                s.enrichment_columns.join(", ")
            ));
        }
        out.push_str(&format!("       sql:  {}\n", s.join_sql));
    }
    out
}

// --- Internal helpers --------------------------------------------------------

#[derive(Default)]
struct DescriptorSummary {
    title: Option<String>,
    description: Option<String>,
    homepage: Option<String>,
    primary_key: Vec<String>,
}

impl DescriptorSummary {
    fn from_value(v: &Value) -> Self {
        let title = v
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let description = v
            .get("description")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let homepage = v
            .get("homepage")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let primary_key = match v.pointer("/resources/0/schema/primaryKey") {
            Some(Value::String(k)) => vec![k.clone()],
            Some(Value::Array(ks)) => ks
                .iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect(),
            _ => Vec::new(),
        };
        Self {
            title,
            description,
            homepage,
            primary_key,
        }
    }
}

fn validate_options(lakes: &[LakeSpec], options: &EnrichOptions) -> Result<(), EnrichError> {
    if lakes.is_empty() {
        return Err(EnrichError::Invalid(
            "at least one --lake catalogue is required".into(),
        ));
    }
    if options.sample_size == 0 {
        return Err(EnrichError::Invalid(
            "--sample must be greater than zero".into(),
        ));
    }
    if !options.min_overlap.is_finite() || options.min_overlap <= 0.0 || options.min_overlap > 1.0 {
        return Err(EnrichError::Invalid(format!(
            "--min-overlap must be in (0, 1], got {}",
            options.min_overlap
        )));
    }
    Ok(())
}

fn select_source_columns(
    all_columns: &[ListedColumn],
    options: &EnrichOptions,
) -> Result<Vec<ListedColumn>, EnrichError> {
    if let Some(table) = options.table.as_deref() {
        if !all_columns.iter().any(|c| c.table == table) {
            return Err(EnrichError::Invalid(format!(
                "table {table:?} was not found in the database"
            )));
        }
    }
    let filtered: Vec<ListedColumn> = all_columns
        .iter()
        .filter(|c| options.table.as_deref().is_none_or(|t| c.table == t))
        .filter(|c| options.column.as_deref().is_none_or(|col| c.column == col))
        .cloned()
        .collect();
    if filtered.is_empty() {
        if let Some(column) = options.column.as_deref() {
            return Err(EnrichError::Invalid(match options.table.as_deref() {
                Some(table) => format!("column {column:?} was not found in table {table:?}"),
                None => format!("column {column:?} was not found in any table of the database"),
            }));
        }
    }
    Ok(filtered)
}

fn validate_alias(alias: &str) -> Result<(), EnrichError> {
    let valid = !alias.is_empty()
        && alias
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && alias
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_');
    if !valid {
        return Err(EnrichError::Invalid(format!(
            "lake alias {alias:?} must start with a letter or `_` and contain only ASCII letters, digits and `_`"
        )));
    }
    if RESERVED_ALIASES
        .iter()
        .any(|r| r.eq_ignore_ascii_case(alias))
    {
        return Err(EnrichError::Invalid(format!(
            "lake alias {alias:?} is reserved; choose a different alias"
        )));
    }
    Ok(())
}

/// Resolve each [`LakeSpec`] to a unique `(alias, source)` pair.
pub(crate) fn resolve_aliases(lakes: &[LakeSpec]) -> Result<Vec<(String, String)>, EnrichError> {
    let mut used: BTreeSet<String> = RESERVED_ALIASES.iter().map(|s| s.to_string()).collect();
    let mut explicit_seen: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::with_capacity(lakes.len());

    // Reserve explicit aliases first so derived aliases never steal one.
    for lake in lakes {
        if let Some(alias) = lake.alias.as_deref() {
            validate_alias(alias)?;
            let key = alias.to_ascii_lowercase();
            if !explicit_seen.insert(key.clone()) {
                return Err(EnrichError::Invalid(format!(
                    "lake alias {alias:?} is used more than once"
                )));
            }
            used.insert(key);
        }
    }

    for lake in lakes {
        let alias = match lake.alias.as_deref() {
            Some(a) => a.to_string(),
            None => {
                let base = derive_alias(&lake.source);
                let mut candidate = base.clone();
                let mut suffix = 2usize;
                while used.contains(&candidate.to_ascii_lowercase()) {
                    candidate = format!("{base}_{suffix}");
                    suffix += 1;
                }
                used.insert(candidate.to_ascii_lowercase());
                candidate
            }
        };
        out.push((alias, lake.source.clone()));
    }
    Ok(out)
}

fn derive_alias(source: &str) -> String {
    let stripped = source.strip_prefix("ducklake:").unwrap_or(source);
    let without_query = stripped.split(['?', '#']).next().unwrap_or(stripped);
    let last = without_query
        .trim_end_matches('/')
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("lake");
    let stem = last
        .strip_suffix(".ducklake")
        .or_else(|| last.strip_suffix(".duckdb"))
        .unwrap_or(last);
    let mut clean: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    while clean.contains("__") {
        clean = clean.replace("__", "_");
    }
    let clean = clean.trim_matches('_').to_string();
    if clean.is_empty() || !clean.bytes().next().unwrap().is_ascii_alphabetic() {
        format!("lake_{clean}").trim_end_matches('_').to_string()
    } else {
        clean
    }
}

/// Remove userinfo, query strings and fragments from an `http(s)://` URL (with
/// or without a `ducklake:` prefix) so credentials or signed tokens never leak
/// into serialized suggestions or error messages.
pub(crate) fn redact_source(source: &str) -> String {
    let (prefix, rest) = match source.strip_prefix("ducklake:") {
        Some(r) => ("ducklake:", r),
        None => ("", source),
    };
    let Some(scheme_end) = rest.find("://") else {
        return source.to_string();
    };
    let scheme = &rest[..scheme_end + 3];
    if !scheme.eq_ignore_ascii_case("http://") && !scheme.eq_ignore_ascii_case("https://") {
        return source.to_string();
    }
    let after_scheme = &rest[scheme_end + 3..];
    let without_query = after_scheme
        .split(['?', '#'])
        .next()
        .unwrap_or(after_scheme);
    let authority_end = without_query.find('/').unwrap_or(without_query.len());
    let authority = &without_query[..authority_end];
    let path = &without_query[authority_end..];
    let clean_authority = match authority.rfind('@') {
        Some(at) => &authority[at + 1..],
        None => authority,
    };
    format!("{prefix}{scheme}{clean_authority}{path}")
}

fn is_http_url(s: &str) -> bool {
    s.starts_with("https://") || s.starts_with("http://")
}

/// How `source` should be attached in DuckDB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AttachPlan {
    pub attach_spec: String,
    pub needs_ducklake: bool,
    pub needs_httpfs: bool,
    pub local_file: Option<String>,
}

pub(crate) fn plan_attach(source: &str) -> AttachPlan {
    if let Some(rest) = source.strip_prefix("ducklake:") {
        let http = is_http_url(rest);
        AttachPlan {
            attach_spec: format!("ducklake:{rest}"),
            needs_ducklake: true,
            needs_httpfs: http,
            local_file: (!http).then(|| rest.to_string()),
        }
    } else if is_http_url(source) {
        AttachPlan {
            attach_spec: format!("ducklake:{source}"),
            needs_ducklake: true,
            needs_httpfs: true,
            local_file: None,
        }
    } else if source.ends_with(".ducklake") {
        AttachPlan {
            attach_spec: format!("ducklake:{source}"),
            needs_ducklake: true,
            needs_httpfs: false,
            local_file: Some(source.to_string()),
        }
    } else {
        AttachPlan {
            attach_spec: source.to_string(),
            needs_ducklake: false,
            needs_httpfs: false,
            local_file: Some(source.to_string()),
        }
    }
}

struct AttachedLakes<'a> {
    conn: &'a Connection,
    aliases: Vec<String>,
}

impl<'a> AttachedLakes<'a> {
    fn attach(conn: &'a Connection, lakes: &[(String, String)]) -> Result<Self, EnrichError> {
        let mut guard = Self {
            conn,
            aliases: Vec::with_capacity(lakes.len()),
        };
        let mut loaded_ducklake = false;
        let mut loaded_httpfs = false;

        for (alias, source) in lakes {
            let plan = plan_attach(source);
            let display_source = redact_source(source);
            if let Some(local) = plan.local_file.as_deref() {
                if !Path::new(local).is_file() {
                    return Err(EnrichError::Lake {
                        lake: display_source,
                        message: format!("catalogue file {local} does not exist"),
                    });
                }
            }
            if plan.needs_ducklake && !loaded_ducklake {
                load_extension(conn, "ducklake", &display_source)?;
                loaded_ducklake = true;
            }
            if plan.needs_httpfs && !loaded_httpfs {
                load_extension(conn, "httpfs", &display_source)?;
                loaded_httpfs = true;
            }
            let sql = format!(
                "ATTACH {} AS {} (READ_ONLY)",
                sql_string_literal(&plan.attach_spec),
                quote(alias)
            );
            conn.execute_batch(&sql).map_err(|e| EnrichError::Lake {
                lake: display_source.clone(),
                message: format!(
                    "attaching catalogue: {}",
                    e.to_string().replace(source, &display_source)
                ),
            })?;
            guard.aliases.push(alias.clone());
        }
        Ok(guard)
    }
}

impl Drop for AttachedLakes<'_> {
    fn drop(&mut self) {
        for alias in self.aliases.iter().rev() {
            let _ = self
                .conn
                .execute_batch(&format!("DETACH IF EXISTS {}", quote(alias)));
        }
    }
}

/// Try `LOAD <ext>` first so offline runs with a pre-installed extension do not
/// touch the network, falling back to `INSTALL <ext>; LOAD <ext>;`.
fn load_extension(conn: &Connection, ext: &str, lake: &str) -> Result<(), EnrichError> {
    if conn.execute_batch(&format!("LOAD {ext};")).is_ok() {
        return Ok(());
    }
    conn.execute_batch(&format!("INSTALL {ext}; LOAD {ext};"))
        .map_err(|e| EnrichError::Lake {
            lake: lake.to_string(),
            message: format!("loading DuckDB extension {ext}: {e}"),
        })
}

fn sql_string_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn json_scalar_to_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn is_generic_label(label: &str) -> bool {
    GENERIC_LABEL_PREFIXES.iter().any(|p| label.starts_with(p))
}

fn temporal_sql_type(duckdb_type: &str) -> Option<&'static str> {
    let upper = duckdb_type.to_ascii_uppercase();
    if upper == "DATE" {
        Some("DATE")
    } else if upper.starts_with("TIMESTAMP WITH TIME ZONE") || upper == "TIMESTAMPTZ" {
        Some("TIMESTAMPTZ")
    } else if upper.starts_with("TIMESTAMP") {
        Some("TIMESTAMP")
    } else if upper == "TIME" || upper.starts_with("TIME ") {
        Some("TIME")
    } else {
        None
    }
}

/// Whether a source column's DuckDB type can sensibly match a lake key's
/// Frictionless field type.
fn types_compatible(source_duckdb_type: &str, lake_field_type: &str) -> bool {
    let family = type_family(source_duckdb_type);
    let temporal = temporal_sql_type(source_duckdb_type).is_some();
    match lake_field_type {
        // Numeric codes (postal codes, FIPS, NAICS) are often loaded as
        // integers locally while published as strings in reference lakes.
        "string" => matches!(family, "text" | "int"),
        "integer" => matches!(family, "int" | "text"),
        "number" => matches!(family, "int" | "float"),
        "date" | "datetime" | "time" => temporal || family == "text",
        "boolean" => family == "bool",
        "any" => temporal || family != "other",
        _ => family == "text",
    }
}

/// Quick metadata-only check before sampling a source column: can this source
/// label and lake key possibly qualify?
fn metadata_compatible(source_label: Option<&str>, key: &LakeField) -> bool {
    match (source_label, key.finetype_label.as_deref()) {
        (Some(a), Some(b)) if a == b => true,
        (Some(a), Some(b)) if !is_generic_label(a) && !is_generic_label(b) => false,
        _ => key.constraints.has_restrictive_constraint(),
    }
}

/// Decide whether `(col, key_field)` should be probed against the lake, using
/// `meta.fields` labels and local constraint checks on `sample`.
fn evaluate_candidate(
    conn: &Connection,
    col: &ColumnEvidence,
    table: &LakeTable,
    key_field: &LakeField,
    sample: &[String],
    min_overlap: f64,
    warnings: &mut BTreeSet<String>,
) -> Result<Option<(MatchBasis, Option<f64>)>, EnrichError> {
    let label_matches = col.label.is_some() && col.label == key_field.finetype_label;

    if label_matches {
        if key_field.constraints.has_any_constraint() {
            match measure_constraint_fit(conn, sample, &key_field.constraints) {
                Ok(fit) => {
                    if fit < min_overlap {
                        return Ok(None);
                    }
                    return Ok(Some((MatchBasis::LabelAndConstraint, Some(fit))));
                }
                // An unsupported regex syntax should not discard a confirmed
                // label match; record a warning and fall back to the label.
                Err(e) => {
                    warnings.insert(format!(
                        "{}.{}.{}: could not evaluate pattern constraint ({e}); falling back to label match",
                        table.lake_alias, table.table_name, key_field.column_name
                    ));
                    return Ok(Some((MatchBasis::Label, None)));
                }
            }
        }
        return Ok(Some((MatchBasis::Label, None)));
    }

    // Two distinct specific domain labels contradict each other.
    if let (Some(a), Some(b)) = (col.label.as_deref(), key_field.finetype_label.as_deref()) {
        if !is_generic_label(a) && !is_generic_label(b) {
            return Ok(None);
        }
    }

    if !key_field.constraints.has_restrictive_constraint() {
        return Ok(None);
    }

    match measure_constraint_fit(conn, sample, &key_field.constraints) {
        Ok(fit) if fit >= min_overlap => Ok(Some((MatchBasis::Constraint, Some(fit)))),
        Ok(_) => Ok(None),
        Err(e) => {
            warnings.insert(format!(
                "{}.{}.{}: skipped constraint check because pattern could not be evaluated ({e})",
                table.lake_alias, table.table_name, key_field.column_name
            ));
            Ok(None)
        }
    }
}

/// Deterministic, hash-ordered sample of up to `limit` distinct non-null values
/// from `src.main.<table>.<column>`, rendered as `VARCHAR`.
fn sample_distinct_values(
    conn: &Connection,
    table: &str,
    column: &str,
    limit: usize,
) -> Result<Vec<String>, EnrichError> {
    let c = quote(column);
    let t = quote(table);
    let sql = format!(
        "SELECT v FROM (
             SELECT DISTINCT CAST({c} AS VARCHAR) AS v
             FROM {SESSION_PREFIX}{t}
             WHERE {c} IS NOT NULL
         )
         ORDER BY hash(v), v
         LIMIT {limit}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Fraction of `sample` satisfying every active constraint in `constraints`.
/// Checks length and enum bounds in Rust first, then `pattern` via DuckDB's
/// `regexp_full_match`.
fn measure_constraint_fit(
    conn: &Connection,
    sample: &[String],
    constraints: &FieldConstraints,
) -> Result<f64, duckdb::Error> {
    if sample.is_empty() {
        return Ok(0.0);
    }
    let passing_local: Vec<&str> = sample
        .iter()
        .map(String::as_str)
        .filter(|v| {
            let len = v.chars().count();
            if constraints.min_length.is_some_and(|min| len < min) {
                return false;
            }
            if constraints.max_length.is_some_and(|max| len > max) {
                return false;
            }
            if let Some(ref allowed) = constraints.enum_values {
                if !allowed.iter().any(|e| e == v) {
                    return false;
                }
            }
            true
        })
        .collect();

    let Some(ref pattern) = constraints.pattern else {
        return Ok(passing_local.len() as f64 / sample.len() as f64);
    };
    if passing_local.is_empty() {
        return Ok(0.0);
    }

    // Validate the pattern over the small local sample in chunked DuckDB
    // statements using bound parameters — zero SQL interpolation and safe for
    // arbitrarily large `--sample` values.
    let mut matched = 0usize;
    for chunk in passing_local.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT count(*) FILTER (WHERE regexp_full_match(v, ?)) \
             FROM (SELECT unnest(CAST(list_value({placeholders}) AS VARCHAR[])) AS v)"
        );
        let mut params: Vec<&str> = Vec::with_capacity(chunk.len() + 1);
        params.push(pattern.as_str());
        params.extend_from_slice(chunk);
        let n: i64 = conn.query_row(&sql, duckdb::params_from_iter(params), |r| r.get(0))?;
        matched += usize::try_from(n).unwrap_or(0);
    }
    Ok(matched as f64 / sample.len() as f64)
}

/// Split `schema.table` into `(schema, table)`; an unqualified name lives in
/// `main`.
pub(crate) fn split_table_name(table_name: &str) -> (&str, &str) {
    table_name.split_once('.').unwrap_or(("main", table_name))
}

fn lookup_lake_column_type(
    conn: &Connection,
    cache: &mut BTreeMap<(String, String, String), String>,
    lake_alias: &str,
    table_name: &str,
    column_name: &str,
) -> Result<String, EnrichError> {
    let key = (
        lake_alias.to_string(),
        table_name.to_string(),
        column_name.to_string(),
    );
    if let Some(found) = cache.get(&key) {
        return Ok(found.clone());
    }
    let (schema, table) = split_table_name(table_name);
    let data_type: Option<String> = conn
        .query_row(
            "SELECT data_type FROM duckdb_columns() \
             WHERE database_name = ? AND schema_name = ? AND table_name = ? AND column_name = ?",
            [lake_alias, schema, table, column_name],
            |r| r.get(0),
        )
        .map(Some)
        .or_else(|e| match e {
            duckdb::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    let Some(data_type) = data_type else {
        return Err(EnrichError::Lake {
            lake: lake_alias.to_string(),
            message: format!(
                "meta.fields names '{table_name}.{column_name}', which is not present in the catalogue"
            ),
        });
    };
    cache.insert(key, data_type.clone());
    Ok(data_type)
}

/// Run a sampled semi-join of `sample` against `<lake_alias>.<schema>.<table>.<key_col>`.
/// Casts only the tiny local probe table to match the lake key's SQL type so
/// DuckDB can push min/max filters into the lake's Parquet files.
fn sampled_semi_join(
    conn: &Connection,
    lake_alias: &str,
    table_name: &str,
    key_column: &str,
    target_sql_type: &str,
    sample: &[String],
) -> Result<usize, EnrichError> {
    let (schema, table) = split_table_name(table_name);
    let target_family = type_family(target_sql_type);
    let target_rel = format!("{}.{}.{}", quote(lake_alias), quote(schema), quote(table));
    let key_q = quote(key_column);

    struct ProbeGuard<'a>(&'a Connection);
    impl Drop for ProbeGuard<'_> {
        fn drop(&mut self) {
            let _ = self
                .0
                .execute_batch("DROP TABLE IF EXISTS temp.main._dovetail_enrich_probe");
        }
    }

    if target_family == "int" {
        let parsed: Vec<i64> = sample
            .iter()
            .filter_map(|s| s.parse::<i64>().ok())
            .collect();
        if parsed.is_empty() {
            return Ok(0);
        }
        conn.execute_batch("CREATE OR REPLACE TEMP TABLE _dovetail_enrich_probe (v BIGINT)")?;
        let mut insert = conn.prepare("INSERT INTO temp.main._dovetail_enrich_probe VALUES (?)")?;
        for v in parsed {
            insert.execute([v])?;
        }
    } else if target_family == "float" {
        let parsed: Vec<f64> = sample
            .iter()
            .filter_map(|s| s.parse::<f64>().ok())
            .filter(|x| x.is_finite())
            .collect();
        if parsed.is_empty() {
            return Ok(0);
        }
        conn.execute_batch("CREATE OR REPLACE TEMP TABLE _dovetail_enrich_probe (v DOUBLE)")?;
        let mut insert = conn.prepare("INSERT INTO temp.main._dovetail_enrich_probe VALUES (?)")?;
        for v in parsed {
            insert.execute([v])?;
        }
    } else if let Some(temporal) = temporal_sql_type(target_sql_type) {
        conn.execute_batch(&format!(
            "CREATE OR REPLACE TEMP TABLE _dovetail_enrich_probe (v {temporal})"
        ))?;
        let mut insert = conn.prepare(&format!(
            "INSERT INTO temp.main._dovetail_enrich_probe \
             SELECT TRY_CAST(? AS {temporal}) WHERE TRY_CAST(? AS {temporal}) IS NOT NULL"
        ))?;
        let mut inserted = 0usize;
        for v in sample {
            inserted += insert.execute([v.as_str(), v.as_str()])?;
        }
        if inserted == 0 {
            let _ = conn.execute_batch("DROP TABLE IF EXISTS temp.main._dovetail_enrich_probe");
            return Ok(0);
        }
    } else {
        conn.execute_batch("CREATE OR REPLACE TEMP TABLE _dovetail_enrich_probe (v VARCHAR)")?;
        let mut insert = conn.prepare("INSERT INTO temp.main._dovetail_enrich_probe VALUES (?)")?;
        for v in sample {
            insert.execute([v.as_str()])?;
        }
    }
    let _guard = ProbeGuard(conn);

    let sql = format!(
        "SELECT count(*) FROM ( \
             SELECT 1 FROM temp.main._dovetail_enrich_probe p \
             SEMI JOIN {target_rel} r ON p.v = r.{key_q} \
         )"
    );
    let count: i64 = conn.query_row(&sql, [], |r| r.get(0))?;
    Ok(usize::try_from(count).unwrap_or(0))
}

fn build_join_sql(
    source_table: &str,
    source_column: &str,
    source_duckdb_type: &str,
    lake_table: &LakeTable,
    target_column: &str,
    target_sql_type: &str,
    enrichment_columns: &[String],
) -> String {
    let (schema, table) = split_table_name(&lake_table.table_name);
    let src_t = quote(source_table);
    let src_c = quote(source_column);
    let dst_rel = format!(
        "{}.{}.{}",
        quote(&lake_table.lake_alias),
        quote(schema),
        quote(table)
    );
    let dst_c = quote(target_column);

    let src_fam = type_family(source_duckdb_type);
    let dst_fam = type_family(target_sql_type);
    let src_temporal = temporal_sql_type(source_duckdb_type);
    let dst_temporal = temporal_sql_type(target_sql_type);
    let lhs = if let Some(dt) = dst_temporal {
        if src_temporal == Some(dt) {
            format!("s.{src_c}")
        } else {
            format!("TRY_CAST(s.{src_c} AS {dt})")
        }
    } else if src_fam == dst_fam {
        format!("s.{src_c}")
    } else if dst_fam == "int" {
        format!("TRY_CAST(s.{src_c} AS BIGINT)")
    } else if dst_fam == "float" {
        format!("TRY_CAST(s.{src_c} AS DOUBLE)")
    } else {
        format!("CAST(s.{src_c} AS VARCHAR)")
    };

    let select_extra = if enrichment_columns.is_empty() {
        String::new()
    } else {
        format!(", r.* EXCLUDE ({dst_c})")
    };

    format!("SELECT s.*{select_extra} FROM {src_t} s LEFT JOIN {dst_rel} r ON {lhs} = r.{dst_c}")
}

fn build_reason(
    basis: MatchBasis,
    source_label: Option<&str>,
    target_label: Option<&str>,
    sole_key: bool,
    matched: usize,
    sampled: usize,
    overlap: f64,
) -> String {
    let basis_text = match basis {
        MatchBasis::LabelAndConstraint => format!(
            "label {} + constraints",
            source_label.or(target_label).unwrap_or("unknown")
        ),
        MatchBasis::Label => format!(
            "label {}",
            source_label.or(target_label).unwrap_or("unknown")
        ),
        MatchBasis::Constraint => match target_label {
            Some(l) => format!("constraints of {l}"),
            None => "constraints".to_string(),
        },
    };
    let key_kind = if sole_key {
        "sole key"
    } else {
        "composite key"
    };
    format!(
        "{matched}/{sampled} sampled distinct values ({:.1}%) found in {key_kind}; matched by {basis_text}",
        overlap * 100.0
    )
}

fn sort_suggestions(suggestions: &mut [EnrichSuggestion]) {
    suggestions.sort_by(|a, b| {
        a.source_table
            .cmp(&b.source_table)
            .then_with(|| a.source_column.cmp(&b.source_column))
            .then_with(|| a.status.cmp(&b.status))
            .then_with(|| b.sole_key.cmp(&a.sole_key))
            .then_with(|| b.overlap.total_cmp(&a.overlap))
            .then_with(|| a.match_basis.cmp(&b.match_basis))
            .then_with(|| a.lake_alias.cmp(&b.lake_alias))
            .then_with(|| a.target_table.cmp(&b.target_table))
            .then_with(|| a.target_column.cmp(&b.target_column))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lake_spec_parses_paths_urls_and_explicit_aliases() {
        assert_eq!(
            LakeSpec::parse("https://openlake.meridian.online/catalog/open.ducklake").unwrap(),
            LakeSpec {
                alias: None,
                source: "https://openlake.meridian.online/catalog/open.ducklake".into(),
            }
        );
        assert_eq!(
            LakeSpec::parse("https://example.com/open.ducklake?token=abc").unwrap(),
            LakeSpec {
                alias: None,
                source: "https://example.com/open.ducklake?token=abc".into(),
            }
        );
        assert_eq!(
            LakeSpec::parse("meridian=https://openlake.meridian.online/catalog/open.ducklake")
                .unwrap(),
            LakeSpec {
                alias: Some("meridian".into()),
                source: "https://openlake.meridian.online/catalog/open.ducklake".into(),
            }
        );
        assert_eq!(
            LakeSpec::parse("local=ducklake:./catalog/test.ducklake").unwrap(),
            LakeSpec {
                alias: Some("local".into()),
                source: "ducklake:./catalog/test.ducklake".into(),
            }
        );
        assert!(LakeSpec::parse("").is_err());
        assert!(LakeSpec::parse("=foo.ducklake").is_err());
        assert!(LakeSpec::parse("alias=").is_err());
        assert!(LakeSpec::parse("src=foo.ducklake").is_err());
        assert!(LakeSpec::parse("bad-alias=foo.ducklake").is_err());
    }

    #[test]
    fn alias_resolution_deduplicates_and_avoids_reserved_names() {
        let specs = vec![
            LakeSpec::parse("https://a.example/open.ducklake").unwrap(),
            LakeSpec::parse("https://b.example/open.ducklake").unwrap(),
            LakeSpec::parse("/tmp/src.ducklake").unwrap(),
        ];
        let resolved = resolve_aliases(&specs).unwrap();
        let aliases: Vec<&str> = resolved.iter().map(|(a, _)| a.as_str()).collect();
        assert_eq!(aliases, ["open", "open_2", "src_2"]);
    }

    #[test]
    fn plan_attach_distinguishes_ducklake_http_and_local_duckdb() {
        assert_eq!(
            plan_attach("https://openlake.meridian.online/catalog/open.ducklake"),
            AttachPlan {
                attach_spec: "ducklake:https://openlake.meridian.online/catalog/open.ducklake"
                    .into(),
                needs_ducklake: true,
                needs_httpfs: true,
                local_file: None,
            }
        );
        assert_eq!(
            plan_attach("ducklake:/tmp/open.ducklake"),
            AttachPlan {
                attach_spec: "ducklake:/tmp/open.ducklake".into(),
                needs_ducklake: true,
                needs_httpfs: false,
                local_file: Some("/tmp/open.ducklake".into()),
            }
        );
        assert_eq!(
            plan_attach("/tmp/open.ducklake"),
            AttachPlan {
                attach_spec: "ducklake:/tmp/open.ducklake".into(),
                needs_ducklake: true,
                needs_httpfs: false,
                local_file: Some("/tmp/open.ducklake".into()),
            }
        );
        assert_eq!(
            plan_attach("/tmp/fixture.duckdb"),
            AttachPlan {
                attach_spec: "/tmp/fixture.duckdb".into(),
                needs_ducklake: false,
                needs_httpfs: false,
                local_file: Some("/tmp/fixture.duckdb".into()),
            }
        );
    }

    #[test]
    fn field_constraints_parses_pattern_lengths_and_enum() {
        let c = FieldConstraints::from_json(&json!({
            "pattern": "^[0-9]{2}-[0-9]{4}$",
            "minLength": 7,
            "maxLength": 7,
            "enum": ["11-1011", "13-2011"]
        }));
        assert_eq!(c.pattern.as_deref(), Some("^[0-9]{2}-[0-9]{4}$"));
        assert_eq!(c.min_length, Some(7));
        assert_eq!(c.max_length, Some(7));
        assert_eq!(
            c.enum_values.as_deref(),
            Some(&["11-1011".to_string(), "13-2011".to_string()][..])
        );
        assert!(c.has_restrictive_constraint());
        assert!(c.has_any_constraint());

        let empty = FieldConstraints::from_json(&json!({}));
        assert!(!empty.has_restrictive_constraint());
        assert!(!empty.has_any_constraint());
    }

    #[test]
    fn redact_source_strips_query_fragment_and_userinfo_from_http_urls() {
        assert_eq!(
            redact_source("https://user:secret@example.com/catalog/open.ducklake?token=abc#frag"),
            "https://example.com/catalog/open.ducklake"
        );
        assert_eq!(
            redact_source("ducklake:https://example.com/open.ducklake?sig=xyz"),
            "ducklake:https://example.com/open.ducklake"
        );
        assert_eq!(
            redact_source("/local/path/open.ducklake"),
            "/local/path/open.ducklake"
        );
    }
}
