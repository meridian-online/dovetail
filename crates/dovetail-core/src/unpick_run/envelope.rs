//! Envelopes: a table of one row holding one long list, map or struct of
//! records, unwrapped into those records as rows.

use std::collections::{BTreeMap, BTreeSet};

use super::{kept_as, ENVELOPE_MAX_ROWS, ENVELOPE_MIN_RATIO, HEADER_COLUMN};
use crate::nested_evidence::{NestedColumnEvidence, Shape};
use crate::nested_type::{parse_type, NestedType};
use crate::relate::quote;
use crate::unpick::{
    singular, Action, Decision, ExtractKind, Extraction, Scores, KEEP_PRIOR, KEY_COLUMN,
};
use crate::unpick_sql::{Template, VALUE_COLUMN};

/// The envelope path of each table that has one: a table of exactly
/// [`ENVELOPE_MAX_ROWS`] row with exactly one outermost path holding at
/// least [`ENVELOPE_MIN_RATIO`] times its rows in elements: a list, a map, or
/// a struct whose field names are values, reached through struct fields. A
/// path the explorer rejected, or one sitting beside a scalar `#text` sibling
/// (`beside_text`, inline XML formatting), is none.
pub(super) fn envelope_paths<'a>(
    evidence: &'a [NestedColumnEvidence],
    rejected: &BTreeSet<(&str, &str)>,
) -> Vec<(String, &'a NestedColumnEvidence)> {
    let mut by_table: BTreeMap<&str, Vec<&NestedColumnEvidence>> = BTreeMap::new();
    for r in evidence {
        by_table.entry(&r.table).or_default().push(r);
    }
    let mut out = Vec::new();
    for (table, rows) in by_table {
        let Some(n) = rows.first().map(|r| r.rows) else {
            continue;
        };
        if !(1..=ENVELOPE_MAX_ROWS).contains(&n) {
            continue;
        }
        // Only records are rows: a list of plain values on one row (a model's
        // weights, a set of tags) is a value of that row, kept as it would be
        // on two rows.
        let held = |r: &NestedColumnEvidence| -> i64 {
            match r.shape {
                Shape::ListStruct | Shape::ListMap => {
                    r.lengths.as_ref().map_or(0, |l| l.total_elements)
                }
                Shape::Map if holds_records(&r.duckdb_type) => {
                    r.lengths.as_ref().map_or(0, |l| l.total_elements)
                }
                Shape::Struct
                    if r.field_names_look_like_values && holds_records(&r.duckdb_type) =>
                {
                    r.non_null_rows * r.fields.len() as i64
                }
                _ => 0,
            }
        };
        let candidates: Vec<&NestedColumnEvidence> = rows
            .iter()
            .copied()
            .filter(|r| {
                r.bounded.is_none()
                    && !r.beside_text
                    && held(r) >= ENVELOPE_MIN_RATIO * n
                    && !rejected.contains(&(r.table.as_str(), r.column_path.as_str()))
            })
            .collect();
        let outermost: Vec<&NestedColumnEvidence> = candidates
            .iter()
            .copied()
            .filter(|r| {
                !candidates
                    .iter()
                    .any(|o| r.column_path.starts_with(&format!("{}.", o.column_path)))
            })
            .collect();
        if let [only] = outermost[..] {
            out.push((table.to_string(), only));
        }
    }
    out
}

/// Whether a map's values, or every field of a struct, are records: a struct
/// or a list of structs.
fn holds_records(duckdb_type: &str) -> bool {
    fn record(t: &NestedType) -> bool {
        match t {
            NestedType::Struct(_) => true,
            NestedType::List(e) | NestedType::Array(e, _) => {
                matches!(e.as_ref(), NestedType::Struct(_))
            }
            _ => false,
        }
    }
    match parse_type(duckdb_type) {
        Ok(NestedType::Map(_, v)) => record(&v),
        Ok(NestedType::Struct(fields)) => {
            !fields.is_empty() && fields.iter().all(|(_, t)| record(t))
        }
        _ => false,
    }
}

/// Escape a name for a template, quoted.
fn q(ident: &str) -> String {
    quote(ident).replace('{', "{{}}")
}

/// A string literal, safe inside a template.
fn lit(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''")).replace('{', "{{}}")
}

fn expr(path: &[String]) -> String {
    path.iter().map(|p| q(p)).collect::<Vec<_>>().join(".")
}

/// Output names, unique ignoring case: a taken name takes `_2`, `_3` and so on.
#[derive(Default)]
struct Names(BTreeSet<String>);

impl Names {
    fn take(&mut self, want: &str) -> String {
        let mut name = want.to_string();
        let mut n = 2;
        while !self.0.insert(name.to_lowercase()) {
            name = format!("{want}_{n}");
            n += 1;
        }
        name
    }
}

/// `source` as output columns: a struct's fields one each, else one named
/// `whole`.
fn spread(source: &str, ty: &NestedType, whole: &str, names: &mut Names) -> Vec<String> {
    match ty {
        NestedType::Struct(fields) => fields
            .iter()
            .map(|(f, _)| format!("{source}.{} AS {}", q(f), q(&names.take(f))))
            .collect(),
        _ => vec![format!("{source} AS {}", q(&names.take(whole)))],
    }
}

