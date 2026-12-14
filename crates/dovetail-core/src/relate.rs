//! relate — discover how DuckDB tables relate.
//!
//! relate READS an existing DuckDB (the analyst loaded it via survey's emitted
//! `.sql`) and issues only read queries against it — schema introspection,
//! value-overlap/cardinality evidence, and referential-integrity verification
//! (in-process discovery reads, never pipeline execution). A run over a path
//! attaches the database read-only to an [`evidence::Session`], which keeps the
//! measurements in its own memory; the bare-connection entry points write
//! nothing at all. It scores
//! each candidate foreign-key edge, VERIFIES it against the data, and assigns a
//! status: a verified high-confidence edge auto-accepts with no analyst action;
//! a coincidence or a broken reference is rejected; a plausible-but-unprovable
//! edge is surfaced as suggested.

use std::collections::HashMap;

use duckdb::Connection;

use crate::combine::{find_combinations, Combination};
use crate::evidence::{self, ColumnEvidence, EdgeEvidence, EvidenceError, ListedColumn, Session};
use crate::finetype_ext::TypingRequest;
use crate::identifiers;

/// A column reference (table + column).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ColumnRef {
    pub table: String,
    pub column: String,
}

impl ColumnRef {
    pub fn qualified(&self) -> String {
        format!("{}.{}", self.table, self.column)
    }
}

/// Evidence gathered for a candidate edge (child → parent).
#[derive(Debug, Clone)]
pub struct Evidence {
    /// Name-similarity signal in `[0,1]` (FK-style naming, column equality).
    pub name_similarity: f64,
    /// Type-agreement signal in `[0,1]`: 1.0 when child and parent carry the SAME
    /// allowlisted finetype identifier leaf. Its own term, deliberately not
    /// folded into `name_similarity` — the two measure different things, and a
    /// term whose name lies about what it measures is how a score stops being
    /// auditable. The confidence formula takes `max` of the two, so spelling and
    /// typing can each carry an edge on their own and neither can veto the other.
    pub semantic_similarity: f64,
    /// Fraction of the child's distinct values present in the parent, `[0,1]`.
    pub value_overlap: f64,
    /// How key-like the parent is: id-shaped name + distinct ratio, `[0,1]`.
    pub parent_key_likeness: f64,
    /// The finetype leaf resolved for the child column this run, if any.
    pub child_semantic_type: Option<String>,
    /// The finetype leaf resolved for the parent column this run, if any.
    pub parent_semantic_type: Option<String>,
    /// Both sides typed, at least one an allowlisted identifier, and they
    /// disagree. Demotes an otherwise-accepted edge to `Suggested`; never prunes.
    pub semantic_mismatch: bool,
    pub child_distinct: i64,
    pub parent_distinct: i64,
    pub parent_total: i64,
    /// Parent key values held by more than one parent row, NULLs left out. Not
    /// part of the descriptor's foreign key evidence.
    pub parent_duplicates: i64,
    /// The parent's non-null key rows on the full data, which a sampled
    /// session's `parent_total` already is.
    pub parent_full_total: i64,
    /// What unpicking knew of this edge, for an edge out of a table it
    /// proposed; `None` for every other edge.
    pub unpicked: Option<Unpicked>,
}

/// What unpicking knew of an edge out of a table it proposed: evidence the
/// data alone does not give relate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unpicked {
    /// The child's pointer to the table it was unpicked from: its rows were
    /// made from that table's rows, so the join holds by construction while
    /// the parent's key is unique; once it is not, the join is graded as any
    /// other.
    Parent,
    /// A column unpicked from a list of the parent key's values.
    Target,
}

impl Unpicked {
    pub fn as_str(self) -> &'static str {
        match self {
            Unpicked::Parent => "parent",
            Unpicked::Target => "target",
        }
    }
}

/// Verification of referential integrity against the full data.
#[derive(Debug, Clone)]
pub struct Verification {
    /// Child rows whose value is absent from the parent (NULLs excluded).
    pub orphan_count: i64,
    /// Non-null child rows considered.
    pub child_total: i64,
    /// Whether the parent column has no duplicate values (a real key).
    pub parent_unique: bool,
}

impl Verification {
    pub fn orphan_rate(&self) -> f64 {
        if self.child_total == 0 {
            1.0
        } else {
            self.orphan_count as f64 / self.child_total as f64
        }
    }
    pub fn integrity_holds(&self) -> bool {
        self.orphan_count == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeStatus {
    Accepted,
    Suggested,
    Rejected,
}

impl EdgeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            EdgeStatus::Accepted => "accepted",
            EdgeStatus::Suggested => "suggested",
            EdgeStatus::Rejected => "rejected",
        }
    }
}

/// A discovered candidate edge with its evidence, verification, score and status.
#[derive(Debug, Clone)]
pub struct Edge {
    pub child: ColumnRef,
    pub parent: ColumnRef,
    pub evidence: Evidence,
    pub verification: Verification,
    pub confidence: f64,
    pub status: EdgeStatus,
    pub reason: String,
}

// --- Tunable thresholds (pin the auto-accept boundary) -----------------------

