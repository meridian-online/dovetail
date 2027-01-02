//! nested_evidence: what dovetail measures about each nested column, measured
//! inside DuckDB.
//!
//! Every nested place in a session's `src` tables (a `STRUCT`, list, array,
//! `MAP`, `JSON`, `VARIANT` or `UNION` column, and each nested struct field
//! below one, to [`NESTED_MAX_DEPTH`] levels) gets one summary row: its shape,
//! how full it is, how long its lists run, whether its elements point at a
//! table's key, whether its siblings line up with it, and what explains when it
//! is empty. Only these rows leave DuckDB; the proposer that reads them is pure
//! Rust. Measurement reads the session's relations through `SESSION_PREFIX`,
//! so a sampled session measures its sample; only the key a list is matched
//! against is read from its table's full relation there.
//!
//! Elements are read whole up to [`ELEMENT_SAMPLE`] per path; past that they
//! are drawn by a reservoir sample at a fixed seed on one thread. Sampling a
//! long list is ordinary estimation, so it does not set `bounded`.

use std::collections::{BTreeMap, BTreeSet};

use duckdb::Connection;

use crate::evidence::{
    floor_labels, group_by_table, list_columns, measure_counts, profile_labels, with_one_thread,
    EvidenceError, ListedColumn, Session, SESSION_PREFIX,
};
use crate::nested_type::{nested_paths_within, parse_type, path_text, NestedType};
use crate::relate::{quote, semantic_mismatch, type_family, FIELD_SAMPLE_N};
use crate::typing::deterministic_semantic_type;

/// Struct levels walked below a column.
pub const NESTED_MAX_DEPTH: usize = 4;
/// A wider struct is measured as a whole, not per field.
pub const NESTED_MAX_FIELDS: usize = 1000;
/// Elements read per path for overlap and distinct counts; a path holding
/// more is measured on a reservoir sample of this many, and is not `bounded`.
pub const ELEMENT_SAMPLE: u64 = 100_000;
/// The share of rows on which sibling lists must have one length to be
/// parallel.
pub const PARALLEL_MIN_AGREEMENT: f64 = 0.98;
/// Tolerance for comparing measured shares and probabilities with a bound.
const EPS: f64 = 1e-9;

/// The fewest rows filling both of two sibling lists before their lengths can
/// count as agreeing. A row filling one list says nothing of alignment, and
/// short lists agree by chance: two lists of one or two elements match on a
/// row about half the time, so five rows agreeing by chance alone happens
/// about once in thirty-two (0.5^5). Fewer rows align two lists only when
/// every row filling either fills both, and then only when chance agreement
/// is ruled out from the lengths seen (see [`chance_ruled_out`]), or, on at
/// least two rows, when a list of the group makes a table alone (the
/// proposer's call, from [`Lengths::few_aligned_rows`]). One row never
/// aligns.
pub const PARALLEL_MIN_COFILLED_ROWS: i64 = 5;
/// The least share of the rows filling either of two sibling lists that must
/// fill both. Lists storing one list of records column by column are filled
/// together; when most rows fill only one, the lists are independent, and the
/// few rows filling both show nothing about the rest.
pub const PARALLEL_MIN_COFILLED_SHARE: f64 = 0.5;
/// The most sibling lists under one parent compared pair by pair for
/// parallel lengths; past it none of them is compared, and each says so in
/// `bounded`.
pub const PARALLEL_MAX_SIBLINGS: usize = 32;
/// The share of rows a discriminator must explain.
pub const DISCRIMINATOR_MIN_EXPLAINED: f64 = 0.90;
/// The most values a discriminator column may hold.
pub const DISCRIMINATOR_MAX_DISTINCT: i64 = 50;
/// The share of rows on which a path must be empty before a discriminator is
/// looked for.
pub const DISCRIMINATOR_MIN_EMPTY: f64 = 0.20;
/// The overlap a list's best key match needs to be the list's target when
/// sibling lists are grouped.
pub const SIBLING_TARGET_MIN_OVERLAP: f64 = 0.5;
/// The fewest fields a struct of one field type needs before its field names
/// can count as data values.
pub const VALUE_NAMES_MIN_FIELDS: usize = 3;
/// Field names, lower-cased, that hold the key of a key-value element.
pub const KEY_VALUE_KEY_NAMES: &[&str] = &["key", "name", "idtype", "url", "lang"];
/// Field names, lower-cased, that hold the value of a key-value element.
pub const KEY_VALUE_VALUE_NAMES: &[&str] = &["value", "#text", "text"];
/// Field names, lower-cased, a key-value element may carry besides its pair.
pub const KEY_VALUE_EXTRA_NAMES: &[&str] = &["type", "lang"];

/// What kind of nesting a path is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    Struct,
    /// A struct with a `#text` field, as an XML element with attributes lands.
    TextStruct,
    ListScalar,
    ListStruct,
    ListMap,
    /// A list of `JSON`, or of `VARIANT` or `UNION` elements, whose shape varies.
    ListJson,
    ListList,
    Map,
    Json,
    Variant,
    Union,
}

impl Shape {
    pub fn as_str(self) -> &'static str {
        match self {
            Shape::Struct => "struct",
            Shape::TextStruct => "text_struct",
            Shape::ListScalar => "list_scalar",
            Shape::ListStruct => "list_struct",
            Shape::ListMap => "list_map",
            Shape::ListJson => "list_json",
            Shape::ListList => "list_list",
            Shape::Map => "map",
            Shape::Json => "json",
            Shape::Variant => "variant",
            Shape::Union => "union",
        }
    }

    fn of(ty: &NestedType) -> Option<Shape> {
        Some(match ty {
            NestedType::Scalar(_) => return None,
            NestedType::Struct(fields) if fields.iter().any(|(n, _)| n == "#text") => {
                Shape::TextStruct
            }
            NestedType::Struct(_) => Shape::Struct,
            NestedType::List(e) | NestedType::Array(e, _) => match e.as_ref() {
                NestedType::Scalar(_) => Shape::ListScalar,
                NestedType::Struct(_) => Shape::ListStruct,
                NestedType::Map(..) => Shape::ListMap,
                NestedType::Json | NestedType::Variant | NestedType::Union(_) => Shape::ListJson,
                NestedType::List(_) | NestedType::Array(..) => Shape::ListList,
            },
            NestedType::Map(..) => Shape::Map,
            NestedType::Json => Shape::Json,
            NestedType::Variant => Shape::Variant,
            NestedType::Union(_) => Shape::Union,
        })
    }
}

