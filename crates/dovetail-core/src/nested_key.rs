//! The answer-key format for nested data: the related tables a set of nested
//! files unpicks into, where in the files each table's rows sit, each table's
//! key and pointers, and which nested columns stay nested and why.
//!
//! A nested key is also a role answer key ([`crate::role_key`]): the same file
//! carries `role` and `why` per table, the folds and the combinations, and
//! [`crate::role_key::load_answer_key`] reads it as one. This module reads the
//! parts that only nested data has. A reference SQL script beside the key
//! builds every table, so its claims can be measured against the data.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

/// A column whose values are another table's key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pointer {
    pub column: String,
    pub table: String,
}

/// Where a table's rows are unpicked from, for a scorer: the table, landed or
/// itself unpicked, and the column paths in it. An empty `paths` is a landed
/// table itself. The scorer reads an unpicked `table` as the proposal matched
/// to it, whatever name that has, except that a table unpicked under its own
/// name (an envelope) is the landed one when nothing matched it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unpicks {
    pub table: String,
    #[serde(default)]
    pub paths: Vec<String>,
}

/// Where a table's rows come from and what identifies them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NestedTable {
    /// The files the rows are drawn from, relative to the set's directory.
    pub from: Vec<String>,
    /// Where in each file the rows sit, as a JSONPath-like note for a reader.
    pub path: String,
    /// The columns that identify a row.
    pub key: Vec<String>,
    #[serde(default)]
    pub points_at: Vec<Pointer>,
    /// The table and column paths the rows are unpicked from.
    #[serde(default)]
    pub unpicks: Option<Unpicks>,
}

/// How a nested column is kept rather than unpicked into a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KeptAs {
    Struct,
    List,
    Map,
    Variant,
}