/// Confidence at or above which an edge is "high-confidence".
pub const CONF_HIGH: f64 = 0.6;
/// Orphan rate at or below which integrity "nearly holds" (dirty-data tolerance).
pub const ORPHAN_TOLERANCE: f64 = 0.05;

/// The confidence a column unpicked from a list of a key's values
/// ([`Unpicked::Target`]) adds, times its value overlap. Equal to
/// [`CONF_HIGH`], so full overlap reaches the accept threshold on that
/// evidence alone, and lower overlap adds proportionately less, so it is
/// graded down on relate's own scale; orphans still hold an edge back from
/// acceptance as for any other.
pub const UNPICKED_TARGET: f64 = CONF_HIGH;

/// Floor a column's key-likeness signal takes when finetype resolves it to an
/// allowlisted identifier leaf — parity with the `*_id` naming convention.
///
/// The value is a **margin** choice, not a pass/fail one. Against a unique
/// parent with full value overlap and an exact column-name match, the other
/// factors multiply out to 0.846, so a floor of 0.60 scores 0.643, 0.85 scores
/// 0.770 and 1.00 scores 0.846 — all three clear `CONF_HIGH`. 0.85 is the honest
/// claim: *a semantic type is worth what the naming convention was worth, and no
/// more*. 1.00 would assert the type beats an explicit primary-key name; 0.60
/// leaves 0.043 of headroom, thin enough that an unrelated change could flip
/// edges silently.
pub const SEMANTIC_KEY_FLOOR: f64 = 0.85;

/// The fewest distinct values a parent needs for an exact-name join to earn
/// key credit. Below it, a unique column is more likely a small attribute
/// (`city`, `status`) than a key.
pub const KEY_NAME_MATCH_MIN_DISTINCT: i64 = 20;

/// FineType label families a key is not drawn from: person and place names,
/// contact details, free text, dates and times, booleans, and measured
/// numbers. An entry ending in `.` excludes the whole family; any other
/// entry names one label. Taken from the `label` namespaces of FineType's
/// taxonomy (`labels/definitions_*.yaml`) at the pinned release. Codes
/// (`geography.location.country_code`, `representation.identifier.*`) are
/// not excluded.
pub const EXCLUDED_KEY_LABELS: &[&str] = &[
    // names, and contact details of a person
    "identity.person.",
    // places and addresses
    "geography.address.",
    "geography.coordinate.",
    "geography.contact.",
    "geography.location.city",
    "geography.location.country",
    "geography.location.region",
    "geography.location.continent",
    // URLs, hosts and other internet addresses
    "technology.internet.",
    // free text
    "representation.text.",
    // dates and times
    "datetime.",
    // booleans
    "representation.boolean.",
    // numbers that measure something
    "representation.numeric.decimal_number",
    "representation.numeric.decimal_number_comma",
    "representation.numeric.scientific_notation",
    "representation.numeric.percentage",
    "representation.numeric.si_number",
    "representation.file.file_size",
    // money amounts and rates; currency codes are codes and stay creditable
    "finance.currency.amount",
    "finance.currency.amount_accounting",
    "finance.currency.amount_apostrophe",
    "finance.currency.amount_code_prefix",
    "finance.currency.amount_comma",
    "finance.currency.amount_comma_suffix",
    "finance.currency.amount_crypto",
    "finance.currency.amount_lakh",
    "finance.currency.amount_multisym",
    "finance.currency.amount_neg_trailing",
    "finance.currency.amount_nodecimal",
    "finance.currency.amount_space",
    "finance.rate.",
    "representation.scientific.",
];

pub(crate) fn label_excluded(label: &str) -> bool {
    EXCLUDED_KEY_LABELS.iter().any(|x| {
        if x.ends_with('.') {
            label.starts_with(x)
        } else {
            label == *x
        }
    })
}

/// Whether `e` meets every condition for [`exact_name_key_credit`] short of
/// the values' shape, and the parent is untyped, so the shape decides it.
pub(crate) fn needs_key_shape(e: &EdgeEvidence) -> bool {
    e.parent_label.is_none()
        && credit_basics(e)
        && key_signal(&e.parent.column, None) < SEMANTIC_KEY_FLOOR
}

fn credit_basics(e: &EdgeEvidence) -> bool {
    e.child.column.eq_ignore_ascii_case(&e.parent.column)
        && e.parent_total > 0
        && e.parent_total == e.parent_distinct
        && e.overlap_distinct == e.child_distinct
        && e.parent_distinct >= KEY_NAME_MATCH_MIN_DISTINCT
}

/// An exact-name join to a unique parent with full overlap earns key credit
/// when the parent looks like a key: a typed parent outside the excluded
/// families, or an untyped one whose values are key-shaped.
fn exact_name_key_credit(e: &EdgeEvidence) -> bool {
    credit_basics(e)
        && match e.parent_label.as_deref() {
            Some(label) => !label_excluded(label),
            None => e.parent_key_shaped,
        }
}

// --- Semantic typing pass ----------------------------------------------------