/// How long a list, array or map runs, over its non-empty rows only: `min` is
/// at least 1, and `fixed` ignores rows holding `[]` or an empty map.
#[derive(Debug, Clone, PartialEq)]
pub struct Lengths {
    pub min: i64,
    pub median: f64,
    pub p95: f64,
    pub max: i64,
    pub total_elements: i64,
    /// Distinct non-null elements (a map's keys), for scalar and `JSON`
    /// elements, among those read: a sample of at most [`ELEMENT_SAMPLE`]
    /// elements when the path holds more.
    pub distinct_elements: Option<i64>,
    /// The one length every populated row has, when they share one.
    pub fixed: Option<i64>,
    /// For a map, the share of its populated rows holding its commonest key,
    /// counted over every row, never a sample: near 1 when every row sets one
    /// key, low when each row's keys are its own values. `None` for a list.
    pub top_key_share: Option<f64>,
    /// For a map of `JSON` or `VARIANT` values, the kinds of value its values
    /// hold, sorted, counted over every row: `ARRAY`, `BOOLEAN`, `NUMBER`,
    /// `OBJECT` or `TEXT`. SQL and JSON nulls are no kind. `None` for a list
    /// and for a map of any other values.
    pub value_kinds: Option<Vec<String>>,
    /// For a list that joined its parallel group on fewer than
    /// [`PARALLEL_MIN_COFILLED_ROWS`] rows filling both, with chance agreement
    /// not ruled out: the fewest such rows. A group holding such a list zips
    /// only when one of its lists makes a table alone.
    pub few_aligned_rows: Option<i64>,
    /// Sibling lists whose lengths agree on the rows filling both, but which
    /// are filled together too seldom to count as aligned, sorted.
    pub apart_from: Vec<String>,
}

/// How far a path's distinct values fall inside one table key.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyOverlap {
    pub table: String,
    pub column: String,
    pub matched: i64,
    pub distinct: i64,
    /// `matched / distinct`.
    pub overlap: f64,
    /// Whether the labels of the values and the key do not disagree: FineType's
    /// profile of each in a profiled session, else the floor's.
    pub types_agree: bool,
}

/// A scalar field of a list's element struct that may identify the element.
#[derive(Debug, Clone, PartialEq)]
pub struct InnerId {
    pub field: String,
    /// Filled on every element and distinct across all of them.
    pub unique_overall: bool,
    /// Filled on every element and distinct within each row's list.
    pub unique_in_parent: bool,
    /// The table key its values overlap best, when any value matches.
    pub points_at: Option<KeyOverlap>,
}

/// A list of `{key, value}` elements, measured by key.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyValue {
    pub key_field: String,
    pub value_field: String,
    pub distinct_keys: i64,
    pub max_duplicate_keys_per_row: i64,
    /// The share of distinct keys seen on more than one row.
    pub key_reuse: f64,
    /// The element's other fields (named in [`KEY_VALUE_EXTRA_NAMES`]) that
    /// hold a value in any measured element, in field order: a repack would
    /// drop them.
    pub populated_extras: Vec<String>,
}

/// A sibling scalar column whose value says whether the path is filled.
#[derive(Debug, Clone, PartialEq)]
pub struct Discriminator {
    pub column: String,
    pub explained: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NestedColumnEvidence {
    pub table: String,
    /// The path as plain dotted text, starting with the column.
    pub column_path: String,
    /// The path's type as SQL.
    pub duckdb_type: String,
    pub shape: Shape,
    pub rows: i64,
    /// Non-null rows, and for a list or map non-empty ones; `lengths` is
    /// measured over these rows only.
    pub non_null_rows: i64,
    /// For lists, arrays and maps with a populated row.
    pub lengths: Option<Lengths>,
    /// A list's element, a map's value.
    pub element_type: Option<String>,
    /// A map's key.
    pub key_type: Option<String>,
    /// A struct's, or a list element struct's, `(name, type)`.
    pub fields: Vec<(String, String)>,
    pub all_fields_same_type: bool,
    pub field_names_look_like_values: bool,
    /// True when the path sits beside a scalar `#text` sibling (inside a
    /// `TextStruct`, or in a table with a top-level scalar `#text` column),
    /// as inline XML formatting tags (`<i>`, `<sub>`, `<sup>`, `<math>`) do.
    pub beside_text: bool,
    /// Best first; for scalar lists, `JSON` lists and map keys. Measured on a
    /// sample of at most [`ELEMENT_SAMPLE`] elements when the path holds more.
    pub key_overlaps: Vec<KeyOverlap>,
    /// For a list of structs. Measured on a sample of at most
    /// [`ELEMENT_SAMPLE`] elements when the path holds more.
    pub inner_ids: Vec<InnerId>,
    /// Sibling paths whose lengths agree, self included, sorted; empty when
    /// alone.
    pub parallel_group: Vec<String>,
    /// Sibling lists of one element type and target, self included, sorted;
    /// empty when alone. Lists of scalars or `JSON` group only on a shared
    /// target key; lists of structs or maps also group with no target.
    pub sibling_group: Vec<String>,
    pub key_value: Option<KeyValue>,
    pub discriminator: Option<Discriminator>,
    /// Why measurement stopped short, when it did: a struct wider than
    /// [`NESTED_MAX_FIELDS`], or more sibling lists than
    /// [`PARALLEL_MAX_SIBLINGS`]. A long list read on a sample of its
    /// elements is not bounded.
    pub bounded: Option<String>,
}

/// A table's candidate key: one scalar column, filled and distinct on every row measured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableKey {
    pub table: String,
    pub column: String,
    pub duckdb_type: String,
}

/// Every scalar column of the session's `src` that is filled and distinct on
/// every row of a table with rows, in table and column order. That order is
/// part of the contract: [`crate::unpick::propose`] breaks ties between a
/// table's keys by it.
pub fn table_keys(s: &Session) -> Result<Vec<TableKey>, EvidenceError> {
    let columns = list_columns(s.conn(), "src")?;
    let mut keys = Vec::new();
    for (table, cols) in group_by_table(&columns) {
        let mut scalars = Vec::new();
        for c in cols {
            if !column_type(c)?.is_nested() {
                scalars.push(c);
            }
        }
        if scalars.is_empty() {
            continue;
        }
        let names: Vec<&str> = scalars.iter().map(|c| c.column.as_str()).collect();
        let counts = measure_counts(s.conn(), SESSION_PREFIX, table, &names)?;
        for (c, (rows, non_null, distinct)) in scalars.into_iter().zip(counts) {
            if rows > 0 && non_null == rows && distinct == rows {
                keys.push(TableKey {
                    table: c.table.clone(),
                    column: c.column.clone(),
                    duckdb_type: c.duckdb_type.clone(),
                });
            }
        }
    }
    Ok(keys)
}

/// Measure every nested path of every table of `src`, sorted by (table, column_path), and
/// write the rows to `memory.nested_evidence`. Empty when `src` has no nested column.
pub fn nested_evidence(
    s: &Session,
    keys: &[TableKey],
) -> Result<Vec<NestedColumnEvidence>, EvidenceError> {
    let out = measure_nested(s, keys, None)?;
    write_nested_evidence(s, &out)?;
    Ok(out)
}

/// As [`nested_evidence`], without writing `memory.nested_evidence`, and over
/// only the tables `only` names when it is given (every table's keys are still
/// candidates for overlap). In a sampled session a key's values are read from
/// its table's full relation, so a list drawn from a sample of its parent is
/// matched against the whole key rather than a sample of it.
pub fn measure_nested(
    s: &Session,
    keys: &[TableKey],
    only: Option<&BTreeSet<String>>,
) -> Result<Vec<NestedColumnEvidence>, EvidenceError> {
    let columns = list_columns(s.conn(), "src")?;
    let key_relations = keys
        .iter()
        .map(|k| {
            let relation = match s.sampled().and(s.full_relation(&k.table)) {
                Some(full) => full.to_string(),
                None => format!("{SESSION_PREFIX}{}", quote(&k.table)),
            };
            (k.table.clone(), relation)
        })
        .collect();
    let mut measurer = Measurer {
        conn: s.conn(),
        keys,
        key_relations,
        key_labels: BTreeMap::new(),
        profiled: s.is_profiled(),
    };
    let mut out = Vec::new();
    for (table, cols) in group_by_table(&columns) {
        if only.is_some_and(|only| !only.contains(table)) {
            continue;
        }
        let typed = cols
            .iter()
            .map(|c| Ok((c, column_type(c)?)))
            .collect::<Result<Vec<_>, EvidenceError>>()?;
        let probes = probes_of(&typed);
        if !probes.is_empty() {
            out.extend(measurer.table(table, &typed, &probes)?);
        }
    }
    out.sort_by(|a, b| (&a.table, &a.column_path).cmp(&(&b.table, &b.column_path)));
    Ok(out)
}