/// What is left of `ty` at `at` once `target` is taken out: `None` when
/// nothing is, a struct rebuilt without it, or the value whole.
fn without(at: &mut Vec<String>, ty: &NestedType, target: &[String]) -> Option<String> {
    if at.as_slice() == target {
        return None;
    }
    let NestedType::Struct(fields) = ty else {
        return Some(expr(at));
    };
    if !target.starts_with(at) {
        return Some(expr(at));
    }
    let mut kept = Vec::new();
    for (name, field) in fields {
        at.push(name.clone());
        if let Some(e) = without(at, field, target) {
            kept.push(format!("{} := {e}", q(name)));
        }
        at.pop();
    }
    if kept.is_empty() {
        return None;
    }
    Some(format!(
        "CASE WHEN {} IS NULL THEN NULL ELSE struct_pack({}) END",
        expr(at),
        kept.join(", ")
    ))
}

/// An unwrapped envelope: its SQL, its extraction, whether it has a header,
/// and for a map or struct of lists, the query naming the keys whose list is
/// NULL or empty, which give no row.
pub(super) struct Unwrapped {
    pub sql: Template,
    pub x: Extraction,
    pub header: bool,
    pub empty_keys: Option<Template>,
}

/// The envelope at `row` of `table`. An error when its shape cannot be
/// unwrapped.
pub(super) fn envelope(
    table: &str,
    columns: &[(String, NestedType)],
    row: &NestedColumnEvidence,
) -> Result<Unwrapped, String> {
    let path: Vec<String> = row.column_path.split('.').map(str::to_string).collect();
    let ty = parse_type(&row.duckdb_type)?;
    let mut header = Vec::new();
    for (name, column) in columns {
        let mut at = vec![name.clone()];
        if let Some(e) = without(&mut at, column, &path) {
            header.push(format!("{} := {e}", q(name)));
        }
    }
    let el = q("dovetail_element");
    let p = expr(&path);
    let (entries, keyed, value): (String, bool, &NestedType) = match &ty {
        NestedType::List(e) | NestedType::Array(e, _) => (p.clone(), false, e),
        NestedType::Map(_, v) => (format!("map_entries({p})"), true, v),
        NestedType::Struct(fields) => {
            let Some((_, first)) = fields.first() else {
                return Err(format!("{} has no field", row.column_path));
            };
            if fields.iter().any(|(_, t)| t != first) {
                return Err(format!(
                    "{}: its fields are not all of one type",
                    row.column_path
                ));
            }
            let pairs: Vec<String> = fields
                .iter()
                .map(|(f, _)| {
                    format!(
                        "struct_pack({} := {}, {} := {p}.{})",
                        q(KEY_COLUMN),
                        lit(f),
                        q(VALUE_COLUMN),
                        q(f)
                    )
                })
                .collect();
            (format!("[{}]", pairs.join(", ")), true, first)
        }
        other => return Err(format!("{} is a {}", row.column_path, other.to_sql())),
    };
    let mut names = Names::default();
    let key = keyed.then(|| names.take(KEY_COLUMN));
    let has_header = !header.is_empty();
    let header_name = has_header.then(|| names.take(HEADER_COLUMN));
    // The envelope's decisions name the paths the table had before it was
    // unwrapped; an element field takes another name than their first
    // segment, so no column of the unwrapped table is decided twice.
    if let Some(first) = path.first() {
        names.take(first);
    }
    let mut inner = vec![format!("unnest({entries}) AS {el}")];
    if let Some(h) = &header_name {
        inner.push(format!("struct_pack({}) AS {}", header.join(", "), q(h)));
    }
    let from = format!(
        "(SELECT {} FROM {{{{{table}}}}} AS {}) AS {}",
        inner.join(", "),
        q("dovetail_parent"),
        q("dovetail_entries")
    );
    let tail: Vec<String> = header_name.iter().map(|h| q(h)).collect();
    let last = path.last().map_or("", String::as_str);
    let mut empty_keys = None;
    let text = match (key, value) {
        (None, _) => {
            let mut outer = spread(&el, value, &singular(last), &mut names);
            outer.extend(tail);
            format!(
                "SELECT {} FROM {from} WHERE {el} IS NOT NULL",
                outer.join(", ")
            )
        }
        (Some(k), NestedType::List(item) | NestedType::Array(item, _)) => {
            // A map or struct of lists: each list's elements are rows too.
            let it = q("dovetail_item");
            let mut middle = vec![
                format!("{el}.{} AS {}", q(KEY_COLUMN), q(&k)),
                format!("unnest({el}.{}) AS {it}", q(VALUE_COLUMN)),
            ];
            middle.extend(tail.iter().cloned());
            let mut outer = vec![q(&k)];
            outer.extend(spread(&it, item, VALUE_COLUMN, &mut names));
            outer.extend(tail);
            let v = format!("{el}.{}", q(VALUE_COLUMN));
            empty_keys = Some(Template {
                text: format!(
                    "SELECT CAST({el}.{} AS VARCHAR) FROM (SELECT unnest({entries}) AS {el} \
                     FROM {{{{{table}}}}} AS {}) AS {} WHERE {v} IS NULL OR len({v}) = 0 ORDER BY 1",
                    q(KEY_COLUMN),
                    q("dovetail_parent"),
                    q("dovetail_entries")
                ),
            });
            format!(
                "SELECT {} FROM (SELECT {} FROM {from}) AS {} WHERE {it} IS NOT NULL",
                outer.join(", "),
                middle.join(", "),
                q("dovetail_rows")
            )
        }
        (Some(k), _) => {
            let v = format!("{el}.{}", q(VALUE_COLUMN));
            let mut outer = vec![format!("{el}.{} AS {}", q(KEY_COLUMN), q(&k))];
            outer.extend(spread(&v, value, VALUE_COLUMN, &mut names));
            outer.extend(tail);
            format!(
                "SELECT {} FROM {from} WHERE {v} IS NOT NULL",
                outer.join(", ")
            )
        }
    };
    if table.contains(['{', '}']) {
        return Err(format!("the table name {table:?} holds a brace"));
    }
    let x = Extraction {
        name: table.to_string(),
        kind: ExtractKind::Envelope,
        parent: table.to_string(),
        paths: vec![row.column_path.clone()],
        key: Vec::new(),
        parent_key: Vec::new(),
        pointers: Vec::new(),
        targets: Vec::new(),
        item_column: keyed.then(|| KEY_COLUMN.to_string()),
        source_column: None,
        filter: None,
    };
    Ok(Unwrapped {
        sql: Template { text },
        x,
        header: has_header,
        empty_keys,
    })
}