/// Every column's finetype semantic type, resolved **once per run**.
///
/// Discovery and description used to type columns independently: `discover` read
/// `information_schema.columns.data_type` and collapsed it to coarse families
/// (`int` / `text`), while `build_descriptor` ran finetype over the same columns
/// moments later. So the run held two notions of a column's type and only one of
/// them reached the gate — in code the product claim ran backwards, discovering
/// the edges and *then* typing the nodes.
///
/// This is the single answer both halves read. A column appears here exactly
/// once, so the descriptor cannot disagree with the gate about the same column.
#[derive(Debug, Clone, Default)]
pub struct SemanticTypes {
    by_column: HashMap<(String, String), Option<String>>,
}

impl SemanticTypes {
    /// The leaf resolved for `table.column`, or `None` — both for "finetype
    /// declined to type it" and for "not a column of this database".
    pub fn get(&self, table: &str, column: &str) -> Option<&str> {
        self.by_column
            .get(&(table.to_string(), column.to_string()))?
            .as_deref()
    }

    /// How many columns resolved to a semantic type.
    pub fn resolved_count(&self) -> usize {
        self.by_column.values().filter(|v| v.is_some()).count()
    }
}

/// Type every column in the database with finetype, model-free. This is the pass
/// that runs FIRST — finetype types the nodes, then relate discovers the edges.
pub fn semantic_types(conn: &Connection) -> duckdb::Result<SemanticTypes> {
    let columns = bare_columns(conn)?;
    let labels =
        evidence::label_tables(conn, "", &columns, evidence::floor_labels).map_err(into_duckdb)?;
    let by_column = columns
        .into_iter()
        .zip(labels)
        .map(|(c, leaf)| ((c.table, c.column), leaf))
        .collect();
    Ok(SemanticTypes { by_column })
}

// --- Public entry point ------------------------------------------------------

/// Discover, verify and score all candidate FK edges in a DuckDB, typing the
/// columns first. Convenience wrapper over [`discover_with_types`]; a caller that
/// also needs the descriptor should use [`run_path`] (or type once itself) so the
/// two halves share one answer.
pub fn discover(conn: &Connection) -> duckdb::Result<Vec<Edge>> {
    let types = semantic_types(conn)?;
    discover_with_types(conn, &types)
}

/// Discover, verify and score all candidate FK edges against an already-computed
/// semantic typing of the database.
pub fn discover_with_types(conn: &Connection, types: &SemanticTypes) -> duckdb::Result<Vec<Edge>> {
    let cols = bare_column_evidence(conn, types)?;
    let tables = table_names(&cols);
    // Fully qualified, so no analyst table is shadowed by the query's own CTE.
    let catalog = current_database(conn)?;
    let relation = |table: &str| format!("{}.main.{}", quote(&catalog), quote(table));
    let measured = evidence::measure_edges(
        conn,
        &relation,
        &|_| None,
        &cols,
        &tables,
        &|_, _| false,
        &|_, _| None,
    )
    .map_err(into_duckdb)?;
    Ok(measured.iter().map(edge_from_evidence).collect())
}

/// Open a DuckDB at `path` (read-only discovery) and discover its edges. Keeps
/// the `duckdb` dependency inside dovetail-core — the CLI stays thin.
pub fn discover_path(path: &str) -> duckdb::Result<Vec<Edge>> {
    let conn = Connection::open(path)?;
    discover(&conn)
}

/// The result of a relate run over a DuckDB path: the discovered edges and the
/// assembled descriptor. Keeps `duckdb` inside dovetail-core (the bin stays thin).
pub struct RelateRun {
    pub edges: Vec<Edge>,
    pub descriptor: serde_json::Value,
    /// The evidence rows `edges` were scored from, in the same order.
    pub measured: Vec<EdgeEvidence>,
}

/// Attach the DuckDB at `path` read-only, type its columns with the best typing
/// available, and [`run_session`] over it.
pub fn run_path(path: &str) -> Result<RelateRun, EvidenceError> {
    let s = Session::attach(std::path::Path::new(path), TypingRequest::Best)?;
    run_session(&s)
}

/// Measure and type the session's columns, then [`run_parts_with`] over all
/// its tables: the same edges and descriptor `dovetail relate` writes.
pub fn run_session(s: &Session) -> Result<RelateRun, EvidenceError> {
    let cols = evidence::column_evidence(s)?;
    Ok(run_parts_with(s, &cols)?.1)
}

/// Find the combinations among `cols`' tables, then [`run_with_skipping`]
/// over every table, leaving out joins between two parts of one combination.
/// Returns the combinations with the run.
pub fn run_parts_with(
    s: &Session,
    cols: &[ColumnEvidence],
) -> Result<(Vec<Combination>, RelateRun), EvidenceError> {
    let combinations = find_combinations(s, cols)?;
    let siblings = |child: &str, parent: &str| {
        combinations
            .iter()
            .any(|c| c.parts.iter().any(|p| p == child) && c.parts.iter().any(|p| p == parent))
    };
    let run = run_with_skipping(s, cols, &table_names(cols), &siblings)?;
    Ok((combinations, run))
}