/// Replace `memory.nested_evidence` with `rows`.
pub fn write_nested(s: &Session, rows: &[NestedColumnEvidence]) -> Result<(), EvidenceError> {
    write_nested_evidence(s, rows)
}

/// A column's type. One that cannot be parsed (nested deeper than
/// [`crate::nested_type::MAX_TYPE_DEPTH`]) is taken as a plain value, not
/// nested, so it is measured as nothing and carried through as it is.
fn column_type(c: &ListedColumn) -> Result<NestedType, EvidenceError> {
    Ok(parse_type(&c.duckdb_type).unwrap_or_else(|_| NestedType::Scalar(c.duckdb_type.clone())))
}

/// One nested path of a table, ready to measure.
struct Probe {
    path: Vec<String>,
    ty: NestedType,
    shape: Shape,
    /// The path as SQL over the table aliased `t`.
    expr: String,
}

impl Probe {
    fn parent(&self) -> &[String] {
        &self.path[..self.path.len() - 1]
    }

    fn is_list(&self) -> bool {
        matches!(self.ty, NestedType::List(_) | NestedType::Array(..))
    }

    /// The length of a list, array or map value.
    fn length_sql(&self) -> Option<String> {
        match self.ty {
            NestedType::List(_) | NestedType::Array(..) => {
                Some(format!("CAST(len({}) AS BIGINT)", self.expr))
            }
            NestedType::Map(..) => Some(format!("CAST(cardinality({}) AS BIGINT)", self.expr)),
            _ => None,
        }
    }

    /// Whether the row's value is filled: non-null, and for a list or map
    /// non-empty. Never NULL.
    fn present_sql(&self) -> String {
        match self.length_sql() {
            Some(len) => format!("({} IS NOT NULL AND {len} > 0)", self.expr),
            None => format!("({} IS NOT NULL)", self.expr),
        }
    }

    /// The element struct's or the struct's own fields.
    fn fields(&self) -> &[(String, NestedType)] {
        match &self.ty {
            NestedType::Struct(fields) => fields,
            NestedType::List(e) | NestedType::Array(e, _) => match e.as_ref() {
                NestedType::Struct(fields) => fields,
                _ => &[],
            },
            _ => &[],
        }
    }
}

/// The nested paths of a table's columns, outermost first, not walking below
/// a struct wider than [`NESTED_MAX_FIELDS`].
fn probes_of(columns: &[(&ListedColumn, NestedType)]) -> Vec<Probe> {
    let mut probes = Vec::new();
    for (c, ty) in columns {
        for p in nested_paths_within(&c.column, ty, NESTED_MAX_DEPTH, NESTED_MAX_FIELDS) {
            let Some(shape) = Shape::of(&p.ty) else {
                continue;
            };
            probes.push(Probe {
                expr: member_sql(&p.path),
                path: p.path,
                ty: p.ty,
                shape,
            });
        }
    }
    probes
}

/// A column or struct member as SQL over the table aliased `t`.
fn member_sql(path: &[String]) -> String {
    let mut sql = format!("t.{}", quote(&path[0]));
    for field in &path[1..] {
        sql = format!("struct_extract({sql}, {})", text_literal(field));
    }
    sql
}

fn from_sql(table: &str) -> String {
    format!("{SESSION_PREFIX}{} AS t", quote(table))
}

/// Whether `path` sits beside a scalar `#text` sibling: either the table
/// holds a top-level scalar `#text` column (such as a table unpicked from a
/// list of mixed-content XML elements), or a strict ancestor struct along
/// `path` holds a scalar `#text` field (such as inline tags inside an XML
/// `ArticleTitle`).
fn is_beside_text(columns: &[(&ListedColumn, NestedType)], path: &[String]) -> bool {
    if columns
        .iter()
        .any(|(c, ty)| c.column == "#text" && !ty.is_nested())
    {
        return true;
    }
    if path.len() < 2 {
        return false;
    }
    let Some((_, ty)) = columns.iter().find(|(c, _)| c.column == path[0]) else {
        return false;
    };
    let mut ty = ty;
    for segment in &path[1..] {
        let NestedType::Struct(fields) = ty else {
            return false;
        };
        if fields
            .iter()
            .any(|(name, field_ty)| name == "#text" && !field_ty.is_nested())
        {
            return true;
        }
        let Some((_, next)) = fields.iter().find(|(name, _)| name == segment) else {
            return false;
        };
        ty = next;
    }
    false
}

fn text_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// Where a path's elements are held while it is measured.
const ELEMENTS: &str = "temp.main.nested_elements";

/// What one table-wide query measured about one path.
struct Counted {
    populated: i64,
    lengths: Option<Lengths>,
}

/// How two sibling lists' lengths compare across a table's rows.
struct PairCounts {
    /// Rows where both are non-null and one is non-empty.
    compared: i64,
    /// Of those, rows where their lengths agree.
    agree: i64,
    /// Rows where both are non-empty.
    cofilled: i64,
    /// Rows where either is non-empty.
    either: i64,
}

/// How far two sibling lists' lengths show them aligned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Alignment {
    /// Lengths disagree, or nothing was compared.
    None,
    /// Lengths agree where both are filled, but too few rows fill both.
    Apart,
    /// Aligned on fewer than [`PARALLEL_MIN_COFILLED_ROWS`] rows, chance not
    /// ruled out: the proposer zips them only beside a list that makes a
    /// table alone.
    Few,
    /// Aligned.
    Full,
}

impl PairCounts {
    /// Whether the lists' lengths agree on at least
    /// [`PARALLEL_MIN_AGREEMENT`] of the rows compared.
    fn agree(&self) -> bool {
        self.compared > 0 && share(self.agree, self.compared) >= PARALLEL_MIN_AGREEMENT
    }

    /// How aligned the lists are, given `chance`, the probability that two
    /// independent lists with the lengths seen on the rows filling both agree
    /// on one row. Their lengths must agree. Aligned when at least
    /// [`PARALLEL_MIN_COFILLED_ROWS`] rows fill both and they are at least
    /// [`PARALLEL_MIN_COFILLED_SHARE`] of the rows filling either. Below that,
    /// every row filling either must fill both: then aligned when
    /// [`chance_ruled_out`], and otherwise, on two or more rows,
    /// [`Alignment::Few`].
    fn alignment(&self, chance: f64) -> Alignment {
        if !self.agree() {
            return Alignment::None;
        }
        let together = share(self.cofilled, self.either) >= PARALLEL_MIN_COFILLED_SHARE;
        if together && self.cofilled >= PARALLEL_MIN_COFILLED_ROWS {
            return Alignment::Full;
        }
        // Below the minimum, every row filling either list must fill both.
        if self.cofilled < self.either {
            Alignment::Apart
        } else if chance_ruled_out(chance, self.cofilled) {
            Alignment::Full
        } else if self.cofilled >= 2 {
            Alignment::Few
        } else {
            Alignment::Apart
        }
    }
}

