//! unpick_sql: the DuckDB SQL for each unpicking decision.
//!
//! [`extraction_sql`] builds a proposed table from its parent,
//! [`parent_sql`] builds the parent without the paths it gives up and with
//! the paths it neatens rewritten, and [`simplify_expr`] is the expression
//! that neatens one path. Each is a [`Template`] over named relations, so the
//! caller decides what each name reads: a session's view, the explorer's own
//! file, or an earlier template inlined.
//!
//! Every statement keeps row lineage: a child row carries its parent's key,
//! and where an element has no key of its own, its 1-based `position` in its
//! list. A NULL or empty list, map or struct makes no child rows and never an
//! error. Every identifier is double-quoted and every literal has its `'`
//! doubled, so a name such as `from`, `#text` or `a "b` reads as itself.
//!
//! A parent with no key points its children at [`PARENT_ROW`], its row
//! number. That number must be computed once: the caller materialises
//! [`numbered_sql`] and hands that relation to both the parent's template and
//! each child's under the parent's name.

use std::collections::{BTreeMap, BTreeSet};

use crate::nested_evidence::{KEY_VALUE_EXTRA_NAMES, KEY_VALUE_KEY_NAMES, KEY_VALUE_VALUE_NAMES};
use crate::nested_type::{path_text, NestedType};
use crate::relate::quote;
use crate::unpick::{
    item_column_for, singular, Action, Decision, ExtractKind, Extraction, SimplifyKind, Target,
    KEY_COLUMN, PARENT_ROW, SOURCE_COLUMN,
};

/// The column a map's or a struct's values land in when they are not a
/// struct whose fields spread.
pub const VALUE_COLUMN: &str = "value";

/// The alias the parent relation is read under.
const PARENT_ALIAS: &str = "dovetail_parent";
/// The alias of the subquery holding the unnested elements.
const ROWS_ALIAS: &str = "dovetail_rows";
/// The column an unnested element is held in before its fields spread.
const ELEMENT: &str = "dovetail_element";
/// Lambda parameters, named so no column they read is shadowed.
const LAMBDA_X: &str = "dovetail_x";
const LAMBDA_I: &str = "dovetail_i";
const LAMBDA_Y: &str = "dovetail_y";

// --- Templates ---------------------------------------------------------------

/// A query over named base relations. `{{name}}` in `text` stands for the relation `name`.
///
/// `{{}}` stands for a literal `{`, so an identifier or a literal holding
/// braces cannot be read as a placeholder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    pub text: String,
}

impl Template {
    /// The names it reads, sorted, deduplicated.
    pub fn tables(&self) -> Vec<String> {
        let mut names = BTreeSet::new();
        self.walk(&mut |piece| {
            if let Piece::Relation(name) = piece {
                names.insert(name.to_string());
            }
        });
        names.into_iter().collect()
    }

    /// The SQL, each placeholder replaced by what `relation` gives for its name.
    pub fn render(&self, relation: &dyn Fn(&str) -> String) -> String {
        let mut out = String::with_capacity(self.text.len());
        self.walk(&mut |piece| match piece {
            Piece::Text(text) => out.push_str(text),
            Piece::Relation(name) => out.push_str(&relation(name)),
        });
        out
    }

    /// A template with each relation `with` names replaced by that template,
    /// in parentheses, as a subquery: `FROM {{t}} AS x` becomes `FROM (...) AS
    /// x`. A relation `with` leaves alone stays a placeholder, and literal
    /// braces stay escaped, so the result is a template too.
    pub fn inline(&self, with: &dyn Fn(&str) -> Option<Template>) -> Template {
        let mut text = String::with_capacity(self.text.len());
        self.walk(&mut |piece| match piece {
            Piece::Text(t) => text.push_str(&escaped(t)),
            Piece::Relation(name) => match with(name) {
                Some(inner) => {
                    text.push('(');
                    text.push_str(&inner.text);
                    text.push(')');
                }
                None => {
                    text.push_str("{{");
                    text.push_str(name);
                    text.push_str("}}");
                }
            },
        });
        Template { text }
    }

    fn walk<'a>(&'a self, visit: &mut dyn FnMut(Piece<'a>)) {
        let mut rest = self.text.as_str();
        while let Some(open) = rest.find("{{") {
            visit(Piece::Text(&rest[..open]));
            let after = &rest[open + 2..];
            let Some(close) = after.find("}}") else {
                visit(Piece::Text(&rest[open..]));
                return;
            };
            match &after[..close] {
                "" => visit(Piece::Text("{")),
                name => visit(Piece::Relation(name)),
            }
            rest = &after[close + 2..];
        }
        visit(Piece::Text(rest));
    }
}