/// Discover the edges among `tables` and assemble their descriptor, from column
/// evidence the caller already has — finetype types the nodes, THEN relate
/// discovers the edges, and both halves read that one typing.
pub fn run_with(
    s: &Session,
    cols: &[ColumnEvidence],
    tables: &[String],
) -> Result<RelateRun, EvidenceError> {
    run_with_skipping(s, cols, tables, &|_, _| false)
}

/// [`run_with`], where no pair of tables `skip(child, parent)` names is a
/// candidate: parts of one combination, which hold one kind of thing and do
/// not refer to each other.
pub fn run_with_skipping(
    s: &Session,
    cols: &[ColumnEvidence],
    tables: &[String],
    skip: &dyn Fn(&str, &str) -> bool,
) -> Result<RelateRun, EvidenceError> {
    let datasets = evidence::Dataset::sources(tables);
    let measured =
        evidence::edge_evidence_with(s, cols, &datasets, evidence::Pass::Parts, skip, Vec::new())?;
    let edges: Vec<Edge> = measured.iter().map(edge_from_evidence).collect();
    let described: Vec<DescribedColumn> = cols
        .iter()
        .filter(|c| tables.contains(&c.table))
        .map(|c| DescribedColumn {
            table: &c.table,
            column: &c.column,
            duckdb_type: &c.duckdb_type,
            label: c.label.as_deref(),
        })
        .collect();
    let descriptor = descriptor(&described, &edges, s.source());
    Ok(RelateRun {
        edges,
        descriptor,
        measured,
    })
}

/// Each table's name once, in the order its columns first appear.
pub(crate) fn table_names(cols: &[ColumnEvidence]) -> Vec<String> {
    let mut tables: Vec<String> = Vec::new();
    for c in cols {
        if !tables.contains(&c.table) {
            tables.push(c.table.clone());
        }
    }
    tables
}

/// Accepted edges only — what compiles to constraint DDL.
pub fn accepted(edges: &[Edge]) -> Vec<&Edge> {
    edges
        .iter()
        .filter(|e| e.status == EdgeStatus::Accepted)
        .collect()
}

/// How many non-null values per column relate samples from the data to ask
/// finetype for a semantic type. Enough for the deterministic value-only typer to
/// reach its ≥90%-of-sample agreement bar without scanning whole columns.
///
/// **One sample, one type, both consumers.** The tempting split — a small sample
/// for describing a column and a larger one for gating an edge — yields two
/// different notions of the same column's type inside one run, so the descriptor
/// could disagree with the gate about a column it is describing. Instead this is
/// raised once and the single result serves both. The cost is per column, not per
/// candidate pair, so it does not scale with the O(n²) candidate loop.
pub(crate) const FIELD_SAMPLE_N: usize = 500;

/// Build a Frictionless Data Package descriptor for the DuckDB's tables — the one
/// self-assembling artifact that carries BOTH halves of the model: every field is
/// typed with a finetype semantic type (not the coarse SQL family), and the
/// discovered foreignKeys ride inside each resource's Table Schema with their
/// evidence + confidence. Non-rejected edges (accepted +
/// suggested) are written, carrying their status; rejected coincidences are left
/// out. This is what `dovetail relate` writes/updates — the canonical
/// relationship-model output, now semantically typed.
///
/// Field typing samples each column's values (as text) and runs finetype's
/// deterministic, model-free typer over them; a resolved leaf maps through
/// `finetype_core::frictionless_for` to the authoritative Frictionless
/// `{type, format}` and is carried as `x-dovetailSemanticType`. Columns finetype
/// cannot conclusively type fall back to the DuckDB SQL type family — so a plain
/// integer stays `integer`, an email becomes `string`/`email`, an ISO timestamp
/// becomes `datetime`. Field shape matches survey's descriptor exactly
/// (`datapackage::Field`), so the two flows self-assemble into one format.
pub fn build_descriptor(
    conn: &Connection,
    edges: &[Edge],
    source: &str,
) -> duckdb::Result<serde_json::Value> {
    let types = semantic_types(conn)?;
    build_descriptor_with_types(conn, edges, source, &types)
}

/// [`build_descriptor`] against an already-computed typing of the database — the
/// form [`run_path`] uses, so the descriptor is written from the very same
/// semantic types the discovery gate scored on.
pub fn build_descriptor_with_types(
    conn: &Connection,
    edges: &[Edge],
    source: &str,
    types: &SemanticTypes,
) -> duckdb::Result<serde_json::Value> {
    let columns = bare_columns(conn)?;
    let described: Vec<DescribedColumn> = columns
        .iter()
        .map(|c| DescribedColumn {
            table: &c.table,
            column: &c.column,
            duckdb_type: &c.duckdb_type,
            label: types.get(&c.table, &c.column),
        })
        .collect();
    Ok(descriptor(&described, edges, source))
}

/// A column as the descriptor describes it: its SQL type and the run's label.
struct DescribedColumn<'a> {
    table: &'a str,
    column: &'a str,
    duckdb_type: &'a str,
    label: Option<&'a str>,
}

