//! Writing `memory.nested_evidence`: one row per measured path, every value
//! a typed SQL literal.

use super::{text_literal, KeyOverlap, NestedColumnEvidence};
use crate::evidence::{EvidenceError, Session};
use crate::relate::quote;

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
        ("top_key_share", "DOUBLE"),
        ("value_kinds", "VARCHAR[]"),
        ("few_aligned_rows", "BIGINT"),
        ("apart_from", "VARCHAR[]"),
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
        ("populated_extras", "VARCHAR[]"),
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
        ("beside_text", "BOOLEAN".to_string()),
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
                (
                    "top_key_share",
                    l.top_key_share
                        .map_or_else(|| "NULL".to_string(), lit::float),
                ),
                (
                    "value_kinds",
                    l.value_kinds.as_ref().map_or_else(
                        || "NULL".to_string(),
                        |k| lit::list(k.iter().map(|k| lit::text(k))),
                    ),
                ),
                ("few_aligned_rows", lit::opt_int(l.few_aligned_rows)),
                (
                    "apart_from",
                    lit::list(l.apart_from.iter().map(|p| lit::text(p))),
                ),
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
                (
                    "populated_extras",
                    lit::list(kv.populated_extras.iter().map(|f| lit::text(f))),
                ),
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
        lit::boolean(r.beside_text),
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
pub(super) fn write_nested_evidence(
    s: &Session,
    rows: &[NestedColumnEvidence],
) -> Result<(), EvidenceError> {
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