enum Piece<'a> {
    Text(&'a str),
    Relation(&'a str),
}

/// The placeholder for the relation `name`. A name holding a brace cannot be
/// told from the placeholder's own and is refused.
fn relation(name: &str) -> Result<String, String> {
    if name.contains(['{', '}']) {
        return Err(format!(
            "the relation name {name:?} holds a brace, which a template cannot carry"
        ));
    }
    Ok(format!("{{{{{name}}}}}"))
}

/// Text with every `{` written as `{{}}`, so it renders as itself.
fn escaped(text: &str) -> String {
    text.replace('{', "{{}}")
}

/// A quoted identifier, safe inside a template.
fn q(ident: &str) -> String {
    escaped(&quote(ident))
}

/// A string literal, safe inside a template.
fn lit(value: &str) -> String {
    escaped(&format!("'{}'", value.replace('\'', "''")))
}

/// The path as an expression: `"a"."b"."c"`, safe inside a template.
fn expr(path: &[String]) -> String {
    path.iter().map(|p| q(p)).collect::<Vec<_>>().join(".")
}

/// A dotted `column_path` as its parts.
fn parts(path: &str) -> Vec<String> {
    path.split('.').map(str::to_string).collect()
}

fn from(parent: &str) -> Result<String, String> {
    Ok(format!("{} AS {}", relation(parent)?, q(PARENT_ALIAS)))
}

/// The relation `table` with its row number first, as [`PARENT_ROW`].
///
/// Its result must be held, as a table, and read by the parent's template and
/// its children's, so both see one numbering. The numbering is stable only
/// within that one materialisation: another run may number the rows
/// differently, so nothing should persist `parent_row` values or compare them
/// across runs. `columns` are the table's own, and one already named
/// `parent_row` is an error rather than a second column of that name. Only
/// they are selected, by name, so a relation read with more columns (a
/// file's table with its lineage columns) gives the same ones.
pub fn numbered_sql(table: &str, columns: &[(String, NestedType)]) -> Result<Template, String> {
    refuse_parent_row(table, columns)?;
    Ok(Template {
        text: format!(
            "SELECT row_number() OVER () AS {}, {} FROM {}",
            q(PARENT_ROW),
            column_list(columns),
            relation(table)?
        ),
    })
}

/// How a query numbers the rows of a parent with no key as [`PARENT_ROW`].
/// Ordered so the less reproducible is greater.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RowNumbering {
    /// By a table's `rowid` in the file ([`rowid_numbered_sql`]): the same on
    /// every run, for as long as the file's table is not rewritten.
    Rowid,
    /// By `row_number()` ([`numbered_sql`]): afresh each time the query runs,
    /// so two runs agree only while the source's row order does.
    Afresh,
}