fn descriptor(columns: &[DescribedColumn], edges: &[Edge], source: &str) -> serde_json::Value {
    use serde_json::json;

    // Tables in first-seen order.
    let mut table_order: Vec<&str> = Vec::new();
    for c in columns {
        if !table_order.contains(&c.table) {
            table_order.push(c.table);
        }
    }

    let mut resources: Vec<serde_json::Value> = Vec::with_capacity(table_order.len());
    for &table in &table_order {
        let mut fields: Vec<serde_json::Value> = Vec::new();
        for c in columns.iter().filter(|c| c.table == table) {
            let semantic = c.label.map(str::to_string);
            let field = typed_field(c.column, c.duckdb_type, semantic);
            fields.push(serde_json::to_value(&field).expect("Field serializes"));
        }
        let fks: Vec<serde_json::Value> = edges
            .iter()
            .filter(|e| e.status != EdgeStatus::Rejected && e.child.table == table)
            .map(|e| serde_json::to_value(e.to_foreign_key()).unwrap())
            .collect();
        let mut schema = json!({ "fields": fields });
        if !fks.is_empty() {
            schema["foreignKeys"] = json!(fks);
        }
        // Relative to the descriptor (Frictionless 2.0 rejects absolute
        // paths): the database basename plus a `#table` fragment. dovetail
        // co-locates the descriptor with the .duckdb file it describes.
        let db = std::path::Path::new(source)
            .file_name()
            .map_or_else(|| source.to_string(), |n| n.to_string_lossy().into_owned());
        resources.push(json!({
            "name": table,
            "path": format!("{db}#{table}"),
            "format": "duckdb",
            "mediatype": "application/vnd.duckdb",
            "schema": schema,
        }));
    }

    json!({
        "$schema": "https://datapackage.org/profiles/2.0/datapackage.json",
        "resources": resources,
    })
}

/// Build a typed Table Schema field for a DuckDB column from the run's single
/// semantic typing. A resolved leaf maps through
/// `finetype_core::frictionless_for` to the authoritative Frictionless
/// `{type, format}` and is recorded as the field's semantic type. A column
/// finetype declined to type falls back to the DuckDB SQL type family.
///
/// `semantic` is passed in rather than recomputed: the descriptor must describe
/// the same type the discovery gate scored on.
fn typed_field(column: &str, sql_ty: &str, semantic: Option<String>) -> crate::datapackage::Field {
    use crate::datapackage::Field;

    let fx = semantic
        .as_deref()
        .and_then(finetype_core::frictionless_for);

    match fx {
        Some(fx) => Field {
            name: column.to_string(),
            ty: fx.ftype,
            format: fx.format,
            constraints: None,
            semantic_type: semantic,
            nominated: None,
        },
        None => Field {
            name: column.to_string(),
            ty: frictionless_type(sql_ty).to_string(),
            format: None,
            constraints: None,
            semantic_type: None,
            nominated: None,
        },
    }
}

/// Map a DuckDB column type to a coarse Frictionless field type — the fallback
/// when finetype cannot conclusively type a column from its values.
fn frictionless_type(ty: &str) -> &'static str {
    match type_family(ty) {
        "int" => "integer",
        "float" => "number",
        "bool" => "boolean",
        _ => "string",
    }
}

// --- Schema read -------------------------------------------------------------

/// The columns of a bare connection's own catalog. Reads only. It reads
/// `current_database()`'s `main` schema alone, so temp tables and other
/// attached catalogs are not candidates.
fn bare_columns(conn: &Connection) -> duckdb::Result<Vec<ListedColumn>> {
    let catalog = current_database(conn)?;
    evidence::list_columns(conn, &catalog).map_err(into_duckdb)
}

fn current_database(conn: &Connection) -> duckdb::Result<String> {
    conn.query_row("SELECT current_database()", [], |r| r.get(0))
}

/// Column evidence for a bare connection, labelled by `types` rather than any
/// typing of its own, so a caller's typing is the one scored. Reads only.
fn bare_column_evidence(
    conn: &Connection,
    types: &SemanticTypes,
) -> duckdb::Result<Vec<ColumnEvidence>> {
    let columns = bare_columns(conn)?;
    let mut cols = Vec::with_capacity(columns.len());
    for (table, group) in evidence::group_by_table(&columns) {
        let names: Vec<&str> = group.iter().map(|c| c.column.as_str()).collect();
        let counts = evidence::measure_counts(conn, "", table, &names).map_err(into_duckdb)?;
        for (c, (rows, non_null, distinct)) in group.iter().zip(counts) {
            cols.push(ColumnEvidence {
                table: c.table.clone(),
                column: c.column.clone(),
                duckdb_type: c.duckdb_type.clone(),
                rows,
                non_null,
                distinct,
                label: types.get(&c.table, &c.column).map(str::to_string),
                audit_name: evidence::is_audit_name(&c.column),
            });
        }
    }
    Ok(cols)
}

