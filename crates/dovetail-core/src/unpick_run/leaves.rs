//! Nested leaf typing: each text leaf of a kept or neatened column labelled
//! by the floor.

use std::collections::{BTreeMap, BTreeSet};

use super::{table_columns, NestedTypes, LEAF_SAMPLE};
use crate::evidence::{EvidenceError, Session, SESSION_PREFIX};
use crate::nested_evidence::NESTED_MAX_FIELDS;
use crate::nested_type::NestedType;
use crate::relate::{quote, type_family};
use crate::typing::deterministic_semantic_type;
use crate::unpick::{Action, Decision, KEY_COLUMN};
use crate::unpick_sql::VALUE_COLUMN;

/// One step from a value to a leaf inside it.
#[derive(Debug, Clone)]
enum Step {
    Field(String),
    Elements,
    Entries,
}

/// Each leaf of `ty` below `steps`: its steps and its type, to at most
/// [`NESTED_MAX_FIELDS`] leaves. JSON, VARIANT and UNION values have no leaf
/// a label is read from.
fn leaves(ty: &NestedType, steps: &mut Vec<Step>, out: &mut Vec<(Vec<Step>, String)>) {
    if out.len() >= NESTED_MAX_FIELDS {
        return;
    }
    match ty {
        NestedType::Scalar(t) => out.push((steps.clone(), t.clone())),
        NestedType::Struct(fields) => {
            for (f, t) in fields {
                steps.push(Step::Field(f.clone()));
                leaves(t, steps, out);
                steps.pop();
            }
        }
        NestedType::List(e) | NestedType::Array(e, _) => {
            steps.push(Step::Elements);
            leaves(e, steps, out);
            steps.pop();
        }
        NestedType::Map(k, v) => {
            steps.push(Step::Entries);
            for (name, t) in [(KEY_COLUMN, k), (VALUE_COLUMN, v)] {
                steps.push(Step::Field(name.to_string()));
                leaves(t, steps, out);
                steps.pop();
            }
            steps.pop();
        }
        NestedType::Json | NestedType::Variant | NestedType::Union(_) => {}
    }
}

/// A leaf's path below its column: fields joined by `.`, a list's or map's
/// elements as `[*]`.
fn leaf_text(steps: &[Step]) -> String {
    let mut out = String::new();
    for step in steps {
        match step {
            Step::Field(f) => {
                if !out.is_empty() {
                    out.push('.');
                }
                out.push_str(f);
            }
            Step::Elements | Step::Entries => out.push_str("[*]"),
        }
    }
    out
}

/// Up to [`LEAF_SAMPLE`] non-null values of the leaf `steps` below `column`
/// of `relation`, as text.
fn leaf_sql(relation: &str, column: &str, steps: &[Step]) -> String {
    let v = quote("dovetail_v");
    let l = quote("dovetail_leaf");
    let mut sql = format!("SELECT {} AS {v} FROM {relation}", quote(column));
    for step in steps {
        sql = match step {
            Step::Field(f) => format!("SELECT {v}.{} AS {v} FROM ({sql}) AS {l}", quote(f)),
            Step::Elements => format!("SELECT unnest({v}) AS {v} FROM ({sql}) AS {l}"),
            Step::Entries => format!("SELECT unnest(map_entries({v})) AS {v} FROM ({sql}) AS {l}"),
        };
    }
    format!(
        "SELECT CAST({v} AS VARCHAR) FROM ({sql}) AS {l} WHERE {v} IS NOT NULL LIMIT {LEAF_SAMPLE}"
    )
}

/// The floor's label for each text leaf of each kept or neatened column that
/// is still nested in its table after the rewrite.
pub(super) fn type_leaves(
    s: &Session,
    decisions: &[Decision],
) -> Result<NestedTypes, EvidenceError> {
    let columns = table_columns(s)?;
    let wanted: BTreeSet<(String, String)> = decisions
        .iter()
        .filter(|d| d.action != Action::ExtractTable)
        .map(|d| {
            let column = d.column_path.split('.').next().unwrap_or(&d.column_path);
            (d.table.clone(), column.to_string())
        })
        .collect();
    let mut out = BTreeMap::new();
    for (table, column) in wanted {
        let Some(ty) = columns
            .get(&table)
            .and_then(|cols| cols.iter().find(|(c, _)| *c == column))
            .map(|(_, t)| t)
            .filter(|t| t.is_nested())
        else {
            continue;
        };
        let relation = format!("{SESSION_PREFIX}{}", quote(&table));
        let mut found = Vec::new();
        leaves(ty, &mut Vec::new(), &mut found);
        let mut labels = BTreeMap::new();
        for (steps, leaf_type) in found {
            if type_family(&leaf_type) != "text" {
                continue;
            }
            let mut stmt = s.conn().prepare(&leaf_sql(&relation, &column, &steps))?;
            let sample = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<duckdb::Result<Vec<_>>>()?;
            if let Some(label) = deterministic_semantic_type(&sample) {
                labels.insert(leaf_text(&steps), label);
            }
        }
        if !labels.is_empty() {
            out.insert((table, column), labels);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nested_type::parse_type;

    #[test]
    fn leaves_are_named_by_their_path() {
        let ty = parse_type(
            "STRUCT(city VARCHAR, tags VARCHAR[], lines STRUCT(sku VARCHAR)[], m MAP(VARCHAR, INTEGER), j JSON)",
        )
        .unwrap();
        let mut found = Vec::new();
        leaves(&ty, &mut Vec::new(), &mut found);
        let named: Vec<(String, String)> = found
            .iter()
            .map(|(steps, t)| (leaf_text(steps), t.clone()))
            .collect();
        assert_eq!(
            named,
            [
                ("city".to_string(), "VARCHAR".to_string()),
                ("tags[*]".into(), "VARCHAR".into()),
                ("lines[*].sku".into(), "VARCHAR".into()),
                ("m[*].key".into(), "VARCHAR".into()),
                ("m[*].value".into(), "INTEGER".into()),
            ]
        );
    }
}