/// `columns`' names, quoted, comma separated.
fn column_list(columns: &[(String, NestedType)]) -> String {
    columns
        .iter()
        .map(|(n, _)| q(n))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The table `table` of a DuckDB file with its `rowid` first, as
/// [`PARENT_ROW`]: a numbering read in place and the same on every run, for
/// as long as the file's table is not rewritten. `table` must be a table,
/// not a view, since only a table has a `rowid`, and must have no column
/// named `rowid`, which would shadow it. Only `columns` are selected.
pub fn rowid_numbered_sql(
    table: &str,
    columns: &[(String, NestedType)],
) -> Result<Template, String> {
    refuse_parent_row(table, columns)?;
    Ok(Template {
        text: format!(
            "SELECT rowid AS {}, {} FROM {}",
            q(PARENT_ROW),
            column_list(columns),
            relation(table)?
        ),
    })
}

fn refuse_parent_row(table: &str, columns: &[(String, NestedType)]) -> Result<(), String> {
    if columns
        .iter()
        .any(|(n, _)| n.eq_ignore_ascii_case(PARENT_ROW))
    {
        return Err(format!(
            "{table} already has a column named {PARENT_ROW}, so its rows cannot be numbered under that name"
        ));
    }
    Ok(())
}

// --- Column names ------------------------------------------------------------

/// The output columns of one SELECT, names compared ignoring case as DuckDB
/// does. The columns the table adds (the pointers, the position, a map's
/// key, a combined table's source column) take their names first, through
/// [`Names::generate`]. An element column whose name is taken then takes
/// `_2`, `_3` and so on, unless the extraction names it as a key or pointer
/// column: renaming that would leave the key or pointer naming the wrong
/// column, so it is an error. A key entry that is an added column's name is
/// that column, never an element's.
struct Names {
    taken: BTreeSet<String>,
    fixed: BTreeSet<String>,
}

impl Names {
    /// A column the table adds: it satisfies any key entry of its name, so an
    /// element column of that name is renamed rather than refused.
    fn generate(&mut self, want: &str) -> Result<String, String> {
        if !self.taken.insert(want.to_lowercase()) {
            return Err(format!(
                "the column {want} the table adds shares its name with a pointer column"
            ));
        }
        self.fixed.remove(&want.to_lowercase());
        Ok(want.to_string())
    }

    fn take(&mut self, want: &str) -> Result<String, String> {
        if self.taken.insert(want.to_lowercase()) {
            return Ok(want.to_string());
        }
        if self.fixed.contains(&want.to_lowercase()) {
            return Err(format!(
                "the key or pointer column {want} shares its name with another column of the table"
            ));
        }
        let mut n = 2;
        loop {
            let name = format!("{want}_{n}");
            if self.taken.insert(name.to_lowercase()) {
                return Ok(name);
            }
            n += 1;
        }
    }
}

/// `source` as output columns: a struct's fields one column each, anything
/// else one column named `whole`.
fn spread(
    source: &str,
    ty: &NestedType,
    whole: &str,
    names: &mut Names,
) -> Result<Vec<String>, String> {
    match ty {
        NestedType::Struct(fields) => fields
            .iter()
            .map(|(f, _)| Ok(format!("{source}.{} AS {}", q(f), q(&names.take(f)?))))
            .collect(),
        _ => Ok(vec![format!("{source} AS {}", q(&names.take(whole)?))]),
    }
}

// --- Extractions -------------------------------------------------------------

/// What every SELECT of one proposed table shares.
struct Child<'a> {
    parent: &'a str,
    /// The name of an element's place in its list; see
    /// [`Extraction::position_column`].
    position: String,
    /// Each pointer column: the parent's column it reads, and its name here.
    pointers: Vec<(String, String)>,
    /// The key and pointing columns besides the pointers, lower-cased.
    fixed: BTreeSet<String>,
}