/// Whether agreement on `rows` rows, each agreeing by chance with probability
/// `chance`, is unlikely to be chance: `chance^rows` at most the
/// `0.5^PARALLEL_MIN_COFILLED_ROWS` the constant's reasoning accepts. One row
/// never qualifies: its lengths are the only ones seen, so they show nothing.
pub fn chance_ruled_out(chance: f64, rows: i64) -> bool {
    let bound = 0.5_f64.powi(PARALLEL_MIN_COFILLED_ROWS as i32);
    rows >= 2 && chance.powi(rows as i32) <= bound + EPS
}

/// A table's rows, what each path counted, and how each pair of sibling
/// lists compares.
type TableCounts = (i64, Vec<Counted>, Vec<PairCounts>);

/// Sibling lists group by parent path, element type and target key.
type SiblingKey<'a> = (&'a [String], Option<String>, Option<(String, String)>);

struct Measurer<'a> {
    conn: &'a Connection,
    keys: &'a [TableKey],
    /// Where each key's table is read from, by table name.
    key_relations: BTreeMap<String, String>,
    /// The label of each key column, by `(table, column)`.
    key_labels: BTreeMap<(String, String), Option<String>>,
    /// Whether labels are FineType's profile rather than the floor's.
    profiled: bool,
}

impl Measurer<'_> {
    fn table(
        &mut self,
        table: &str,
        columns: &[(&ListedColumn, NestedType)],
        probes: &[Probe],
    ) -> Result<Vec<NestedColumnEvidence>, EvidenceError> {
        let mut lists_under: BTreeMap<&[String], usize> = BTreeMap::new();
        for p in probes.iter().filter(|p| p.is_list()) {
            *lists_under.entry(p.parent()).or_default() += 1;
        }
        let too_many = |p: &Probe| lists_under[p.parent()] > PARALLEL_MAX_SIBLINGS;
        let pairs: Vec<(usize, usize)> = (0..probes.len())
            .flat_map(|i| (i + 1..probes.len()).map(move |j| (i, j)))
            .filter(|&(i, j)| {
                probes[i].is_list()
                    && probes[j].is_list()
                    && probes[i].parent() == probes[j].parent()
                    && !too_many(&probes[i])
            })
            .collect();
        let (rows, counted, agreement) = self.count(table, probes, &pairs)?;

        let mut out = Vec::with_capacity(probes.len());
        for (p, counted) in probes.iter().zip(counted) {
            let mut ev = self.path(table, columns, p, rows, counted)?;
            if p.is_list() && too_many(p) {
                let reason = format!(
                    "{} sibling lists, over the {PARALLEL_MAX_SIBLINGS} compared for parallel \
                     lengths: not compared",
                    lists_under[p.parent()]
                );
                ev.bounded = Some(match ev.bounded.take() {
                    Some(earlier) => format!("{earlier}; {reason}"),
                    None => reason,
                });
            }
            out.push(ev);
        }

        let mut groups = Groups::new(probes.len());
        let mut few: BTreeMap<usize, i64> = BTreeMap::new();
        let mut apart: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        for (&(i, j), counts) in pairs.iter().zip(agreement) {
            // Chance is measured only where it can decide: an agreeing pair
            // filled together on two or more rows but fewer than the minimum,
            // every row filling either filling both.
            let chance = if counts.agree()
                && counts.cofilled >= 2
                && counts.cofilled < PARALLEL_MIN_COFILLED_ROWS
                && counts.cofilled == counts.either
            {
                self.chance(table, &probes[i], &probes[j])?
            } else {
                1.0
            };
            match counts.alignment(chance) {
                Alignment::Full => groups.join(i, j),
                Alignment::Few => {
                    groups.join(i, j);
                    for k in [i, j] {
                        let rows = few.entry(k).or_insert(counts.cofilled);
                        *rows = (*rows).min(counts.cofilled);
                    }
                }
                Alignment::Apart => {
                    apart.entry(i).or_default().push(out[j].column_path.clone());
                    apart.entry(j).or_default().push(out[i].column_path.clone());
                }
                Alignment::None => {}
            }
        }
        for (i, group) in groups.members() {
            out[i].parallel_group = group.iter().map(|&k| out[k].column_path.clone()).sorted();
        }
        for (i, rows) in few {
            if let Some(lengths) = out[i].lengths.as_mut() {
                lengths.few_aligned_rows = Some(rows);
            }
        }
        for (i, others) in apart {
            if let Some(lengths) = out[i].lengths.as_mut() {
                lengths.apart_from = others.into_iter().sorted();
            }
        }

        let mut siblings: BTreeMap<SiblingKey, Vec<usize>> = BTreeMap::new();
        for (i, p) in probes.iter().enumerate().filter(|(_, p)| p.is_list()) {
            let target = out[i]
                .key_overlaps
                .first()
                .filter(|k| k.overlap >= SIBLING_TARGET_MIN_OVERLAP)
                .map(|k| (k.table.clone(), k.column.clone()));
            // Lists of records group on their element type alone; lists of
            // values only when they point at one key.
            let records = matches!(p.shape, Shape::ListStruct | Shape::ListMap);
            if !records && target.is_none() {
                continue;
            }
            siblings
                .entry((p.parent(), out[i].element_type.clone(), target))
                .or_default()
                .push(i);
        }
        for group in siblings.into_values().filter(|g| g.len() > 1) {
            let names = group.iter().map(|&k| out[k].column_path.clone()).sorted();
            for &i in &group {
                out[i].sibling_group = names.clone();
            }
        }
        Ok(out)
    }

    /// One query over the table: its rows, each path's populated rows and
    /// lengths, and for each pair of sibling lists the rows where both are
    /// non-null and one is non-empty, of those the rows where their lengths
    /// agree, and the rows filling both and filling either.
    fn count(
        &self,
        table: &str,
        probes: &[Probe],
        pairs: &[(usize, usize)],
    ) -> Result<TableCounts, EvidenceError> {
        let mut select = vec!["count(*)".to_string()];
        for p in probes {
            let present = p.present_sql();
            select.push(format!("count(*) FILTER (WHERE {present})"));
            if let Some(len) = p.length_sql() {
                let only = format!("FILTER (WHERE {present})");
                select.push(format!("min({len}) {only}"));
                select.push(format!("CAST(median({len}) {only} AS DOUBLE)"));
                select.push(format!("CAST(quantile_cont({len}, 0.95) {only} AS DOUBLE)"));
                select.push(format!("max({len}) {only}"));
                select.push(format!("CAST(sum({len}) {only} AS BIGINT)"));
            }
        }
        for &(i, j) in pairs {
            let (a, b) = (&probes[i], &probes[j]);
            let (la, lb) = (a.length_sql().unwrap(), b.length_sql().unwrap());
            let both = format!(
                "{} IS NOT NULL AND {} IS NOT NULL AND ({la} > 0 OR {lb} > 0)",
                a.expr, b.expr
            );
            select.push(format!("count(*) FILTER (WHERE {both})"));
            select.push(format!("count(*) FILTER (WHERE {both} AND {la} = {lb})"));
            let (pa, pb) = (a.present_sql(), b.present_sql());
            select.push(format!("count(*) FILTER (WHERE {pa} AND {pb})"));
            select.push(format!("count(*) FILTER (WHERE {pa} OR {pb})"));
        }
        let sql = format!("SELECT {} FROM {}", select.join(", "), from_sql(table));
        Ok(self.conn.query_row(&sql, [], |r| {
            let rows: i64 = r.get(0)?;
            let mut at = 1;
            let mut counted = Vec::with_capacity(probes.len());
            for p in probes {
                let populated: i64 = r.get(at)?;
                at += 1;
                let mut lengths = None;
                if p.length_sql().is_some() {
                    let min: Option<i64> = r.get(at)?;
                    let median: Option<f64> = r.get(at + 1)?;
                    let p95: Option<f64> = r.get(at + 2)?;
                    let max: Option<i64> = r.get(at + 3)?;
                    let total: Option<i64> = r.get(at + 4)?;
                    at += 5;
                    if let (Some(min), Some(median), Some(p95), Some(max), Some(total)) =
                        (min, median, p95, max, total)
                    {
                        lengths = Some(Lengths {
                            min,
                            median,
                            p95,
                            max,
                            total_elements: total,
                            distinct_elements: None,
                            fixed: (min == max).then_some(min),
                            top_key_share: None,
                            value_kinds: None,
                            few_aligned_rows: None,
                            apart_from: Vec::new(),
                        });
                    }
                }
                counted.push(Counted { populated, lengths });
            }
            let mut agreement = Vec::with_capacity(pairs.len());
            for _ in pairs {
                agreement.push(PairCounts {
                    compared: r.get(at)?,
                    agree: r.get(at + 1)?,
                    cofilled: r.get(at + 2)?,
                    either: r.get(at + 3)?,
                });
                at += 4;
            }
            Ok((rows, counted, agreement))
        })?)
    }

    /// Everything about one path but its sibling groups.
    fn path(
        &mut self,
        table: &str,
        columns: &[(&ListedColumn, NestedType)],
        p: &Probe,
        rows: i64,
        counted: Counted,
    ) -> Result<NestedColumnEvidence, EvidenceError> {
        let fields: Vec<(String, String)> = p
            .fields()
            .iter()
            .map(|(n, t)| (n.clone(), t.to_sql()))
            .collect();
        let same_type = match &p.ty {
            NestedType::Map(..) => true,
            _ => !fields.is_empty() && fields.iter().all(|(_, t)| *t == fields[0].1),
        };
        let looks_like_values = match &p.ty {
            NestedType::Map(..) => true,
            NestedType::Struct(f) => same_type && names_look_like_values(f),
            _ => false,
        };
        let (element_type, key_type) = match &p.ty {
            NestedType::List(e) | NestedType::Array(e, _) => (Some(e.to_sql()), None),
            NestedType::Map(k, v) => (Some(v.to_sql()), Some(k.to_sql())),
            _ => (None, None),
        };
        let mut ev = NestedColumnEvidence {
            table: table.to_string(),
            column_path: path_text(&p.path),
            duckdb_type: p.ty.to_sql(),
            shape: p.shape,
            rows,
            non_null_rows: counted.populated,
            lengths: counted.lengths,
            element_type,
            key_type,
            fields,
            all_fields_same_type: same_type,
            field_names_look_like_values: looks_like_values,
            beside_text: is_beside_text(columns, &p.path),
            key_overlaps: Vec::new(),
            inner_ids: Vec::new(),
            parallel_group: Vec::new(),
            sibling_group: Vec::new(),
            key_value: None,
            discriminator: None,
            bounded: None,
        };
        let mut bounded = Vec::new();
        let width = p.fields().len();
        if width > NESTED_MAX_FIELDS {
            bounded.push(format!(
                "a struct of {width} fields, over the {NESTED_MAX_FIELDS} measured one by one"
            ));
        }
        let total = ev.lengths.as_ref().map_or(0, |l| l.total_elements);
        if total > 0 {
            let sampled = total > i64::try_from(ELEMENT_SAMPLE).unwrap_or(i64::MAX);
            self.elements(table, p, sampled, width <= NESTED_MAX_FIELDS, &mut ev)?;
        }
        if let (NestedType::Map(_, value), Some(lengths)) = (&p.ty, ev.lengths.as_mut()) {
            let (top, kinds) = self.map_keys_and_kinds(table, p, value)?;
            lengths.top_key_share = Some(share(top, counted.populated));
            lengths.value_kinds = kinds;
        }
        ev.discriminator = self.discriminator(table, columns, p, rows, counted.populated)?;
        ev.bounded = (!bounded.is_empty()).then(|| bounded.join("; "));
        Ok(ev)
    }

    /// The probability that two independent lists with the lengths `a` and
    /// `b` have on the rows filling both agree on one row: the sum over each
    /// length of its share among `a`'s lengths times its share among `b`'s.
    fn chance(&self, table: &str, a: &Probe, b: &Probe) -> Result<f64, EvidenceError> {
        let (la, lb) = (a.length_sql().unwrap(), b.length_sql().unwrap());
        let both = format!("{} AND {}", a.present_sql(), b.present_sql());
        let sql = format!(
            "WITH l AS (SELECT {la} AS la, {lb} AS lb FROM {} WHERE {both}),
                  pa AS (SELECT la AS n, count(*) / (SELECT count(*) FROM l) AS p FROM l GROUP BY la),
                  pb AS (SELECT lb AS n, count(*) / (SELECT count(*) FROM l) AS p FROM l GROUP BY lb)
             SELECT CAST(coalesce(sum(pa.p * pb.p), 1.0) AS DOUBLE) FROM pa JOIN pb USING (n)",
            from_sql(table)
        );
        Ok(self.conn.query_row(&sql, [], |r| r.get(0))?)
    }

    /// For a map: how many rows hold its commonest key, and for `JSON` or
    /// `VARIANT` values how many kinds of value it holds. Both read every row,
    /// not the element sample, so a key on every row reads as on every row
    /// however many entries the map holds. Numbers of any width count as one
    /// kind.
    fn map_keys_and_kinds(
        &self,
        table: &str,
        p: &Probe,
        value: &NestedType,
    ) -> Result<(i64, Option<Vec<String>>), EvidenceError> {
        let from = from_sql(table);
        let top: i64 = self.conn.query_row(
            &format!(
                "SELECT coalesce(max(n), 0) FROM
                    (SELECT k, count(*) AS n FROM
                        (SELECT unnest(list_distinct(map_keys({}))) AS k FROM {from})
                     GROUP BY k)",
                p.expr
            ),
            [],
            |r| r.get(0),
        )?;
        if !matches!(value, NestedType::Json | NestedType::Variant) {
            return Ok((top, None));
        }
        let sql = format!(
            "SELECT DISTINCT CASE
                    WHEN k IN ('BIGINT', 'UBIGINT', 'DOUBLE') THEN 'NUMBER'
                    WHEN k = 'VARCHAR' THEN 'TEXT'
                    ELSE k END AS kind
             FROM (SELECT json_type(CAST(v AS JSON)) AS k FROM
                      (SELECT unnest(map_values({})) AS v FROM {from})
                   WHERE v IS NOT NULL)
             WHERE k <> 'NULL'
             ORDER BY kind",
            p.expr
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let kinds = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok((top, Some(kinds)))
    }

    /// Hold the path's non-null elements (a map's keys) in [`ELEMENTS`] with
    /// their row's number, then measure them.
    fn elements(
        &mut self,
        table: &str,
        p: &Probe,
        sampled: bool,
        per_field: bool,
        ev: &mut NestedColumnEvidence,
    ) -> Result<(), EvidenceError> {
        let (values, family) = match (&p.ty, p.shape) {
            (NestedType::Map(k, _), _) => (Some("e".to_string()), family_of(k)),
            (NestedType::List(e) | NestedType::Array(e, _), Shape::ListScalar) => {
                (Some("e".to_string()), family_of(e))
            }
            (NestedType::List(e) | NestedType::Array(e, _), Shape::ListJson)
                if **e == NestedType::Json =>
            {
                (
                    Some(
                        "CASE WHEN json_type(e) = 'VARCHAR' THEN json_extract_string(e, '$') \
                         ELSE json_keys(e)[1] END"
                            .to_string(),
                    ),
                    "text",
                )
            }
            (_, Shape::ListStruct) if per_field => (None, "other"),
            _ => return Ok(()),
        };
        let source = match p.ty {
            NestedType::Map(..) => format!("map_keys({})", p.expr),
            _ => p.expr.clone(),
        };
        let sample = if sampled {
            format!(" USING SAMPLE reservoir({ELEMENT_SAMPLE} ROWS) REPEATABLE (42)")
        } else {
            String::new()
        };
        let create = format!(
            "CREATE OR REPLACE TEMP TABLE nested_elements AS
             WITH p AS (SELECT row_number() OVER () AS r, {source} AS l FROM {from}),
                  el AS (SELECT r, unnest(l) AS e FROM p),
                  kept AS (SELECT r, e FROM el WHERE e IS NOT NULL)
             SELECT r, e FROM kept{sample}",
            from = from_sql(table)
        );
        if sampled {
            with_one_thread(self.conn, |conn| Ok(conn.execute_batch(&create)?))?;
        } else {
            self.conn.execute_batch(&create)?;
        }
        let measured = self.measure_elements(p, values.as_deref(), family, ev);
        let dropped = self
            .conn
            .execute_batch(&format!("DROP TABLE IF EXISTS {ELEMENTS}"));
        measured?;
        dropped?;
        Ok(())
    }

    fn measure_elements(
        &mut self,
        p: &Probe,
        values: Option<&str>,
        family: &str,
        ev: &mut NestedColumnEvidence,
    ) -> Result<(), EvidenceError> {
        if let Some(v) = values {
            let header = p.path.last().map_or("", String::as_str);
            let (distinct, overlaps) =
                self.overlaps(&format!("SELECT {v} AS v FROM {ELEMENTS}"), header, family)?;
            if let Some(lengths) = ev.lengths.as_mut() {
                lengths.distinct_elements = Some(distinct);
            }
            ev.key_overlaps = overlaps;
            return Ok(());
        }
        let fields = p.fields();
        for (name, ty) in fields {
            let family = family_of(ty);
            if family != "int" && family != "text" {
                continue;
            }
            if let Some(id) = self.inner_id(name, family)? {
                ev.inner_ids.push(id);
            }
        }
        if let Some((key, value)) = key_value_fields(fields) {
            let extras: Vec<&str> = fields
                .iter()
                .map(|(n, _)| n.as_str())
                .filter(|n| *n != key && *n != value)
                .collect();
            ev.key_value = Some(self.key_value(&key, &value, &extras)?);
        }
        Ok(())
    }

    /// Whether an element field is unique overall or within its row, and the
    /// key it points at; `None` when it is none of these.
    fn inner_id(&mut self, field: &str, family: &str) -> Result<Option<InnerId>, EvidenceError> {
        let v = format!("struct_extract(e, {})", text_literal(field));
        let sql = format!(
            "WITH f AS (SELECT r, {v} AS v FROM {ELEMENTS})
             SELECT count(*), count(v), count(DISTINCT v),
                    (SELECT coalesce(bool_and(n = d), false) FROM
                        (SELECT count(*) AS n, count(DISTINCT v) AS d FROM f GROUP BY r))
             FROM f"
        );
        // A key is on every element: a NULL anywhere, in the whole or in one
        // parent's list, rules the field out, however distinct the rest.
        let (elements, filled, distinct, in_parent): (i64, i64, i64, bool) =
            self.conn.query_row(&sql, [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?;
        let unique_overall = filled > 0 && filled == elements && filled == distinct;
        let (_, overlaps) =
            self.overlaps(&format!("SELECT {v} AS v FROM {ELEMENTS}"), field, family)?;
        let points_at = overlaps.into_iter().next();
        Ok(
            (unique_overall || in_parent || points_at.is_some()).then(|| InnerId {
                field: field.to_string(),
                unique_overall,
                unique_in_parent: in_parent,
                points_at,
            }),
        )
    }

    fn key_value(
        &self,
        key: &str,
        value: &str,
        extras: &[&str],
    ) -> Result<KeyValue, EvidenceError> {
        let sql = format!(
            "WITH kv AS (SELECT r, struct_extract(e, {k}) AS k FROM {ELEMENTS}),
                  kept AS (SELECT r, k FROM kv WHERE k IS NOT NULL)
             SELECT (SELECT count(DISTINCT k) FROM kept),
                    (SELECT coalesce(max(n), 0) FROM
                        (SELECT count(*) AS n FROM kept GROUP BY r, k)),
                    (SELECT count(*) FROM
                        (SELECT k FROM kept GROUP BY k HAVING count(DISTINCT r) > 1))",
            k = text_literal(key)
        );
        let (distinct_keys, max_duplicate, reused): (i64, i64, i64) =
            self.conn
                .query_row(&sql, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        let mut populated_extras = Vec::new();
        if !extras.is_empty() {
            let counts: Vec<String> = extras
                .iter()
                .map(|f| format!("count(struct_extract(e, {}))", text_literal(f)))
                .collect();
            let filled: Vec<i64> = self.conn.query_row(
                &format!("SELECT {} FROM {ELEMENTS}", counts.join(", ")),
                [],
                |r| (0..extras.len()).map(|i| r.get(i)).collect(),
            )?;
            populated_extras = extras
                .iter()
                .zip(filled)
                .filter(|(_, n)| *n > 0)
                .map(|(f, _)| f.to_string())
                .collect();
        }
        Ok(KeyValue {
            key_field: key.to_string(),
            value_field: value.to_string(),
            distinct_keys,
            max_duplicate_keys_per_row: max_duplicate,
            key_reuse: share(reused, distinct_keys),
            populated_extras,
        })
    }

    /// The distinct non-null values of `values` (a query yielding `v`), and
    /// how many of them each table key of `family` holds, best first; keys
    /// holding none are left out. Only text and integer families are compared.
    /// `header` is the name the values go by, FineType's hint.
    fn overlaps(
        &mut self,
        values: &str,
        header: &str,
        family: &str,
    ) -> Result<(i64, Vec<KeyOverlap>), EvidenceError> {
        let keys: Vec<&TableKey> = if family == "int" || family == "text" {
            self.keys
                .iter()
                .filter(|k| type_family(&k.duckdb_type) == family)
                .collect()
        } else {
            Vec::new()
        };
        let mut select = vec!["(SELECT count(*) FROM d)".to_string()];
        for k in &keys {
            select.push(format!(
                "(SELECT count(*) FROM d WHERE v IN (SELECT {} FROM {}))",
                quote(&k.column),
                self.key_relations[&k.table]
            ));
        }
        let sql = format!(
            "WITH d AS (SELECT DISTINCT v FROM ({values}) WHERE v IS NOT NULL) SELECT {}",
            select.join(", ")
        );
        let counts: Vec<i64> = self
            .conn
            .query_row(&sql, [], |r| (0..=keys.len()).map(|i| r.get(i)).collect())?;
        let distinct = counts[0];
        let matched: Vec<(&TableKey, i64)> = keys
            .into_iter()
            .zip(counts[1..].iter().copied())
            .filter(|&(_, m)| m > 0)
            .collect();
        if matched.is_empty() {
            return Ok((distinct, Vec::new()));
        }
        let label = self.values_label(values, header)?;
        let mut overlaps = Vec::with_capacity(matched.len());
        for (k, m) in matched {
            let key_label = self.key_label(k)?;
            overlaps.push(KeyOverlap {
                table: k.table.clone(),
                column: k.column.clone(),
                matched: m,
                distinct,
                overlap: share(m, distinct),
                types_agree: !semantic_mismatch(label.as_deref(), key_label.as_deref()),
            });
        }
        overlaps.sort_by(|a, b| {
            b.overlap
                .total_cmp(&a.overlap)
                .then(b.matched.cmp(&a.matched))
                .then_with(|| (&a.table, &a.column).cmp(&(&b.table, &b.column)))
        });
        Ok((distinct, overlaps))
    }

    /// The label of the first distinct values of `values`, in order.
    fn values_label(&self, values: &str, header: &str) -> Result<Option<String>, EvidenceError> {
        let sample = format!(
            "SELECT CAST(v AS VARCHAR) AS v FROM
                (SELECT DISTINCT v FROM ({values}) WHERE v IS NOT NULL)
             ORDER BY 1 LIMIT {FIELD_SAMPLE_N}"
        );
        if self.profiled {
            let sql = format!(
                "SELECT struct_extract(finetype_profile(v, {}), 'type') FROM ({sample})",
                text_literal(header)
            );
            let label: Option<String> =
                with_one_thread(
                    self.conn,
                    |conn| Ok(conn.query_row(&sql, [], |r| r.get(0))?),
                )?;
            return Ok(label.filter(|l| l != "unknown"));
        }
        let mut stmt = self.conn.prepare(&sample)?;
        let sample = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<duckdb::Result<Vec<_>>>()?;
        Ok(deterministic_semantic_type(&sample))
    }

    fn key_label(&mut self, k: &TableKey) -> Result<Option<String>, EvidenceError> {
        let id = (k.table.clone(), k.column.clone());
        if let Some(label) = self.key_labels.get(&id) {
            return Ok(label.clone());
        }
        let column = [k.column.as_str()];
        let labels = if self.profiled {
            with_one_thread(self.conn, |conn| {
                profile_labels(conn, SESSION_PREFIX, &k.table, &column)
            })?
        } else {
            floor_labels(self.conn, SESSION_PREFIX, &k.table, &column)?
        };
        let label = labels.into_iter().next().flatten();
        self.key_labels.insert(id, label.clone());
        Ok(label)
    }

    /// The sibling scalar whose values best explain whether `p` is filled,
    /// when the path is empty on at least [`DISCRIMINATOR_MIN_EMPTY`] of rows.
    /// A candidate holds 2 to [`DISCRIMINATOR_MAX_DISTINCT`] values and
    /// repeats one, and must explain more rows than the path's own majority
    /// does with no discriminator.
    fn discriminator(
        &self,
        table: &str,
        columns: &[(&ListedColumn, NestedType)],
        p: &Probe,
        rows: i64,
        populated: i64,
    ) -> Result<Option<Discriminator>, EvidenceError> {
        let empty = rows - populated;
        if rows == 0 || (empty as f64) < DISCRIMINATOR_MIN_EMPTY * rows as f64 {
            return Ok(None);
        }
        let candidates = sibling_scalars(columns, p.parent());
        if candidates.is_empty() {
            return Ok(None);
        }
        let mut select = Vec::new();
        for c in &candidates {
            let c = member_sql(c);
            select.push(format!("count(DISTINCT {c})"));
            select.push(format!("count({c})"));
        }
        let sql = format!("SELECT {} FROM {}", select.join(", "), from_sql(table));
        let counts: Vec<(i64, i64)> = self.conn.query_row(&sql, [], |r| {
            (0..candidates.len())
                .map(|i| Ok((r.get(2 * i)?, r.get(2 * i + 1)?)))
                .collect()
        })?;
        let baseline = share(populated.max(empty), rows);
        let present = p.present_sql();
        let mut best: Option<(f64, i64, String)> = None;
        for (c, (distinct, filled)) in candidates.iter().zip(counts) {
            if !(2..=DISCRIMINATOR_MAX_DISTINCT).contains(&distinct) || distinct >= filled {
                continue;
            }
            let sql = format!(
                "SELECT CAST(coalesce(sum(greatest(f, n - f)), 0) AS BIGINT) FROM
                    (SELECT count(*) AS n, count(*) FILTER (WHERE {present}) AS f
                     FROM {} GROUP BY {})",
                from_sql(table),
                member_sql(c)
            );
            let majority: i64 = self.conn.query_row(&sql, [], |r| r.get(0))?;
            let explained = share(majority, rows);
            let better = best
                .as_ref()
                .is_none_or(|(e, d, _)| explained > *e || (explained == *e && distinct < *d));
            if better {
                best = Some((explained, distinct, path_text(c)));
            }
        }
        Ok(best
            .filter(|(e, _, _)| *e >= DISCRIMINATOR_MIN_EXPLAINED && *e > baseline)
            .map(|(explained, _, column)| Discriminator { column, explained }))
    }
}

/// The scalar members beside a path: the table's scalar columns for a column,
/// else the scalar fields of the struct holding it.
fn sibling_scalars(columns: &[(&ListedColumn, NestedType)], parent: &[String]) -> Vec<Vec<String>> {
    let Some((head, rest)) = parent.split_first() else {
        return columns
            .iter()
            .filter(|(_, ty)| !ty.is_nested())
            .map(|(c, _)| vec![c.column.clone()])
            .collect();
    };
    let Some((_, column_ty)) = columns.iter().find(|(c, _)| c.column == *head) else {
        return Vec::new();
    };
    let mut ty = column_ty;
    for field in rest {
        let NestedType::Struct(fields) = ty else {
            return Vec::new();
        };
        let Some((_, inner)) = fields.iter().find(|(n, _)| n == field) else {
            return Vec::new();
        };
        ty = inner;
    }
    let NestedType::Struct(fields) = ty else {
        return Vec::new();
    };
    fields
        .iter()
        .filter(|(_, t)| !t.is_nested())
        .map(|(n, _)| {
            let mut path = parent.to_vec();
            path.push(n.clone());
            path
        })
        .collect()
}

/// A struct of at least [`VALUE_NAMES_MIN_FIELDS`] fields, all of one type,
/// whose type is itself nested or whose names the floor types as anything but
/// plain text. The caller has checked the fields share a type.
fn names_look_like_values(fields: &[(String, NestedType)]) -> bool {
    if fields.len() < VALUE_NAMES_MIN_FIELDS {
        return false;
    }
    if fields[0].1.is_nested() {
        return true;
    }
    let names: Vec<String> = fields.iter().map(|(n, _)| n.clone()).collect();
    deterministic_semantic_type(&names).is_some_and(|l| !l.starts_with("representation.text."))
}

/// The key and value fields of a key-value element: one field named in
/// [`KEY_VALUE_KEY_NAMES`], another in [`KEY_VALUE_VALUE_NAMES`], and any
/// others named in [`KEY_VALUE_EXTRA_NAMES`], case ignored.
fn key_value_fields(fields: &[(String, NestedType)]) -> Option<(String, String)> {
    let named = |i: usize, list: &[&str]| list.contains(&fields[i].0.to_ascii_lowercase().as_str());
    for k in (0..fields.len()).filter(|&k| named(k, KEY_VALUE_KEY_NAMES)) {
        for v in (0..fields.len()).filter(|&v| v != k && named(v, KEY_VALUE_VALUE_NAMES)) {
            if (0..fields.len()).all(|i| i == k || i == v || named(i, KEY_VALUE_EXTRA_NAMES)) {
                return Some((fields[k].0.clone(), fields[v].0.clone()));
            }
        }
    }
    None
}

/// `int`, `text` or another family for a scalar type; `other` for a nested one.
fn family_of(ty: &NestedType) -> &'static str {
    match ty {
        NestedType::Scalar(t) => type_family(t),
        _ => "other",
    }
}

/// `part / whole`, or 0 when `whole` is 0.
fn share(part: i64, whole: i64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64
    }
}

trait Sorted {
    fn sorted(self) -> Vec<String>;
}

impl<I: Iterator<Item = String>> Sorted for I {
    fn sorted(self) -> Vec<String> {
        let mut v: Vec<String> = self.collect();
        v.sort();
        v
    }
}

/// Connected groups of paths, joined pair by pair.
struct Groups {
    parent: Vec<usize>,
}

impl Groups {
    fn new(n: usize) -> Groups {
        Groups {
            parent: (0..n).collect(),
        }
    }

    fn root(&mut self, mut i: usize) -> usize {
        while self.parent[i] != i {
            i = self.parent[i];
        }
        i
    }

    fn join(&mut self, a: usize, b: usize) {
        let (ra, rb) = (self.root(a), self.root(b));
        self.parent[ra.max(rb)] = ra.min(rb);
    }

    /// Each member of a group of two or more, with its group.
    fn members(&mut self) -> Vec<(usize, Vec<usize>)> {
        let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for i in 0..self.parent.len() {
            let r = self.root(i);
            groups.entry(r).or_default().push(i);
        }
        groups
            .into_values()
            .filter(|g| g.len() > 1)
            .flat_map(|g| g.clone().into_iter().map(move |i| (i, g.clone())))
            .collect()
    }
}

mod write;
use write::write_nested_evidence;

#[cfg(test)]
mod tests {
    use super::*;

    /// The rule before chance and the anchor: lengths agree, at least
    /// `min(5, either)` rows fill both, and they are at least half the rows
    /// filling either.
    fn every_row_rule(cofilled: i64, either: i64) -> bool {
        cofilled >= PARALLEL_MIN_COFILLED_ROWS.min(either)
            && share(cofilled, either) >= PARALLEL_MIN_COFILLED_SHARE
    }

    fn pair(cofilled: i64, either: i64) -> PairCounts {
        PairCounts {
            compared: either,
            agree: either,
            cofilled,
            either,
        }
    }

    #[test]
    fn alignment_is_never_looser_than_every_row_filling_both() {
        for cofilled in 1..=5 {
            for either in cofilled..=8 {
                for chance in [0.0, 0.25, 0.5, 1.0] {
                    let now = pair(cofilled, either).alignment(chance);
                    if matches!(now, Alignment::Full | Alignment::Few) {
                        assert!(
                            every_row_rule(cofilled, either),
                            "({cofilled}, {either}) at chance {chance}: {now:?}"
                        );
                    }
                }
            }
        }
        // One row never aligns, whatever the lengths.
        assert_eq!(pair(1, 1).alignment(0.0), Alignment::Apart);
        assert_eq!(pair(1, 1).alignment(1.0), Alignment::Apart);
        // Two of three rows, even beside a table: apart.
        assert_eq!(pair(2, 3).alignment(1.0), Alignment::Apart);
        assert_eq!(pair(4, 5).alignment(0.0), Alignment::Apart);
        // Every row filling both, below the minimum.
        assert_eq!(pair(4, 4).alignment(0.25), Alignment::Full);
        assert_eq!(pair(4, 4).alignment(0.5), Alignment::Few);
        assert_eq!(pair(2, 2).alignment(1.0), Alignment::Few);
        // Enough rows: as before.
        assert_eq!(pair(5, 8).alignment(1.0), Alignment::Full);
        assert_eq!(pair(5, 11).alignment(0.0), Alignment::Apart);
    }

    fn fields(names: &[&str]) -> Vec<(String, NestedType)> {
        names
            .iter()
            .map(|n| (n.to_string(), NestedType::Scalar("VARCHAR".into())))
            .collect()
    }

    #[test]
    fn key_value_fields_follow_the_naming_rule() {
        let pair = |names: &[&str]| key_value_fields(&fields(names));
        assert_eq!(
            pair(&["key", "value"]),
            Some(("key".into(), "value".into()))
        );
        assert_eq!(
            pair(&["#text", "IdType"]),
            Some(("IdType".into(), "#text".into()))
        );
        assert_eq!(
            pair(&["url", "text", "type", "lang"]),
            Some(("url".into(), "text".into()))
        );
        assert_eq!(
            pair(&["Name", "Value"]),
            Some(("Name".into(), "Value".into()))
        );
        assert_eq!(pair(&["key", "value", "extra"]), None);
        assert_eq!(pair(&["key", "name"]), None);
        assert_eq!(pair(&["value"]), None);
    }

    #[test]
    fn shapes_and_their_names() {
        let shape = |t: &str| Shape::of(&parse_type(t).unwrap());
        assert_eq!(
            shape("STRUCT(\"#text\" VARCHAR, lang VARCHAR)"),
            Some(Shape::TextStruct)
        );
        assert_eq!(shape("INTEGER[2]"), Some(Shape::ListScalar));
        assert_eq!(shape("JSON[]"), Some(Shape::ListJson));
        assert_eq!(shape("MAP(VARCHAR, INTEGER)[]"), Some(Shape::ListMap));
        assert_eq!(shape("INTEGER[][]"), Some(Shape::ListList));
        assert_eq!(shape("VARCHAR"), None);
        assert_eq!(Shape::ListStruct.as_str(), "list_struct");
        assert_eq!(Shape::TextStruct.as_str(), "text_struct");
    }

    #[test]
    fn share_never_divides_by_zero() {
        assert_eq!(share(3, 0), 0.0);
        assert_eq!(share(1, 4), 0.25);
    }
}