/// The bare-connection entry points keep `duckdb::Result`; the measurements
/// they call raise nothing but DuckDB's own errors.
fn into_duckdb(e: EvidenceError) -> duckdb::Error {
    match e {
        EvidenceError::Duckdb(e) => e,
        // Unreachable here: only a session raises `Session`.
        EvidenceError::Session(message) => duckdb::Error::ToSqlConversionFailure(message.into()),
    }
}

pub(crate) fn type_family(ty: &str) -> &'static str {
    let t = ty.to_ascii_uppercase();
    if t.contains("INT") || t.contains("HUGEINT") {
        "int"
    } else if t.contains("CHAR") || t.contains("STRING") || t.contains("TEXT") {
        "text"
    } else if t.contains("BOOL") {
        "bool"
    } else if t.contains("DOUBLE")
        || t.contains("REAL")
        || t.contains("DECIMAL")
        || t.contains("FLOAT")
    {
        "float"
    } else {
        "other"
    }
}

// --- Evidence + verification + scoring ---------------------------------------

/// Score a measured candidate: value overlap, the parent's key-likeness and
/// the pair's similarity make the confidence, then verification and any
/// semantic disagreement set the status. Pure: the evidence row is all it reads.
pub fn edge_from_evidence(e: &EdgeEvidence) -> Edge {
    let EdgeEvidence {
        child_total,
        child_distinct,
        parent_total,
        parent_distinct,
        overlap_distinct,
        orphan_count,
        name_similarity,
        semantic_similarity,
        ..
    } = *e;
    let child_leaf = e.child_label.as_deref();
    let parent_leaf = e.parent_label.as_deref();
    let parent = &e.parent;

    let value_overlap = if child_distinct == 0 {
        0.0
    } else {
        overlap_distinct as f64 / child_distinct as f64
    };
    let parent_unique = parent_total > 0 && parent_total == parent_distinct;
    let parent_distinct_ratio = if parent_total == 0 {
        0.0
    } else {
        parent_distinct as f64 / parent_total as f64
    };
    let mut parent_key_signal = key_signal(&parent.column, parent_leaf);
    if exact_name_key_credit(e) {
        parent_key_signal = parent_key_signal.max(SEMANTIC_KEY_FLOOR);
    }
    let parent_key_likeness = 0.6 * parent_key_signal + 0.4 * parent_distinct_ratio;

    // Confidence: pair evidence + overlap, GATED by how key-like the parent is. A
    // perfect name/overlap match against a non-key parent (e.g. a boolean) is
    // still low confidence — this is what stops coincidental overlaps. The pair
    // term takes the STRONGER of spelling and shared typing, so neither signal
    // can drag the other down and no new weight is introduced.
    let pair_similarity = name_similarity.max(semantic_similarity);
    let measured = (0.5 * pair_similarity + 0.5 * value_overlap) * parent_key_likeness;
    // What unpicking knew: a parent pointer holds by construction while the
    // parent's key is unique (once it repeats, a join on it fans out, so it
    // is graded as any other join), and a target adds its own term.
    let by_construction = e.unpicked == Some(Unpicked::Parent) && parent_unique;
    let confidence = match e.unpicked {
        Some(Unpicked::Parent) if by_construction => 1.0,
        Some(Unpicked::Parent) => measured,
        Some(Unpicked::Target) => (measured + UNPICKED_TARGET * value_overlap).min(1.0),
        None => measured,
    };

    let semantic_mismatch = semantic_mismatch(child_leaf, parent_leaf);
    let evidence = Evidence {
        name_similarity,
        semantic_similarity,
        value_overlap,
        parent_key_likeness,
        child_semantic_type: child_leaf.map(str::to_string),
        parent_semantic_type: parent_leaf.map(str::to_string),
        semantic_mismatch,
        child_distinct,
        parent_distinct,
        parent_total,
        parent_duplicates: e.parent_duplicates,
        parent_full_total: e.parent_full_total,
        unpicked: e.unpicked,
    };
    let verification = Verification {
        orphan_count,
        child_total,
        parent_unique,
    };

    let (status, reason) = match e.unpicked {
        Some(Unpicked::Parent) if by_construction => (
            EdgeStatus::Accepted,
            format!(
                "unpicked from {}: each of its rows was made from a row there, confidence 1.00",
                parent.table
            ),
        ),
        Some(Unpicked::Parent) => {
            let (status, reason) = assign_status(&verification, confidence);
            let reason = format!(
                "{reason}; unpicked from {}, but its key {} is not unique",
                parent.table, parent.column
            );
            demote_on_mismatch(status, reason, &evidence)
        }
        Some(Unpicked::Target) => {
            let (status, reason) = assign_status(&verification, confidence);
            let reason = format!(
                "{reason}; unpicked from a list of {} values",
                parent.qualified()
            );
            demote_on_mismatch(status, reason, &evidence)
        }
        None => {
            let (status, reason) = assign_status(&verification, confidence);
            demote_on_mismatch(status, reason, &evidence)
        }
    };

    Edge {
        child: e.child.clone(),
        parent: parent.clone(),
        evidence,
        verification,
        confidence,
        status,
        reason,
    }
}