impl<'a> Child<'a> {
    fn new(e: &'a Extraction) -> Child<'a> {
        let sources = if e.parent_key.is_empty() {
            vec![PARENT_ROW.to_string()]
        } else {
            e.parent_key.clone()
        };
        let pointers: Vec<(String, String)> =
            sources.into_iter().zip(e.pointer_columns()).collect();
        let own: BTreeSet<String> = pointers.iter().map(|(_, n)| n.to_lowercase()).collect();
        let fixed = e
            .key
            .iter()
            .chain(e.targets.iter().map(|t| &t.column))
            .map(|n| n.to_lowercase())
            .filter(|n| !own.contains(n))
            .collect();
        Child {
            parent: &e.parent,
            position: e.position_column(),
            pointers,
            fixed,
        }
    }

    fn names(&self) -> Names {
        Names {
            taken: self
                .pointers
                .iter()
                .map(|(_, n)| n.to_lowercase())
                .collect(),
            fixed: self.fixed.clone(),
        }
    }

    /// The pointers as the inner SELECT reads them from the parent.
    fn inner(&self) -> Vec<String> {
        self.pointers
            .iter()
            .map(|(source, name)| {
                if source == name {
                    q(name)
                } else {
                    format!("{} AS {}", q(source), q(name))
                }
            })
            .collect()
    }

    /// The pointers as the outer SELECT names them.
    fn outer(&self) -> Vec<String> {
        self.pointers.iter().map(|(_, n)| q(n)).collect()
    }

    /// The inner and outer columns of the pointers, then of a combined
    /// table's source column holding `label`.
    fn lead(
        &self,
        tag: Option<(&str, &str)>,
        names: &mut Names,
    ) -> Result<(Vec<String>, Vec<String>), String> {
        let mut inner = self.inner();
        let mut outer = self.outer();
        if let Some((source, label)) = tag {
            let name = q(&names.generate(source)?);
            inner.push(format!("{} AS {name}", lit(label)));
            outer.push(name);
        }
        Ok((inner, outer))
    }

    fn from(&self) -> Result<String, String> {
        from(self.parent)
    }
}

/// The child table of an extraction: a SELECT over the parent.
///
/// Every child row carries the parent's pointer first: each of the parent's
/// `parent_key` columns, named as [`Extraction::pointer_columns`] says
/// (by [`pointer_name`](crate::unpick::pointer_name) unless `pointers` names them: `orders.id` becomes
/// `order_id`), or [`PARENT_ROW`] when `parent_key` is empty, read from the
/// relation [`numbered_sql`] made. An element's place is named by
/// [`Extraction::position_column`]. `path_types` holds the type of each path
/// the extraction consumes, by its dotted `column_path`.
///
/// The columns the table adds (pointers, position, item, source and key
/// columns) take their names first. A `key` entry naming one of them is that
/// column, and an element column of the same name takes `_2`, `_3` and so
/// on, as does any other element column whose name is taken. Only a `key` or
/// `targets` entry naming an element column cannot move, and a clash on it
/// is an error.
pub fn extraction_sql(
    e: &Extraction,
    path_types: &BTreeMap<String, NestedType>,
) -> Result<Template, String> {
    if e.paths.is_empty() {
        return Err(format!("{}: no path to extract", e.name));
    }
    let child = Child::new(e);
    let ty = |path: &str| {
        path_types
            .get(path)
            .ok_or_else(|| format!("{}: no type for the path {path}", e.name))
    };
    let first = &e.paths[0];
    let text = match e.kind {
        ExtractKind::Envelope => {
            return Err(format!(
                "{}: an envelope replaces its whole table and is built with it",
                e.name
            ))
        }
        ExtractKind::ListOfKeys => {
            let item = item_name(e, first);
            list_of_keys(&child, (first, ty(first)?), &item, None)?
        }
        ExtractKind::ListOfRecords | ExtractKind::SubtypeArray => list_of_records(
            &child,
            (first, ty(first)?),
            &item_name(e, first),
            None,
            e.filter.as_deref(),
        )?,
        ExtractKind::MapKeys => map_keys(&child, first, ty(first)?, e)?,
        ExtractKind::HomogeneousStruct => homogeneous_struct(&child, first, ty(first)?, e)?,
        ExtractKind::ZippedArrays => {
            let typed = e
                .paths
                .iter()
                .map(|p| Ok((p.as_str(), ty(p)?)))
                .collect::<Result<Vec<_>, String>>()?;
            zipped(&child, &typed, &e.targets)?
        }
        ExtractKind::CombinedSiblings => {
            let source = e.source_column.as_deref().unwrap_or(SOURCE_COLUMN);
            let labels = source_labels(&e.paths);
            // A record that is no struct lands in one column, named alike
            // in every list so the lists stack.
            let whole = item_name(e, first);
            let mut selects = Vec::new();
            for (path, label) in e.paths.iter().zip(&labels) {
                let tag = Some((source, label.as_str()));
                selects.push(match &e.item_column {
                    Some(item) => list_of_keys(&child, (path, ty(path)?), item, tag)?,
                    None => list_of_records(&child, (path, ty(path)?), &whole, tag, None)?,
                });
            }
            selects
                .iter()
                .map(|s| format!("({s})"))
                .collect::<Vec<_>>()
                .join(" UNION ALL BY NAME ")
        }
    };
    Ok(Template { text })
}

/// The column a list's items land in when they are not structs: the
/// proposer's name, or the singular of the path's last segment.
fn item_name(e: &Extraction, path: &str) -> String {
    e.item_column
        .clone()
        .unwrap_or_else(|| singular(last_segment(path)))
}

fn last_segment(path: &str) -> &str {
    path.rsplit('.').next().unwrap_or(path)
}

/// The value naming each combined list: its last segment, or its whole path
/// when two lists share a last segment.
fn source_labels(paths: &[String]) -> Vec<String> {
    let lasts: Vec<&str> = paths.iter().map(|p| last_segment(p)).collect();
    let distinct = lasts.iter().collect::<BTreeSet<_>>().len() == lasts.len();
    paths
        .iter()
        .zip(lasts)
        .map(|(p, l)| if distinct { l.to_string() } else { p.clone() })
        .collect()
}

fn element_of<'a>(path: &str, ty: &'a NestedType) -> Result<&'a NestedType, String> {
    match ty {
        NestedType::List(e) | NestedType::Array(e, _) => Ok(e),
        other => Err(format!("{path} is a {}, not a list", other.to_sql())),
    }
}

/// `SELECT DISTINCT` the pointer and each non-null element: a list may repeat
/// a value, and the distinct pair is the table's key. A JSON element is its
/// string, or its first key when it is an object.
fn list_of_keys(
    child: &Child,
    (path, ty): (&str, &NestedType),
    item: &str,
    tag: Option<(&str, &str)>,
) -> Result<String, String> {
    let element = element_of(path, ty)?;
    let mut names = child.names();
    let (mut inner, mut outer) = child.lead(tag, &mut names)?;
    let item = q(&names.take(item)?);
    let values = key_values(&expr(&parts(path)), element);
    inner.push(format!("unnest({values}) AS {item}"));
    outer.push(item.clone());
    Ok(format!(
        "SELECT DISTINCT {} FROM (SELECT {} FROM {}) AS {} WHERE {item} IS NOT NULL",
        outer.join(", "),
        inner.join(", "),
        child.from()?,
        q(ROWS_ALIAS)
    ))
}

