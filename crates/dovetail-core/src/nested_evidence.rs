//! nested_evidence: what dovetail measures about each nested column, measured
//! inside DuckDB.
//!
//! Every nested place in a session's `src` tables (a `STRUCT`, list, array,
//! `MAP`, `JSON`, `VARIANT` or `UNION` column, and each nested struct field
//! below one, to [`NESTED_MAX_DEPTH`] levels) gets one summary row: its shape,
//! how full it is, how long its lists run, whether its elements point at a
//! table's key, whether its siblings line up with it, and what explains when it
//! is empty. Only these rows leave DuckDB; the proposer that reads them is pure
//! Rust. Measurement reads the session's relations through `SESSION_PREFIX`
//! only, so a sampled session measures its sample.
//!
//! Elements are read whole up to [`ELEMENT_SAMPLE`] per path; past that they
//! are drawn by a reservoir sample at a fixed seed on one thread, and the row
//! says so in `bounded`.

use std::collections::BTreeMap;

use duckdb::Connection;

use crate::evidence::{
    floor_labels, group_by_table, list_columns, measure_counts, with_one_thread, EvidenceError,
    ListedColumn, Session, SESSION_PREFIX,
};
use crate::nested_type::{nested_paths, parse_type, path_text, NestedType};
use crate::relate::{quote, semantic_mismatch, type_family, FIELD_SAMPLE_N};
use crate::typing::deterministic_semantic_type;

/// Struct levels walked below a column.
pub const NESTED_MAX_DEPTH: usize = 4;
/// A wider struct is measured as a whole, not per field.
pub const NESTED_MAX_FIELDS: usize = 1000;
/// Elements read per path for overlap and distinct counts.
pub const ELEMENT_SAMPLE: u64 = 100_000;
/// The share of rows on which sibling lists must have one length to be
/// parallel.
pub const PARALLEL_MIN_AGREEMENT: f64 = 0.98;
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

/// How long a list, array or map runs, over its populated rows.
#[derive(Debug, Clone, PartialEq)]
pub struct Lengths {
    pub min: i64,
    pub median: f64,
    pub p95: f64,
    pub max: i64,
    pub total_elements: i64,
    /// Distinct non-null elements (a map's keys), for scalar and `JSON`
    /// elements, among those read.
    pub distinct_elements: Option<i64>,
    /// The one length every populated row has, when they share one.
    pub fixed: Option<i64>,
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
    /// Whether the floor's labels for the values and the key do not disagree.
    pub types_agree: bool,
}