/// A semantic disagreement DEMOTES an accepted edge to `Suggested`. It never
/// prunes and never rejects.
///
/// Pruning is the only shape this feature could take that lets finetype
/// **destroy** a real edge, invisibly — and finetype does mis-type columns in
/// production. A mis-typed column that fails to boost costs a missed edge; one
/// that prunes costs a deleted edge with no trace of what deleted it. Demotion
/// keeps the failure visible, reviewable and recoverable: the edge is still in
/// the descriptor, carrying both types and the reason it was held back.
///
/// The cost is accepted: no candidate-loop savings. Correctness first.
fn demote_on_mismatch(
    status: EdgeStatus,
    reason: String,
    evidence: &Evidence,
) -> (EdgeStatus, String) {
    if !evidence.semantic_mismatch || status != EdgeStatus::Accepted {
        return (status, reason);
    }
    let child = evidence.child_semantic_type.as_deref().unwrap_or("untyped");
    let parent = evidence
        .parent_semantic_type
        .as_deref()
        .unwrap_or("untyped");
    (
        EdgeStatus::Suggested,
        format!(
            "demoted for review: the data verifies but the types disagree \
             (child {child} vs parent {parent}) — {reason}"
        ),
    )
}

/// Status from verification + confidence. Verification is the safety
/// gate: only an integrity-holding edge against a unique parent
/// auto-accepts. The boolean trap is caught because a non-unique parent never
/// reaches Accepted regardless of naming.
fn assign_status(v: &Verification, confidence: f64) -> (EdgeStatus, String) {
    let high = confidence >= CONF_HIGH;
    if v.integrity_holds() && v.parent_unique && high {
        (
            EdgeStatus::Accepted,
            format!(
                "verified: 0 orphans, parent is unique, confidence {:.2} ≥ {:.2}",
                confidence, CONF_HIGH
            ),
        )
    } else if high && (v.integrity_holds() || v.orphan_rate() <= ORPHAN_TOLERANCE) {
        let why = if !v.parent_unique {
            "parent not provably unique"
        } else {
            "minor orphans within tolerance"
        };
        (
            EdgeStatus::Suggested,
            format!(
                "plausible ({why}); surfaced for review — confidence {:.2}",
                confidence
            ),
        )
    } else {
        let why = if v.orphan_rate() > ORPHAN_TOLERANCE {
            format!(
                "{} orphan row(s) ({:.0}%)",
                v.orphan_count,
                v.orphan_rate() * 100.0
            )
        } else {
            format!(
                "confidence {:.2} below {:.2} (coincidental overlap)",
                confidence, CONF_HIGH
            )
        };
        (EdgeStatus::Rejected, format!("rejected: {why}"))
    }
}

// --- Key-likeness, naming and typing -----------------------------------------

/// How key-like a column NAME is: `id` / `*_id` score high.
fn key_name_signal(col: &str) -> f64 {
    let c = col.to_ascii_lowercase();
    if c == "id" {
        1.0
    } else if c.ends_with("_id") || c.ends_with("id") {
        0.85
    } else if c.ends_with("_key") || c.ends_with("code") {
        0.6
    } else {
        0.2
    }
}

/// How key-like a column is: its name spelling, FLOORED by its semantic type.
///
/// `max`, deliberately — a column finetype resolves to an allowlisted identifier
/// is at least as key-like as one merely spelled `*_id`, and a column that is
/// *both* keeps whatever its spelling earned. Spelling can promote; it can never
/// demote. Every existing weight keeps the meaning it had.
///
/// A column finetype declines to type, or types to a leaf that is not on the
/// allowlist, gets no floor at all — exactly today's behaviour. That is the
/// fail-closed property: the worst an unknown type can do here is nothing.
fn key_signal(col: &str, leaf: Option<&str>) -> f64 {
    let name = key_name_signal(col);
    match leaf {
        Some(l) if identifiers::is_identifier_leaf(l) => name.max(SEMANTIC_KEY_FLOOR),
        _ => name,
    }
}

/// Type-agreement between a candidate's two columns, `[0,1]`.
///
/// 1.0 when both resolve to the SAME allowlisted identifier leaf. This is the
/// term that makes the fix generalise: a parent-side floor alone rescues a pair
/// that happens to share a column name, but does nothing for a pair whose names
/// share nothing and whose types share everything — a child column named
/// `entity_ref` pointing at a registry column named `lei`, both holding
/// legal-entity identifiers.
///
/// Note the ceiling this term inherits: it can only fire where finetype
/// *resolves* both columns, so it reaches identifiers that carry structure or
/// check digits and never a bare numeric registry number, whose digits say
/// nothing about what the number counts.
///
/// The bare-`id` exclusion is carried over from [`name_similarity`] and is
/// deliberately absolute: a child column named exactly `id` is its own table's
/// primary key. That is a fact about the column's ROLE, which typing cannot
/// establish — two tables keyed by UUID both have `id` columns, and neither
/// references the other.
pub(crate) fn semantic_similarity(
    child: &ColumnRef,
    child_leaf: Option<&str>,
    parent_leaf: Option<&str>,
) -> f64 {
    if child.column.eq_ignore_ascii_case("id") {
        return 0.0;
    }
    match (child_leaf, parent_leaf) {
        (Some(c), Some(p)) if c == p && identifiers::is_identifier_leaf(c) => 1.0,
        _ => 0.0,
    }
}