/// A list of keys as the values its items land as: a `JSON` key's text (a
/// string's own text, an object's first key), any other element as it is.
fn key_values(list: &str, element: &NestedType) -> String {
    if *element == NestedType::Json {
        let x = q(LAMBDA_X);
        format!(
            "list_transform({list}, lambda {x}: CASE WHEN json_type({x}) = 'VARCHAR' \
             THEN json_extract_string({x}, '$') ELSE json_keys({x})[1] END)"
        )
    } else {
        list.to_string()
    }
}

/// The pointer, the element's 1-based position, a subtype's discriminator,
/// then the element's fields spread, or the element whole as `whole`. A NULL
/// element is no record and makes no row; the positions of the others still
/// count it.
fn list_of_records(
    child: &Child,
    (path, ty): (&str, &NestedType),
    whole: &str,
    tag: Option<(&str, &str)>,
    filter: Option<&str>,
) -> Result<String, String> {
    let element = element_of(path, ty)?;
    let mut names = child.names();
    let (mut inner, mut outer) = child.lead(tag, &mut names)?;
    let list = expr(&parts(path));
    let position = q(&names.generate(&child.position)?);
    inner.push(format!("generate_subscripts({list}, 1) AS {position}"));
    outer.push(position);
    let mut only_filled = String::new();
    if let Some(f) = filter {
        let name = q(&names.take(last_segment(f))?);
        inner.push(format!("{} AS {name}", expr(&parts(f))));
        outer.push(name);
        only_filled = format!(" WHERE {list} IS NOT NULL");
    }
    let el = q(ELEMENT);
    inner.push(format!("unnest({list}) AS {el}"));
    outer.extend(spread(&el, element, whole, &mut names)?);
    Ok(format!(
        "SELECT {} FROM (SELECT {} FROM {}{only_filled}) AS {} WHERE {el} IS NOT NULL",
        outer.join(", "),
        inner.join(", "),
        child.from()?,
        q(ROWS_ALIAS)
    ))
}

/// The pointer, each entry's key, and its value: a struct's fields spread,
/// anything else as [`VALUE_COLUMN`].
fn map_keys(child: &Child, path: &str, ty: &NestedType, e: &Extraction) -> Result<String, String> {
    let NestedType::Map(_, value) = ty else {
        return Err(format!("{path} is a {}, not a map", ty.to_sql()));
    };
    let entries = format!("map_entries({})", expr(&parts(path)));
    unpivoted(child, &entries, value, e, None)
}

/// A struct whose field names are values: one row per non-null field, its
/// name as the key and its value spread as a map's is.
fn homogeneous_struct(
    child: &Child,
    path: &str,
    ty: &NestedType,
    e: &Extraction,
) -> Result<String, String> {
    let NestedType::Struct(fields) = ty else {
        return Err(format!("{path} is a {}, not a struct", ty.to_sql()));
    };
    let Some((_, value)) = fields.first() else {
        return Err(format!("{path} has no field"));
    };
    if fields.iter().any(|(_, t)| t != value) {
        return Err(format!("{path}: its fields are not all of one type"));
    }
    let base = expr(&parts(path));
    let pairs: Vec<String> = fields
        .iter()
        .map(|(f, _)| {
            format!(
                "struct_pack({} := {}, {} := {base}.{})",
                q(KEY_COLUMN),
                lit(f),
                q(VALUE_COLUMN),
                q(f)
            )
        })
        .collect();
    let entries = format!("[{}]", pairs.join(", "));
    unpivoted(child, &entries, value, e, Some(&base))
}

/// Rows from a list of `{key, value}` entries: the pointer, the key, the
/// value spread. A NULL value, as a struct's empty field, makes no row.
fn unpivoted(
    child: &Child,
    entries: &str,
    value: &NestedType,
    e: &Extraction,
    filled: Option<&str>,
) -> Result<String, String> {
    let mut names = child.names();
    let el = q(ELEMENT);
    let key = q(&names.generate(e.item_column.as_deref().unwrap_or(KEY_COLUMN))?);
    let mut inner = child.inner();
    inner.push(format!("unnest({entries}) AS {el}"));
    let mut outer = child.outer();
    outer.push(format!("{el}.{} AS {key}", q(KEY_COLUMN)));
    let value_expr = format!("{el}.{}", q(VALUE_COLUMN));
    outer.extend(spread(&value_expr, value, VALUE_COLUMN, &mut names)?);
    let only_filled = filled
        .map(|f| format!(" WHERE {f} IS NOT NULL"))
        .unwrap_or_default();
    let mut sql = format!(
        "SELECT {} FROM (SELECT {} FROM {}{only_filled}) AS {}",
        outer.join(", "),
        inner.join(", "),
        child.from()?,
        q(ROWS_ALIAS)
    );
    if filled.is_some() {
        sql.push_str(&format!(" WHERE {value_expr} IS NOT NULL"));
    }
    Ok(sql)
}