/// A scalar field of a list's element struct that may identify the element.
#[derive(Debug, Clone, PartialEq)]
pub struct InnerId {
    pub field: String,
    pub unique_overall: bool,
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
    /// Non-null rows, and for a list or map non-empty ones.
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
    /// Best first; for scalar lists, `JSON` lists and map keys.
    pub key_overlaps: Vec<KeyOverlap>,
    /// For a list of structs.
    pub inner_ids: Vec<InnerId>,
    /// Sibling paths whose lengths agree, self included, sorted; empty when
    /// alone.
    pub parallel_group: Vec<String>,
    /// Sibling lists of one element type and target, self included, sorted;
    /// empty when alone.
    pub sibling_group: Vec<String>,
    pub key_value: Option<KeyValue>,
    pub discriminator: Option<Discriminator>,
    /// Why measurement stopped short, when it did.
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
/// every row of a table with rows, in table and column order.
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
    let columns = list_columns(s.conn(), "src")?;
    let mut measurer = Measurer {
        conn: s.conn(),
        keys,
        key_labels: BTreeMap::new(),
    };
    let mut out = Vec::new();
    for (table, cols) in group_by_table(&columns) {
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
    write_nested_evidence(s, &out)?;
    Ok(out)
}

fn column_type(c: &ListedColumn) -> Result<NestedType, EvidenceError> {
    parse_type(&c.duckdb_type)
        .map_err(|e| EvidenceError::Session(format!("the type of {}.{}: {e}", c.table, c.column)))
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

/// The nested paths of a table's columns, outermost first, leaving out
/// everything below a struct wider than [`NESTED_MAX_FIELDS`].
fn probes_of(columns: &[(&ListedColumn, NestedType)]) -> Vec<Probe> {
    let mut probes = Vec::new();
    for (c, ty) in columns {
        let mut wide: Vec<Vec<String>> = Vec::new();
        for p in nested_paths(&c.column, ty, NESTED_MAX_DEPTH) {
            if wide
                .iter()
                .any(|w| p.path.len() > w.len() && p.path.starts_with(w))
            {
                continue;
            }
            if matches!(&p.ty, NestedType::Struct(f) if f.len() > NESTED_MAX_FIELDS) {
                wide.push(p.path.clone());
            }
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

/// A table's rows, what each path counted, and for each pair of sibling lists
/// `(rows compared, rows whose lengths agree)`.
type TableCounts = (i64, Vec<Counted>, Vec<(i64, i64)>);

/// Sibling lists group by parent path, element type and target key.
type SiblingKey<'a> = (&'a [String], Option<String>, Option<(String, String)>);

struct Measurer<'a> {
    conn: &'a Connection,
    keys: &'a [TableKey],
    /// The floor's label of each key column, by `(table, column)`.
    key_labels: BTreeMap<(String, String), Option<String>>,
}

impl Measurer<'_> {
    fn table(
        &mut self,
        table: &str,
        columns: &[(&ListedColumn, NestedType)],
        probes: &[Probe],
    ) -> Result<Vec<NestedColumnEvidence>, EvidenceError> {
        let pairs: Vec<(usize, usize)> = (0..probes.len())
            .flat_map(|i| (i + 1..probes.len()).map(move |j| (i, j)))
            .filter(|&(i, j)| {
                probes[i].is_list()
                    && probes[j].is_list()
                    && probes[i].parent() == probes[j].parent()
            })
            .collect();
        let (rows, counted, agreement) = self.count(table, probes, &pairs)?;

        let mut out = Vec::with_capacity(probes.len());
        for (p, counted) in probes.iter().zip(counted) {
            out.push(self.path(table, columns, p, rows, counted)?);
        }

        let mut groups = Groups::new(probes.len());
        for (&(i, j), (both, agree)) in pairs.iter().zip(agreement) {
            if both > 0 && agree as f64 / both as f64 >= PARALLEL_MIN_AGREEMENT {
                groups.join(i, j);
            }
        }
        for (i, group) in groups.members() {
            out[i].parallel_group = group.iter().map(|&k| out[k].column_path.clone()).sorted();
        }

        let mut siblings: BTreeMap<SiblingKey, Vec<usize>> = BTreeMap::new();
        for (i, p) in probes.iter().enumerate().filter(|(_, p)| p.is_list()) {
            let target = out[i]
                .key_overlaps
                .first()
                .filter(|k| k.overlap >= SIBLING_TARGET_MIN_OVERLAP)
                .map(|k| (k.table.clone(), k.column.clone()));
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
    /// non-null and one is non-empty, and of those the rows where their
    /// lengths agree.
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
                        });
                    }
                }
                counted.push(Counted { populated, lengths });
            }
            let mut agreement = Vec::with_capacity(pairs.len());
            for _ in pairs {
                agreement.push((r.get(at)?, r.get(at + 1)?));
                at += 2;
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
            if sampled {
                bounded.push(format!(
                    "{total} elements, over the {ELEMENT_SAMPLE} read: elements sampled"
                ));
            }
            self.elements(table, p, sampled, width <= NESTED_MAX_FIELDS, &mut ev)?;
        }
        ev.discriminator = self.discriminator(table, columns, p, rows, counted.populated)?;
        ev.bounded = (!bounded.is_empty()).then(|| bounded.join("; "));
        Ok(ev)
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
            let (distinct, overlaps) =
                self.overlaps(&format!("SELECT {v} AS v FROM {ELEMENTS}"), family)?;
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
            ev.key_value = Some(self.key_value(&key, &value)?);
        }
        Ok(())
    }

    /// Whether an element field is unique overall or within its row, and the
    /// key it points at; `None` when it is none of these.
    fn inner_id(&mut self, field: &str, family: &str) -> Result<Option<InnerId>, EvidenceError> {
        let v = format!("struct_extract(e, {})", text_literal(field));
        let sql = format!(
            "WITH f AS (SELECT r, {v} AS v FROM {ELEMENTS})
             SELECT count(v), count(DISTINCT v),
                    (SELECT coalesce(bool_and(n = d), false) FROM
                        (SELECT count(v) AS n, count(DISTINCT v) AS d FROM f
                         GROUP BY r HAVING count(v) > 0))
             FROM f"
        );
        let (filled, distinct, in_parent): (i64, i64, bool) =
            self.conn
                .query_row(&sql, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        let unique_overall = filled > 0 && filled == distinct;
        let (_, overlaps) = self.overlaps(&format!("SELECT {v} AS v FROM {ELEMENTS}"), family)?;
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

    fn key_value(&self, key: &str, value: &str) -> Result<KeyValue, EvidenceError> {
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
        Ok(KeyValue {
            key_field: key.to_string(),
            value_field: value.to_string(),
            distinct_keys,
            max_duplicate_keys_per_row: max_duplicate,
            key_reuse: share(reused, distinct_keys),
        })
    }

    /// The distinct non-null values of `values` (a query yielding `v`), and
    /// how many of them each table key of `family` holds, best first; keys
    /// holding none are left out. Only text and integer families are compared.
    fn overlaps(
        &mut self,
        values: &str,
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
                "(SELECT count(*) FROM d WHERE v IN (SELECT {} FROM {SESSION_PREFIX}{}))",
                quote(&k.column),
                quote(&k.table)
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
        let label = self.values_label(values)?;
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

    /// The floor's label for the first distinct values of `values`, in order.
    fn values_label(&self, values: &str) -> Result<Option<String>, EvidenceError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT CAST(v AS VARCHAR) FROM
                (SELECT DISTINCT v FROM ({values}) WHERE v IS NOT NULL)
             ORDER BY 1 LIMIT {FIELD_SAMPLE_N}"
        ))?;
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
        let label = floor_labels(self.conn, SESSION_PREFIX, &k.table, &[k.column.as_str()])?
            .into_iter()
            .next()
            .flatten();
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

// --- memory.nested_evidence -------------------------------------------------

fn struct_type(fields: &[(&str, &str)]) -> String {
    let fields: Vec<String> = fields
        .iter()
        .map(|(n, t)| format!("{} {t}", quote(n)))
        .collect();
    format!("STRUCT({})", fields.join(", "))
}

fn key_overlap_type() -> String {
    struct_type(&[
        ("table", "VARCHAR"),
        ("column", "VARCHAR"),
        ("matched", "BIGINT"),
        ("distinct", "BIGINT"),
        ("overlap", "DOUBLE"),
        ("types_agree", "BOOLEAN"),
    ])
}

/// The columns of `memory.nested_evidence`, named as
/// [`NestedColumnEvidence`]'s fields, with their types.
fn evidence_columns() -> Vec<(&'static str, String)> {
    let lengths = struct_type(&[
        ("min", "BIGINT"),
        ("median", "DOUBLE"),
        ("p95", "DOUBLE"),
        ("max", "BIGINT"),
        ("total_elements", "BIGINT"),
        ("distinct_elements", "BIGINT"),
        ("fixed", "BIGINT"),
    ]);
    let field = struct_type(&[("name", "VARCHAR"), ("type", "VARCHAR")]);
    let overlap = key_overlap_type();
    let inner_id = struct_type(&[
        ("field", "VARCHAR"),
        ("unique_overall", "BOOLEAN"),
        ("unique_in_parent", "BOOLEAN"),
        ("points_at", &overlap),
    ]);
    let key_value = struct_type(&[
        ("key_field", "VARCHAR"),
        ("value_field", "VARCHAR"),
        ("distinct_keys", "BIGINT"),
        ("max_duplicate_keys_per_row", "BIGINT"),
        ("key_reuse", "DOUBLE"),
    ]);
    let discriminator = struct_type(&[("column", "VARCHAR"), ("explained", "DOUBLE")]);
    let text = || "VARCHAR".to_string();
    vec![
        ("table", text()),
        ("column_path", text()),
        ("duckdb_type", text()),
        ("shape", text()),
        ("rows", "BIGINT".to_string()),
        ("non_null_rows", "BIGINT".to_string()),
        ("lengths", lengths),
        ("element_type", text()),
        ("key_type", text()),
        ("fields", format!("{field}[]")),
        ("all_fields_same_type", "BOOLEAN".to_string()),
        ("field_names_look_like_values", "BOOLEAN".to_string()),
        ("key_overlaps", format!("{overlap}[]")),
        ("inner_ids", format!("{inner_id}[]")),
        ("parallel_group", "VARCHAR[]".to_string()),
        ("sibling_group", "VARCHAR[]".to_string()),
        ("key_value", key_value),
        ("discriminator", discriminator),
        ("bounded", text()),
    ]
}

/// SQL literals for the values written to `memory.nested_evidence`.
mod lit {
    pub fn text(s: &str) -> String {
        super::text_literal(s)
    }

    pub fn opt_text(s: Option<&str>) -> String {
        s.map_or_else(|| "NULL".to_string(), text)
    }

    pub fn int(n: i64) -> String {
        n.to_string()
    }

    pub fn opt_int(n: Option<i64>) -> String {
        n.map_or_else(|| "NULL".to_string(), int)
    }

    pub fn float(f: f64) -> String {
        if f.is_finite() {
            format!("{f:?}")
        } else {
            "NULL".to_string()
        }
    }

    pub fn boolean(b: bool) -> String {
        b.to_string()
    }

    /// A struct literal from `(field, literal)` pairs.
    pub fn record(fields: &[(&str, String)]) -> String {
        let fields: Vec<String> = fields
            .iter()
            .map(|(n, v)| format!("{}: {v}", text(n)))
            .collect();
        format!("{{{}}}", fields.join(", "))
    }

    /// A list literal of already-typed elements.
    pub fn list(items: impl IntoIterator<Item = String>) -> String {
        format!("[{}]", items.into_iter().collect::<Vec<_>>().join(", "))
    }
}

fn key_overlap_literal(k: &KeyOverlap) -> String {
    format!(
        "CAST({} AS {})",
        lit::record(&[
            ("table", lit::text(&k.table)),
            ("column", lit::text(&k.column)),
            ("matched", lit::int(k.matched)),
            ("distinct", lit::int(k.distinct)),
            ("overlap", lit::float(k.overlap)),
            ("types_agree", lit::boolean(k.types_agree)),
        ]),
        key_overlap_type()
    )
}

fn row_literals(r: &NestedColumnEvidence) -> Vec<String> {
    let lengths = r.lengths.as_ref().map_or_else(
        || "NULL".to_string(),
        |l| {
            lit::record(&[
                ("min", lit::int(l.min)),
                ("median", lit::float(l.median)),
                ("p95", lit::float(l.p95)),
                ("max", lit::int(l.max)),
                ("total_elements", lit::int(l.total_elements)),
                ("distinct_elements", lit::opt_int(l.distinct_elements)),
                ("fixed", lit::opt_int(l.fixed)),
            ])
        },
    );
    let fields = lit::list(
        r.fields
            .iter()
            .map(|(n, t)| lit::record(&[("name", lit::text(n)), ("type", lit::text(t))])),
    );
    let overlaps = lit::list(r.key_overlaps.iter().map(key_overlap_literal));
    let inner_ids = lit::list(r.inner_ids.iter().map(|i| {
        lit::record(&[
            ("field", lit::text(&i.field)),
            ("unique_overall", lit::boolean(i.unique_overall)),
            ("unique_in_parent", lit::boolean(i.unique_in_parent)),
            (
                "points_at",
                i.points_at.as_ref().map_or_else(
                    || format!("CAST(NULL AS {})", key_overlap_type()),
                    key_overlap_literal,
                ),
            ),
        ])
    }));
    let key_value = r.key_value.as_ref().map_or_else(
        || "NULL".to_string(),
        |kv| {
            lit::record(&[
                ("key_field", lit::text(&kv.key_field)),
                ("value_field", lit::text(&kv.value_field)),
                ("distinct_keys", lit::int(kv.distinct_keys)),
                (
                    "max_duplicate_keys_per_row",
                    lit::int(kv.max_duplicate_keys_per_row),
                ),
                ("key_reuse", lit::float(kv.key_reuse)),
            ])
        },
    );
    let discriminator = r.discriminator.as_ref().map_or_else(
        || "NULL".to_string(),
        |d| {
            lit::record(&[
                ("column", lit::text(&d.column)),
                ("explained", lit::float(d.explained)),
            ])
        },
    );
    vec![
        lit::text(&r.table),
        lit::text(&r.column_path),
        lit::text(&r.duckdb_type),
        lit::text(r.shape.as_str()),
        lit::int(r.rows),
        lit::int(r.non_null_rows),
        lengths,
        lit::opt_text(r.element_type.as_deref()),
        lit::opt_text(r.key_type.as_deref()),
        fields,
        lit::boolean(r.all_fields_same_type),
        lit::boolean(r.field_names_look_like_values),
        overlaps,
        inner_ids,
        lit::list(r.parallel_group.iter().map(|p| lit::text(p))),
        lit::list(r.sibling_group.iter().map(|p| lit::text(p))),
        key_value,
        discriminator,
        lit::opt_text(r.bounded.as_deref()),
    ]
}

/// Replace `memory.nested_evidence` with `rows`.
fn write_nested_evidence(s: &Session, rows: &[NestedColumnEvidence]) -> Result<(), EvidenceError> {
    let columns = evidence_columns();
    let defs: Vec<String> = columns
        .iter()
        .map(|(n, t)| format!("{} {t}", quote(n)))
        .collect();
    s.conn().execute_batch(&format!(
        "CREATE OR REPLACE TABLE memory.main.nested_evidence ({})",
        defs.join(", ")
    ))?;
    for r in rows {
        let values: Vec<String> = row_literals(r)
            .into_iter()
            .zip(&columns)
            .map(|(v, (_, t))| format!("CAST({v} AS {t})"))
            .collect();
        s.conn().execute_batch(&format!(
            "INSERT INTO memory.main.nested_evidence VALUES ({})",
            values.join(", ")
        ))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