/// Whether the two sides carry finetype types that disagree, with at least one
/// of them an allowlisted identifier. Two untyped columns never mismatch, and
/// two columns typed the same never mismatch.
pub(crate) fn semantic_mismatch(child_leaf: Option<&str>, parent_leaf: Option<&str>) -> bool {
    match (child_leaf, parent_leaf) {
        (Some(c), Some(p)) => {
            c != p && (identifiers::is_identifier_leaf(c) || identifiers::is_identifier_leaf(p))
        }
        _ => false,
    }
}

/// Name-similarity signal for a candidate (child → parent), `[0,1]`. Rewards the
/// FK convention `child.<parent_singular>_id` and exact column-name equality.
pub(crate) fn name_similarity(child: &ColumnRef, parent: &ColumnRef) -> f64 {
    let cc = child.column.to_ascii_lowercase();
    // A child column named bare `id` is the table's OWN primary key, not a
    // foreign-key reference. Excluding it stops coincidental surrogate-id overlap
    // (two unrelated tables both keyed 1,2,3) from looking like a verified FK.
    if cc == "id" {
        return 0.0;
    }
    let singular = singularise(&parent.table.to_ascii_lowercase());
    let fk_named = cc == format!("{singular}_id")
        || cc == format!("{}_id", parent.table.to_ascii_lowercase())
        || cc.starts_with(&format!("{singular}_"))
        || cc.starts_with(&singular);
    if fk_named && (cc.ends_with("id") || cc.ends_with("_id")) {
        0.9
    } else if fk_named {
        0.6
    } else if cc == parent.column.to_ascii_lowercase() {
        0.7
    } else {
        0.0
    }
}

/// Naive singulariser: `categories` → `category`, `orders` → `order`.
pub(crate) fn singularise(s: &str) -> String {
    if let Some(stem) = s.strip_suffix("ies") {
        format!("{stem}y")
    } else if let Some(stem) = s.strip_suffix('s') {
        stem.to_string()
    } else {
        s.to_string()
    }
}

/// Double-quote a SQL identifier.
pub(crate) fn quote(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

// --- Renders -----------------------------------------------------------------

use crate::datapackage::{ForeignKey, ForeignKeyReference};

impl Edge {
    /// Build the Frictionless foreignKey entry for this edge, carrying status,
    /// confidence and evidence as custom properties.
    /// An edge out of a table unpicking proposed also carries `unpicked`
    /// (`parent` or `target`); no other edge has the key.
    pub fn to_foreign_key(&self) -> ForeignKey {
        let mut evidence = serde_json::json!({
            "nameSimilarity": round2(self.evidence.name_similarity),
            "semanticSimilarity": round2(self.evidence.semantic_similarity),
            "valueOverlap": round2(self.evidence.value_overlap),
            "parentKeyLikeness": round2(self.evidence.parent_key_likeness),
            "childSemanticType": self.evidence.child_semantic_type,
            "parentSemanticType": self.evidence.parent_semantic_type,
            "semanticMismatch": self.evidence.semantic_mismatch,
            "identifierAllowlistVersion": identifiers::ALLOWLIST_VERSION,
            "parentUnique": self.verification.parent_unique,
            "orphanCount": self.verification.orphan_count,
            "reason": self.reason,
        });
        if let Some(u) = self.evidence.unpicked {
            evidence["unpicked"] = serde_json::Value::from(u.as_str());
        }
        ForeignKey {
            fields: vec![self.child.column.clone()],
            reference: ForeignKeyReference {
                resource: self.parent.table.clone(),
                fields: vec![self.parent.column.clone()],
            },
            status: self.status.as_str().to_string(),
            confidence: round2(self.confidence),
            evidence,
        }
    }

    /// Standard portable constraint DDL for an accepted edge. Emitted in
    /// ALTER form — legible, and accepted by standard SQL engines (Postgres). Note
    /// DuckDB only enforces FKs declared at CREATE-table time, so this artifact is
    /// the reviewable migration, not something dovetail runs.
    pub fn constraint_ddl(&self) -> String {
        let cname = format!("fk_{}_{}", self.child.table, self.child.column);
        format!(
            "ALTER TABLE {} ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({});",
            quote(&self.child.table),
            quote(&cname),
            quote(&self.child.column),
            quote(&self.parent.table),
            quote(&self.parent.column),
        )
    }
}

/// Constraint DDL for every accepted edge, in stable order. Only accepted
/// edges compile.
pub fn constraint_ddl(edges: &[Edge]) -> String {
    let mut accepted: Vec<&Edge> = accepted(edges);
    accepted.sort_by(|a, b| a.child.qualified().cmp(&b.child.qualified()));
    let mut out = String::from("-- Generated by dovetail relate — accepted foreign keys\n");
    for e in accepted {
        out.push_str(&e.constraint_ddl());
        out.push('\n');
    }
    out
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}