impl KeptAs {
    /// Its name as the answer keys spell it.
    pub fn as_str(self) -> &'static str {
        match self {
            KeptAs::Struct => "struct",
            KeptAs::List => "list",
            KeptAs::Map => "map",
            KeptAs::Variant => "variant",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptNested {
    pub table: String,
    pub column: String,
    pub kept_as: KeptAs,
    pub why: String,
}

/// A column neatened in place rather than unpicked or kept as it landed.
/// `action` is one of `unwrap_struct`, `unwrap_text`, `collapse_singleton`,
/// `repack_struct`, `repack_map`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Simplified {
    pub table: String,
    pub column: String,
    pub action: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NestedKey {
    pub name: String,
    pub source: String,
    pub tables: BTreeMap<String, NestedTable>,
    #[serde(default)]
    pub kept_nested: Vec<KeptNested>,
    #[serde(default)]
    pub simplified: Vec<Simplified>,
}

/// Read a nested key. Table names are lower-cased, as role keys' are.
pub fn load_nested_key(path: &Path) -> Result<NestedKey, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut key: NestedKey =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut tables = BTreeMap::new();
    for (name, mut t) in key.tables {
        for p in &mut t.points_at {
            p.table = p.table.to_lowercase();
        }
        let lower = name.to_lowercase();
        if tables.insert(lower.clone(), t).is_some() {
            return Err(format!(
                "{}: table `{lower}` appears twice, ignoring case",
                path.display()
            ));
        }
    }
    key.tables = tables;
    for k in &mut key.kept_nested {
        k.table = k.table.to_lowercase();
    }
    for s in &mut key.simplified {
        s.table = s.table.to_lowercase();
    }
    for t in key.tables.values_mut() {
        if let Some(u) = &mut t.unpicks {
            u.table = u.table.to_lowercase();
        }
    }
    Ok(key)
}

/// The permanent tables a SQL script creates with `CREATE [OR REPLACE] TABLE
/// [IF NOT EXISTS] <name>`, keywords in any case, lower-cased. A temporary
/// table, a view or a macro is not one of the set's tables. A statement is
/// read from the start of its line, so the script writes one per line.
pub fn created_tables(sql: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for line in sql.lines() {
        let upper: Vec<String> = line
            .split_whitespace()
            .map(str::to_ascii_uppercase)
            .collect();
        let words: Vec<&str> = upper.iter().map(String::as_str).collect();
        let after = match words.as_slice() {
            ["CREATE", "OR", "REPLACE", "TABLE", ..] => 4,
            ["CREATE", "TABLE", ..] => 2,
            _ => continue,
        };
        let skip = match words[after..] {
            ["IF", "NOT", "EXISTS", ..] => 3,
            _ => 0,
        };
        if let Some(name) = line.split_whitespace().nth(after + skip) {
            let name = name.split('(').next().unwrap_or_default();
            let name = name.trim_end_matches(';').trim_matches('"');
            if !name.is_empty() {
                names.insert(name.to_lowercase());
            }
        }
    }
    names
}

/// What is wrong with a nested key on its own terms, needing no data: every
/// table has files, a key, and pointers at tables of the key with a one-column
/// key; every kept or simplified column names a table of the key; every
/// table is unpicked from a table of the key (a root, from itself); and the
/// tables are exactly those the role tables list and the SQL creates.
pub fn consistency_problems(
    key: &NestedKey,
    role_tables: &BTreeSet<String>,
    sql_tables: &BTreeSet<String>,
) -> Vec<String> {
    let mut problems = Vec::new();
    for (name, t) in &key.tables {
        if t.from.is_empty() {
            problems.push(format!("`{name}`: no source file"));
        }
        if t.key.is_empty() {
            problems.push(format!("`{name}`: no key"));
        }
        for p in &t.points_at {
            match key.tables.get(&p.table) {
                None => problems.push(format!(
                    "`{name}.{}` points at `{}`, not a table of the key",
                    p.column, p.table
                )),
                Some(parent) if parent.key.len() != 1 => problems.push(format!(
                    "`{name}.{}` points at `{}`, whose key is not one column",
                    p.column, p.table
                )),
                Some(_) => {}
            }
        }
        if let Some(u) = &t.unpicks {
            let own_root = u.paths.is_empty() && u.table == *name;
            if !own_root && !key.tables.contains_key(&u.table) {
                problems.push(format!(
                    "`{name}` unpicks `{}`, not a table of the key",
                    u.table
                ));
            }
        }
    }
    for k in &key.kept_nested {
        if !key.tables.contains_key(&k.table) {
            problems.push(format!(
                "kept `{}.{}`: no such table in the key",
                k.table, k.column
            ));
        }
    }
    for s in &key.simplified {
        if !key.tables.contains_key(&s.table) {
            problems.push(format!(
                "simplified `{}.{}`: no such table in the key",
                s.table, s.column
            ));
        }
    }
    let ours: BTreeSet<String> = key.tables.keys().cloned().collect();
    for missing in role_tables.difference(&ours) {
        problems.push(format!("`{missing}` has a role but no source or key"));
    }
    for missing in ours.difference(role_tables) {
        problems.push(format!("`{missing}` has a source but no role"));
    }
    for missing in ours.difference(sql_tables) {
        problems.push(format!("`{missing}` is not built by the SQL"));
    }
    for extra in sql_tables.difference(&ours) {
        problems.push(format!(
            "the SQL builds `{extra}`, which the key does not list"
        ));
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(key: &[&str], points_at: &[(&str, &str)]) -> NestedTable {
        NestedTable {
            from: vec!["f.json".into()],
            path: "[*]".into(),
            key: key.iter().map(|s| s.to_string()).collect(),
            points_at: points_at
                .iter()
                .map(|(c, t)| Pointer {
                    column: c.to_string(),
                    table: t.to_string(),
                })
                .collect(),
            unpicks: None,
        }
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn created_tables_skips_views_and_macros() {
        let sql = "CREATE OR REPLACE TEMP VIEW v AS SELECT 1;\n\
                   CREATE OR REPLACE TEMP MACRO m(x) AS x;\n\
                   CREATE OR REPLACE TABLE Formula AS SELECT 1;\n\
                   CREATE TABLE \"bottle_file\" AS SELECT 1;\n\
                   create or replace table lower_case AS SELECT 1;\n\
                   CREATE TABLE IF NOT EXISTS guarded AS SELECT 1;\n\
                   CREATE TABLE with_columns(a INT);\n\
                   CREATE TEMP TABLE scratch AS SELECT 1;\n\
                   -- CREATE TABLE commented AS SELECT 1;";
        assert_eq!(
            created_tables(sql),
            set(&[
                "formula",
                "bottle_file",
                "lower_case",
                "guarded",
                "with_columns"
            ])
        );
    }

    #[test]
    fn a_consistent_key_has_no_problems() {
        let key = NestedKey {
            name: "t".into(),
            source: "s".into(),
            tables: BTreeMap::from([
                ("parent".into(), table(&["id"], &[])),
                ("child".into(), table(&["id", "n"], &[("id", "parent")])),
            ]),
            kept_nested: vec![KeptNested {
                table: "parent".into(),
                column: "tags".into(),
                kept_as: KeptAs::List,
                why: "plain".into(),
            }],
            simplified: Vec::new(),
        };
        let names = set(&["parent", "child"]);
        assert_eq!(
            consistency_problems(&key, &names, &names),
            Vec::<String>::new()
        );
    }

    #[test]
    fn each_kind_of_inconsistency_is_named() {
        let key = NestedKey {
            name: "t".into(),
            source: "s".into(),
            tables: BTreeMap::from([
                ("wide".into(), table(&["a", "b"], &[])),
                ("child".into(), table(&[], &[("w", "wide"), ("g", "ghost")])),
            ]),
            kept_nested: vec![KeptNested {
                table: "nowhere".into(),
                column: "c".into(),
                kept_as: KeptAs::Map,
                why: "x".into(),
            }],
            simplified: Vec::new(),
        };
        let problems = consistency_problems(
            &key,
            &set(&["wide", "child", "extra_role"]),
            &set(&["wide", "extra_sql"]),
        );
        for expected in [
            "`child`: no key",
            "`child.w` points at `wide`, whose key is not one column",
            "`child.g` points at `ghost`, not a table of the key",
            "kept `nowhere.c`: no such table in the key",
            "`extra_role` has a role but no source or key",
            "`child` is not built by the SQL",
            "the SQL builds `extra_sql`, which the key does not list",
        ] {
            assert!(
                problems.iter().any(|p| p == expected),
                "missing `{expected}` in {problems:#?}"
            );
        }
    }

    #[test]
    fn where_a_table_is_unpicked_from_must_be_a_table_of_the_key() {
        let mut child = table(&["id", "n"], &[("id", "parent")]);
        child.unpicks = Some(Unpicks {
            table: "ghost".into(),
            paths: vec!["items".into()],
        });
        let mut parent = table(&["id"], &[]);
        parent.unpicks = Some(Unpicks {
            table: "elsewhere".into(),
            paths: Vec::new(),
        });
        let key = NestedKey {
            name: "t".into(),
            source: "s".into(),
            tables: BTreeMap::from([("parent".into(), parent), ("child".into(), child)]),
            kept_nested: Vec::new(),
            simplified: vec![Simplified {
                table: "nowhere".into(),
                column: "c".into(),
                action: "unwrap_text".into(),
            }],
        };
        let names = set(&["parent", "child"]);
        let problems = consistency_problems(&key, &names, &names);
        for expected in [
            "`child` unpicks `ghost`, not a table of the key",
            "`parent` unpicks `elsewhere`, not a table of the key",
            "simplified `nowhere.c`: no such table in the key",
        ] {
            assert!(
                problems.iter().any(|p| p == expected),
                "missing `{expected}` in {problems:#?}"
            );
        }
    }
}
