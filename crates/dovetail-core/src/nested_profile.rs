//! FineType's profile of a nested column, read from the JSON tree
//! `finetype_detail` returns for one.
//!
//! Each node has a `type`; a `STRUCT` holds its `fields` by name, a `LIST` or
//! `ARRAY` its `element`, a `MAP` its `keys` and `values`. A leaf FineType
//! cannot type, or left out past its own bounds (`truncated`), is `unknown`;
//! one whose classification failed is `unknown` with an `error`.

use duckdb::Connection;
use serde_json::Value;

use crate::evidence::{with_one_thread, EvidenceError};
use crate::relate::quote;

/// One node of a profile tree.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ProfileNode<'a>(&'a Value);

impl<'a> ProfileNode<'a> {
    pub(crate) fn field(self, name: &str) -> Option<Self> {
        self.0.get("fields")?.get(name).map(ProfileNode)
    }

    pub(crate) fn element(self) -> Option<Self> {
        self.0.get("element").map(ProfileNode)
    }

    pub(crate) fn keys(self) -> Option<Self> {
        self.0.get("keys").map(ProfileNode)
    }

    pub(crate) fn values(self) -> Option<Self> {
        self.0.get("values").map(ProfileNode)
    }

    /// An error when classifying this node failed. Checked on every node on
    /// the way to a leaf, since one that failed holds none of its children.
    pub(crate) fn checked(self) -> Result<Self, EvidenceError> {
        match self.0.get("error") {
            None => Ok(self),
            Some(why) => Err(EvidenceError::Session(format!(
                "FineType could not classify a nested value: {}",
                why.as_str().map_or_else(|| why.to_string(), str::to_string)
            ))),
        }
    }

    /// The node's label, `None` when FineType could not type it.
    pub(crate) fn label(self) -> Option<&'a str> {
        self.0
            .get("type")
            .and_then(Value::as_str)
            .filter(|l| *l != "unknown")
    }
}

/// A column's whole profile.
#[derive(Debug)]
pub(crate) struct NestedProfile(Value);

impl NestedProfile {
    pub(crate) fn parse(detail: &str) -> Result<NestedProfile, EvidenceError> {
        serde_json::from_str(detail)
            .map(NestedProfile)
            .map_err(|e| {
                EvidenceError::Session(format!("finetype_detail returned what is not JSON: {e}"))
            })
    }

    pub(crate) fn root(&self) -> ProfileNode<'_> {
        ProfileNode(&self.0)
    }
}

/// FineType's profile of each of `columns` of `relation`, in order, each with
/// its name as the header hint, in one statement on one thread. The session
/// must be profiled.
pub(crate) fn nested_profiles(
    conn: &Connection,
    relation: &str,
    columns: &[&str],
) -> Result<Vec<NestedProfile>, EvidenceError> {
    if columns.is_empty() {
        return Ok(Vec::new());
    }
    let select: Vec<String> = columns
        .iter()
        .map(|c| format!("finetype_detail({}, '{}')", quote(c), c.replace('\'', "''")))
        .collect();
    let sql = format!("SELECT {} FROM {relation}", select.join(", "));
    let details = with_one_thread(conn, |conn| {
        Ok(conn.query_row(&sql, [], |r| {
            (0..columns.len())
                .map(|i| r.get::<_, String>(i))
                .collect::<duckdb::Result<Vec<_>>>()
        })?)
    })?;
    details.iter().map(|d| NestedProfile::parse(d)).collect()
}