/// Lists unnested in lockstep, one row per position up to the longest list in
/// the row, the shorter padded with NULL. A scalar list lands in the column
/// the proposer names its items ([`item_column_for`]); a list of structs
/// spreads.
fn zipped(
    child: &Child,
    lists: &[(&str, &NestedType)],
    targets: &[Target],
) -> Result<String, String> {
    let mut names = child.names();
    let position = q(&names.generate(&child.position)?);
    let pointers: Vec<String> = child.pointers.iter().map(|(_, n)| n.clone()).collect();
    let lengths: Vec<String> = lists
        .iter()
        .map(|(p, _)| format!("coalesce(len({}), 0)", expr(&parts(p))))
        .collect();
    let mut inner = child.inner();
    inner.push(format!(
        "unnest(range(1, greatest({}) + 1)) AS {position}",
        lengths.join(", ")
    ));
    let mut outer = child.outer();
    outer.push(position);
    for (i, (path, ty)) in lists.iter().enumerate() {
        let element = element_of(path, ty)?;
        let held = q(&format!("{ELEMENT}_{}", i + 1));
        let item = item_column_for(path, &pointers);
        // A list of keys (its item column points) lands its keys as a list
        // of keys alone does: a `JSON` key as text. Other lists land whole.
        let list = expr(&parts(path));
        let values = if targets.iter().any(|t| t.column.eq_ignore_ascii_case(&item)) {
            key_values(&list, element)
        } else {
            list
        };
        inner.push(format!("unnest({values}) AS {held}"));
        outer.extend(spread(&held, element, &item, &mut names)?);
    }
    Ok(format!(
        "SELECT {} FROM (SELECT {} FROM {}) AS {}",
        outer.join(", "),
        inner.join(", "),
        child.from()?,
        q(ROWS_ALIAS)
    ))
}

// --- The parent --------------------------------------------------------------

/// The parent after its decisions: every column kept as it is, except extracted paths removed
/// (a struct losing fields is rebuilt with struct_pack over the rest; a struct left with no
/// field is dropped) and simplified paths rewritten. Adds `parent_row` when `with_row` is set.
///
/// With `with_row`, the relation `table` must be the one [`numbered_sql`]
/// made, so the parent and its children read one numbering; `parent_row`
/// comes first. `repack_keys` holds, by `column_path`, the keys a
/// [`SimplifyKind::RepackStruct`] makes fields of, as [`repack_keys_sql`]
/// reads them. A decision on a path the table does not have is an error.
pub fn parent_sql(
    table: &str,
    columns: &[(String, NestedType)],
    decisions: &[Decision],
    with_row: bool,
    repack_keys: &BTreeMap<String, Vec<String>>,
) -> Result<Template, String> {
    let plan: BTreeMap<&str, &Decision> = decisions
        .iter()
        .filter(|d| d.table == table && d.action != Action::KeepNested)
        .map(|d| (d.column_path.as_str(), d))
        .collect();
    let mut cx = Rebuild {
        plan: &plan,
        repack_keys,
        used: BTreeSet::new(),
    };
    let mut select = Vec::new();
    if with_row {
        refuse_parent_row(table, columns)?;
        select.push(q(PARENT_ROW));
    }
    for (name, ty) in columns {
        let mut path = vec![name.clone()];
        let Some(rewritten) = cx.rebuild(&mut path, ty)? else {
            continue;
        };
        if rewritten == q(name) {
            select.push(rewritten);
        } else {
            select.push(format!("{rewritten} AS {}", q(name)));
        }
    }
    if let Some(missing) = plan.keys().find(|p| !cx.used.contains(**p)) {
        return Err(format!("{table} has no column at {missing}"));
    }
    if select.is_empty() {
        return Err(format!("{table}: every column is extracted"));
    }
    Ok(Template {
        text: format!("SELECT {} FROM {}", select.join(", "), from(table)?),
    })
}

struct Rebuild<'a> {
    plan: &'a BTreeMap<&'a str, &'a Decision>,
    repack_keys: &'a BTreeMap<String, Vec<String>>,
    used: BTreeSet<String>,
}

