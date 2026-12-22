//! Nested leaf typing: each text leaf of a kept or neatened column labelled
//! by FineType's profile in a profiled session, else by the floor.

use std::collections::{BTreeMap, BTreeSet};

use super::{table_columns, NestedTypes, LEAF_SAMPLE, NESTED_LEAVES_MAX};
use crate::evidence::{with_one_thread, EvidenceError, Session, SESSION_PREFIX};
use crate::nested_evidence::{NestedColumnEvidence, NESTED_MAX_FIELDS};
use crate::nested_profile::{nested_profiles, NestedProfile};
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

/// The label `profile` gives the leaf `steps` below its column.
fn profiled_label(
    profile: &NestedProfile,
    steps: &[Step],
) -> Result<Option<String>, EvidenceError> {
    let mut node = Some(profile.root());
    let mut steps = steps.iter();
    while let Some(at) = node {
        let at = at.checked()?;
        let Some(step) = steps.next() else {
            return Ok(at.label().map(str::to_string));
        };
        node = match step {
            Step::Field(f) => at.field(f),
            Step::Elements => at.element(),
            // `leaves` follows a map's entries with its key or its value.
            Step::Entries => match steps.next() {
                Some(Step::Field(f)) if f == KEY_COLUMN => at.keys(),
                _ => at.values(),
            },
        };
    }
    // A leaf below where FineType's own depth bound stopped has no node.
    Ok(None)
}

/// The floor's label for the leaf `steps` below `column` of `relation`.
fn floor_label(
    s: &Session,
    relation: &str,
    column: &str,
    steps: &[Step],
) -> Result<Option<String>, EvidenceError> {
    let sql = leaf_sql(relation, column, steps);
    let sample = with_one_thread(s.conn(), |conn| {
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<duckdb::Result<Vec<_>>>()?;
        Ok(rows)
    })?;
    Ok(deterministic_semantic_type(&sample))
}

/// The label of each text leaf of each kept or neatened column that is still
/// nested in its table after the rewrite: FineType's profile in a profiled
/// session, else the floor's. A column measurement stopped short of (any of
/// its `evidence` rows `bounded`) is not typed, and a table has at most
/// [`NESTED_LEAVES_MAX`] leaves typed, its columns in name order and each
/// column's leaves in type order; the rest are left untyped.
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
    let mut wanted: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for d in decisions
        .iter()
        .filter(|d| d.action != Action::ExtractTable)
    {
        let column = d.column_path.split('.').next().unwrap_or(&d.column_path);
        if !bounded.contains(&(d.table.as_str(), column)) {
            wanted.entry(&d.table).or_default().insert(column);
        }
    }
    let mut out = BTreeMap::new();
    for (table, names) in wanted {
        // The table's text leaves up to its cap, by column.
        let mut left = NESTED_LEAVES_MAX;
        let mut chosen: Vec<(&str, Vec<Vec<Step>>)> = Vec::new();
        for column in names {
            let Some(ty) = columns
                .get(table)
                .and_then(|cols| cols.iter().find(|(c, _)| c == column))
                .map(|(_, t)| t)
                .filter(|t| t.is_nested())
            else {
                continue;
            };
            let mut found = Vec::new();
            leaves(ty, &mut Vec::new(), &mut found);
            let text: Vec<Vec<Step>> = found
                .into_iter()
                .filter(|(_, leaf_type)| type_family(leaf_type) == "text")
                .map(|(steps, _)| steps)
                .take(left)
                .collect();
            left -= text.len();
            if !text.is_empty() {
                chosen.push((column, text));
            }
        }
        let relation = format!("{SESSION_PREFIX}{}", quote(table));
        let mut profiles = if s.is_profiled() {
            let names: Vec<&str> = chosen.iter().map(|(c, _)| *c).collect();
            nested_profiles(s.conn(), &relation, &names)?.into_iter()
        } else {
            Vec::new().into_iter()
        };
        for (column, paths) in chosen {
            let profile = profiles.next();
            let mut labels = BTreeMap::new();
            for steps in paths {
                let label = match &profile {
                    Some(profile) => profiled_label(profile, &steps)?,
                    None => floor_label(s, &relation, column, &steps)?,
                };
                if let Some(label) = label {
                    labels.insert(leaf_text(&steps), label);
                }
            }
            if !labels.is_empty() {
                out.insert((table.to_string(), column.to_string()), labels);
            }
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
    fn a_profile_labels_each_leaf_at_its_path() {
        let ty = parse_type(
            "STRUCT(city VARCHAR, lines STRUCT(\"a\"\"b\" VARCHAR)[], m MAP(VARCHAR, VARCHAR[]), gone VARCHAR)",
        )
        .unwrap();
        let profile = NestedProfile::parse(
            r#"{"type": "container.object.struct", "container": "struct", "fields": {
                "city": {"type": "geography.location.city"},
                "lines": {"type": "container.array.list", "element": {
                    "type": "container.object.struct", "fields": {
                        "a\"b": {"type": "identity.person.email"}}}},
                "m": {"type": "container.key_value.map",
                    "keys": {"type": "geography.location.country_code"},
                    "values": {"type": "container.array.list", "element": {"type": "unknown"}}}}}"#,
        )
        .unwrap();
        let mut found = Vec::new();
        leaves(&ty, &mut Vec::new(), &mut found);
        let labels: Vec<(String, Option<String>)> = found
            .iter()
            .map(|(steps, _)| (leaf_text(steps), profiled_label(&profile, steps).unwrap()))
            .collect();
        let some = |l: &str| Some(l.to_string());
        assert_eq!(
            labels,
            [
                ("city".to_string(), some("geography.location.city")),
                ("lines[*].a\"b".into(), some("identity.person.email")),
                ("m[*].key".into(), some("geography.location.country_code")),
                ("m[*].value[*]".into(), None),
                ("gone".into(), None),
            ]
        );
    }

    #[test]
    fn a_leaf_that_failed_to_classify_is_an_error() {
        let profile = NestedProfile::parse(
            r#"{"type": "container.object.struct", "fields": {
                "a": {"type": "unknown", "error": "no model"}}}"#,
        )
        .unwrap();
        let err = profiled_label(&profile, &[Step::Field("a".into())]).unwrap_err();
        assert!(err.to_string().contains("no model"), "{err}");
        // A column that failed as a whole holds no fields to look in.
        let whole = NestedProfile::parse(r#"{"type": "unknown", "error": "no model"}"#).unwrap();
        let err = profiled_label(&whole, &[Step::Field("a".into())]).unwrap_err();
        assert!(err.to_string().contains("no model"), "{err}");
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