/// The envelope's decision, then one keeping each other path of its table:
/// a path holding the envelope under its own path, a column folded into the
/// header under `header.<path>`, where it lives after the rewrite. The
/// element's own paths are decided in the next round, on the unwrapped
/// table. `empty` are the keys whose list holds nothing, so give no row.
pub(super) fn envelope_decisions(
    table: &str,
    row: &NestedColumnEvidence,
    x: Extraction,
    header: bool,
    empty: &[String],
    evidence: &[NestedColumnEvidence],
) -> Vec<Decision> {
    let mut sentences = Vec::new();
    if !empty.is_empty() {
        let shown: Vec<&str> = empty.iter().take(10).map(String::as_str).collect();
        let more = match empty.len() - shown.len() {
            0 => String::new(),
            n => format!(" and {n} more"),
        };
        sentences.push(format!(
            "{} {} of {} {} an empty or NULL list, so no row here: {}{more}",
            empty.len(),
            if empty.len() == 1 { "key" } else { "keys" },
            row.column_path,
            if empty.len() == 1 { "holds" } else { "hold" },
            shown.join(", ")
        ));
    }
    let held = row
        .lengths
        .as_ref()
        .map_or(row.non_null_rows * row.fields.len() as i64, |l| {
            l.total_elements
        });
    let path = &row.column_path;
    let mut out = vec![Decision {
        table: table.to_string(),
        column_path: path.clone(),
        duckdb_type: row.duckdb_type.clone(),
        action: Action::ExtractTable,
        extraction: Some(x),
        simplify: None,
        kept_as: None,
        scores: Scores {
            extract: 1.0,
            simplify: 0.0,
            keep: KEEP_PRIOR,
        },
        evidence: vec![
            format!(
                "unwrap {table} into the elements of {path}: {} rows hold {held} elements, at least {ENVELOPE_MIN_RATIO} times as many",
                row.rows
            ),
            if header {
                format!("the rest of {table} folds onto every row as {HEADER_COLUMN}")
            } else {
                format!("{table} holds nothing besides {path}")
            },
        ]
        .into_iter()
        .chain(sentences)
        .collect(),
        guard: None,
    }];
    for r in evidence.iter().filter(|r| {
        r.table == table
            && &r.column_path != path
            && !r.column_path.starts_with(&format!("{path}."))
    }) {
        // A column folded into the header is decided where it now lives.
        let (why, column_path) = if path.starts_with(&format!("{}.", r.column_path)) {
            (
                format!("holds {path}, whose elements become {table}'s rows"),
                r.column_path.clone(),
            )
        } else {
            (
                format!(
                    "folded into {HEADER_COLUMN}, as the elements of {path} become {table}'s rows"
                ),
                format!("{HEADER_COLUMN}.{}", r.column_path),
            )
        };
        out.push(Decision {
            table: table.to_string(),
            column_path,
            duckdb_type: r.duckdb_type.clone(),
            action: Action::KeepNested,
            extraction: None,
            simplify: None,
            kept_as: Some(kept_as(r.shape)),
            scores: Scores {
                extract: 0.0,
                simplify: 0.0,
                keep: KEEP_PRIOR,
            },
            evidence: vec![why],
            guard: None,
        });
    }
    out
}