impl Rebuild<'_> {
    /// The expression for `path` after the plan, or `None` when nothing of it
    /// stays.
    fn rebuild(
        &mut self,
        path: &mut Vec<String>,
        ty: &NestedType,
    ) -> Result<Option<String>, String> {
        let text = path_text(path);
        if let Some(d) = self.plan.get(text.as_str()) {
            self.used.insert(text.clone());
            return match (d.action, &d.extraction, d.simplify) {
                (Action::ExtractTable, Some(x), _) if x.kind == ExtractKind::Envelope => Err(
                    format!("{text}: an envelope replaces its whole table and is built with it"),
                ),
                (Action::ExtractTable, ..) => Ok(None),
                (Action::SimplifyOrRepack, _, Some(kind)) => {
                    let keys = self.repack_keys.get(&text).map_or(&[][..], Vec::as_slice);
                    simplify_expr(path, ty, kind, keys).map(Some)
                }
                _ => Err(format!("{text}: a neatening decision names no kind")),
            };
        }
        let below = format!("{text}.");
        if !self.plan.keys().any(|p| p.starts_with(&below)) {
            return Ok(Some(expr(path)));
        }
        let NestedType::Struct(fields) = ty else {
            return Ok(Some(expr(path)));
        };
        let mut kept = Vec::new();
        for (name, field) in fields {
            path.push(name.clone());
            let rebuilt = self.rebuild(path, field);
            path.pop();
            if let Some(x) = rebuilt? {
                kept.push(format!("{} := {x}", q(name)));
            }
        }
        if kept.is_empty() {
            return Ok(None);
        }
        let whole = expr(path);
        Ok(Some(format!(
            "CASE WHEN {whole} IS NULL THEN NULL ELSE struct_pack({}) END",
            kept.join(", ")
        )))
    }
}

// --- Neatening ---------------------------------------------------------------

/// The expression that neatens one path in place.
///
/// `keys` are the fields a [`SimplifyKind::RepackStruct`] makes, which it
/// sorts; other kinds ignore them. A key-value list's key and value fields are
/// found by name as measurement finds them. A NULL or empty list repacks to a
/// NULL struct; a repacked map is NULL for a NULL list and empty for an empty
/// one.
///
/// The proposer never repacks a list whose key repeats within a row of the
/// sample. A repeat in a row the sample did not show is caught here as a
/// safety net: both repacks keep the first value of the key and skip a NULL
/// key, and the full pass counts such rows with [`repack_duplicates_sql`] to
/// warn about them.
pub fn simplify_expr(
    path: &[String],
    ty: &NestedType,
    kind: SimplifyKind,
    keys: &[String],
) -> Result<String, String> {
    let p = expr(path);
    let at = path_text(path);
    match kind {
        SimplifyKind::UnwrapStruct => match ty {
            NestedType::Struct(fields) if fields.len() == 1 => {
                Ok(format!("{p}.{}", q(&fields[0].0)))
            }
            _ => Err(format!(
                "{at} is a {}, not a struct of one field",
                ty.to_sql()
            )),
        },
        SimplifyKind::UnwrapText => match ty {
            NestedType::Struct(fields) if fields.iter().any(|(f, _)| f == "#text") => {
                Ok(format!("{p}.{}", q("#text")))
            }
            _ => Err(format!("{at} is a {}, with no #text field", ty.to_sql())),
        },
        SimplifyKind::CollapseSingleton => {
            element_of(&at, ty)?;
            Ok(format!("{p}[1]"))
        }
        SimplifyKind::RepackStruct => {
            let (k, v) = key_value(&at, ty)?;
            let keys: BTreeSet<&String> = keys.iter().collect();
            if keys.is_empty() {
                return Err(format!("{at}: no keys to repack into a struct"));
            }
            let folded: BTreeSet<String> = keys.iter().map(|k| k.to_lowercase()).collect();
            if folded.len() != keys.len() || keys.iter().any(|k| k.is_empty()) {
                return Err(format!(
                    "{at}: its keys are empty or differ only in case, so cannot name struct fields"
                ));
            }
            let x = q(LAMBDA_X);
            let fields: Vec<String> = keys
                .iter()
                .map(|key| {
                    format!(
                        "{} := list_extract(list_transform(list_filter({p}, lambda {x}: \
                         CAST({x}.{k} AS VARCHAR) = {}), lambda {x}: {x}.{v}), 1)",
                        q(key),
                        lit(key)
                    )
                })
                .collect();
            Ok(format!(
                "CASE WHEN len({p}) > 0 THEN struct_pack({}) END",
                fields.join(", ")
            ))
        }
        SimplifyKind::RepackMap => {
            let (k, v) = key_value(&at, ty)?;
            let (x, i, y) = (q(LAMBDA_X), q(LAMBDA_I), q(LAMBDA_Y));
            let (mk, mv) = (q("k"), q("v"));
            let pairs = format!(
                "list_transform({p}, lambda {x}: struct_pack({mk} := {x}.{k}, {mv} := {x}.{v}))"
            );
            Ok(format!(
                "map_from_entries(list_filter({pairs}, lambda {x}, {i}: {x}.{mk} IS NOT NULL \
                 AND list_position(list_transform({pairs}, lambda {y}: {y}.{mk}), {x}.{mk}) = {i}))"
            ))
        }
    }
}

