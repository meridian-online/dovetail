//! Nested leaf typing: each text leaf of a kept or neatened column labelled
//! by the floor.

use std::collections::{BTreeMap, BTreeSet};

use super::{table_columns, NestedTypes, LEAF_SAMPLE, NESTED_LEAVES_MAX};
use crate::evidence::{with_one_thread, EvidenceError, Session, SESSION_PREFIX};
use crate::nested_evidence::{NestedColumnEvidence, NESTED_MAX_FIELDS};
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
/// of `relation`, as text: every one when there are no more, else a
/// reservoir sample at a fixed seed, which on one thread is the same set on
/// every run.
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
        "SELECT CAST({v} AS VARCHAR) FROM (SELECT {v} FROM ({sql}) AS {l} WHERE {v} IS NOT NULL) \
         AS {l} USING SAMPLE reservoir({LEAF_SAMPLE} ROWS) REPEATABLE (42)"
    )
}

/// The floor's label for each text leaf of each kept or neatened column that
/// is still nested in its table after the rewrite. A column measurement
/// stopped short of (any of its `evidence` rows `bounded`) is not typed, and
/// a table has at most [`NESTED_LEAVES_MAX`] leaves typed, its columns in
/// name order and each column's leaves in type order; the rest are left
/// untyped.
pub(super) fn type_leaves(
    s: &Session,
    decisions: &[Decision],
    evidence: &[NestedColumnEvidence],
) -> Result<NestedTypes, EvidenceError> {
    let columns = table_columns(s)?;
    let bounded: BTreeSet<(&str, &str)> = evidence
        .iter()
        .filter(|r| r.bounded.is_some())
        .map(|r| {
            let column = r.column_path.split('.').next().unwrap_or(&r.column_path);
            (r.table.as_str(), column)
        })
        .collect();
    let mut typed: BTreeMap<String, usize> = BTreeMap::new();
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
        // A table at its cap types no more columns; nor does a bounded one.
        if bounded.contains(&(table.as_str(), column.as_str()))
            || typed.get(&table).is_some_and(|n| *n >= NESTED_LEAVES_MAX)
        {
            continue;
        }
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
            let n = typed.entry(table.clone()).or_default();
            if *n >= NESTED_LEAVES_MAX {
                break; // and the check above skips the table's later columns
            }
            *n += 1;
            let sql = leaf_sql(&relation, &column, &steps);
            let sample = with_one_thread(s.conn(), |conn| {
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<duckdb::Result<Vec<_>>>()?;
                Ok(rows)
            })?;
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

    use crate::finetype_ext::TypingRequest;
    use crate::nested_evidence::{measure_nested, table_keys};
    use crate::unpick::propose;

    /// A session with `build` run, every nested column of it kept as it is.
    fn kept(build: &str) -> (Session, Vec<Decision>, Vec<NestedColumnEvidence>) {
        let s = Session::from_sql(build, TypingRequest::Floor).unwrap();
        let keys = table_keys(&s).unwrap();
        let evidence = measure_nested(&s, &keys, None).unwrap();
        let mut decisions = propose(&evidence, &keys, &[]);
        for d in &mut decisions {
            d.action = Action::KeepNested;
        }
        (s, decisions, evidence)
    }

    #[test]
    fn a_leaf_is_read_from_the_same_values_on_every_run() {
        let build = "CREATE TABLE t AS SELECT i AS id,
                {'code': CASE WHEN i % 3 = 0 THEN 'u' || i || '@example.com'
                              ELSE 'x' || i END} AS s
            FROM range(6000) r(i);";
        let sql = leaf_sql("src.main.t", "s", &[Step::Field("code".into())]);
        let read = |s: &Session| {
            with_one_thread(s.conn(), |conn| {
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<duckdb::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .unwrap()
        };
        let (one, decisions, evidence) = kept(build);
        let (two, ..) = kept(build);
        let first = read(&one);
        assert_eq!(first.len(), LEAF_SAMPLE);
        assert_eq!(first, read(&one));
        assert_eq!(first, read(&two));
        assert_eq!(
            type_leaves(&one, &decisions, &evidence).unwrap(),
            type_leaves(&two, &decisions, &evidence).unwrap()
        );
    }

    #[test]
    fn a_bounded_column_is_not_typed() {
        let (s, decisions, mut evidence) = kept(
            "CREATE TABLE t AS SELECT i AS id, {'email': 'u' || i || '@example.com'} AS c
             FROM range(50) r(i);",
        );
        let typed = type_leaves(&s, &decisions, &evidence).unwrap();
        assert!(
            typed.contains_key(&("t".to_string(), "c".to_string())),
            "{typed:?}"
        );
        for r in &mut evidence {
            r.bounded = Some("wider than measured".into());
        }
        assert!(type_leaves(&s, &decisions, &evidence).unwrap().is_empty());
    }

    #[test]
    fn a_table_has_at_most_its_cap_of_leaves_typed() {
        let fields: Vec<String> = (0..NESTED_LEAVES_MAX + 50)
            .map(|f| format!("'f{f:03}': 'u' || i || '@example.com'"))
            .collect();
        let build = format!(
            "CREATE TABLE t AS SELECT i AS id, {{'email': 'u' || i || '@example.com'}} AS a,
                 {{{}}} AS wide
             FROM range(20) r(i);",
            fields.join(", ")
        );
        let (s, decisions, evidence) = kept(&build);
        let typed = type_leaves(&s, &decisions, &evidence).unwrap();
        let count: usize = typed.values().map(BTreeMap::len).sum();
        assert_eq!(count, NESTED_LEAVES_MAX, "{typed:?}");
        // Columns in name order, leaves in type order: `a` first, then the
        // first leaves of `wide`.
        assert!(typed.contains_key(&("t".to_string(), "a".to_string())));
        let wide = &typed[&("t".to_string(), "wide".to_string())];
        assert!(wide.contains_key("f000"));
        assert!(!wide.contains_key(&format!("f{:03}", NESTED_LEAVES_MAX)));
    }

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