/// The distinct keys of a key-value list at `path` of `table`, as text,
/// sorted: the fields a [`SimplifyKind::RepackStruct`] makes.
pub fn repack_keys_sql(table: &str, path: &[String], ty: &NestedType) -> Result<Template, String> {
    let at = path_text(path);
    let (k, _) = key_value(&at, ty)?;
    let el = q(ELEMENT);
    let key = q(KEY_COLUMN);
    Ok(Template {
        text: format!(
            "SELECT DISTINCT CAST({el}.{k} AS VARCHAR) AS {key} FROM \
             (SELECT unnest({}) AS {el} FROM {}) AS {} WHERE {el}.{k} IS NOT NULL ORDER BY {key}",
            expr(path),
            from(table)?,
            q(ROWS_ALIAS)
        ),
    })
}

/// One row, one column `repeated_rows`: how many rows of `table` hold a
/// key-value list at `path` whose key repeats within the row, the rows where
/// a repack keeps only a key's first value.
pub fn repack_duplicates_sql(
    table: &str,
    path: &[String],
    ty: &NestedType,
) -> Result<Template, String> {
    let at = path_text(path);
    let (k, _) = key_value(&at, ty)?;
    let (x, y) = (q(LAMBDA_X), q(LAMBDA_Y));
    let keys = format!("list_transform({}, lambda {x}: {x}.{k})", expr(path));
    Ok(Template {
        text: format!(
            "SELECT count(*) AS {} FROM {} WHERE len(list_filter({keys}, lambda {y}: {y} IS NOT NULL)) > len(list_distinct({keys}))",
            q("repeated_rows"),
            from(table)?
        ),
    })
}

/// For a key-value list whose structs carry fields beyond the key and the
/// value: one row with one column per such field, in the struct's order,
/// counting the rows of `table` where some element fills it, the values a
/// repack drops; and those fields' names. `None` when there are none.
pub fn repack_extras_sql(
    table: &str,
    path: &[String],
    ty: &NestedType,
) -> Result<Option<(Template, Vec<String>)>, String> {
    let at = path_text(path);
    let (k, v) = key_value(&at, ty)?;
    let NestedType::Struct(fields) = element_of(&at, ty)? else {
        return Ok(None);
    };
    let extras: Vec<String> = fields
        .iter()
        .map(|(n, _)| n.clone())
        .filter(|n| q(n) != k && q(n) != v)
        .collect();
    if extras.is_empty() {
        return Ok(None);
    }
    let x = q(LAMBDA_X);
    let columns: Vec<String> = extras
        .iter()
        .enumerate()
        .map(|(i, n)| {
            format!(
                "count(*) FILTER (WHERE len(list_filter({}, lambda {x}: {x}.{} IS NOT NULL)) > 0) AS {}",
                expr(path),
                q(n),
                q(&format!("filled_{i}"))
            )
        })
        .collect();
    Ok(Some((
        Template {
            text: format!("SELECT {} FROM {}", columns.join(", "), from(table)?),
        },
        extras,
    )))
}

/// The quoted key and value fields of a list of key-value structs: one field
/// named in [`KEY_VALUE_KEY_NAMES`], another in [`KEY_VALUE_VALUE_NAMES`], any
/// others in [`KEY_VALUE_EXTRA_NAMES`], case ignored.
fn key_value(at: &str, ty: &NestedType) -> Result<(String, String), String> {
    let not = || format!("{at} is a {}, not a list of key-value pairs", ty.to_sql());
    let NestedType::Struct(fields) = element_of(at, ty)? else {
        return Err(not());
    };
    let named = |i: usize, list: &[&str]| list.contains(&fields[i].0.to_ascii_lowercase().as_str());
    for k in (0..fields.len()).filter(|&k| named(k, KEY_VALUE_KEY_NAMES)) {
        for v in (0..fields.len()).filter(|&v| v != k && named(v, KEY_VALUE_VALUE_NAMES)) {
            if (0..fields.len()).all(|i| i == k || i == v || named(i, KEY_VALUE_EXTRA_NAMES)) {
                return Ok((q(&fields[k].0), q(&fields[v].0)));
            }
        }
    }
    Err(not())
}
