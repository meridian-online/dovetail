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
    singular, Action, Decision, ExtractKind, Extraction, SimplifyKind, KEY_COLUMN, PARENT_ROW,
    POSITION, SOURCE_COLUMN,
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

/// The relation `table` with its row number first, as [`PARENT_ROW`]. Its
/// result must be held, as a table, and read by the parent's template and its
/// children's, so both see one numbering.
pub fn numbered_sql(table: &str) -> Result<Template, String> {
    Ok(Template {
        text: format!(
            "SELECT row_number() OVER () AS {}, * FROM {}",
            q(PARENT_ROW),
            relation(table)?
        ),
    })
}

// --- Column names ------------------------------------------------------------

/// The output columns of one SELECT: a name already taken, ignoring case as
/// DuckDB does, takes `_2`, `_3` and so on.
struct Names {
    taken: BTreeSet<String>,
}

impl Names {
    fn new(reserved: &[String]) -> Names {
        Names {
            taken: reserved.iter().map(|n| n.to_lowercase()).collect(),
        }
    }

    fn take(&mut self, want: &str) -> String {
        let mut name = want.to_string();
        let mut n = 2;
        while !self.taken.insert(name.to_lowercase()) {
            name = format!("{want}_{n}");
            n += 1;
        }
        name
    }
}

/// `source` as output columns: a struct's fields one column each, anything
/// else one column named `whole`.
fn spread(source: &str, ty: &NestedType, whole: &str, names: &mut Names) -> Vec<String> {
    match ty {
        NestedType::Struct(fields) => fields
            .iter()
            .map(|(f, _)| format!("{source}.{} AS {}", q(f), q(&names.take(f))))
            .collect(),
        _ => vec![format!("{source} AS {}", q(&names.take(whole)))],
    }
}

// --- Extractions -------------------------------------------------------------

/// The child table of an extraction: a SELECT over the parent.
///
/// `parent_key` is the parent's pointer columns, which every child row
/// carries first; `path_types` holds the type of each path the extraction
/// consumes, by its dotted `column_path`.
pub fn extraction_sql(
    e: &Extraction,
    parent_key: &[String],
    path_types: &BTreeMap<String, NestedType>,
) -> Result<Template, String> {
    if parent_key.is_empty() {
        return Err(format!("{}: no parent key to carry", e.name));
    }
    if e.paths.is_empty() {
        return Err(format!("{}: no path to extract", e.name));
    }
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
            list_of_keys(&e.parent, parent_key, first, ty(first)?, &item, None)?
        }
        ExtractKind::ListOfRecords | ExtractKind::SubtypeArray => list_of_records(
            &e.parent,
            parent_key,
            (first, ty(first)?),
            &item_name(e, first),
            None,
            e.filter.as_deref(),
        )?,
        ExtractKind::MapKeys => map_keys(&e.parent, parent_key, first, ty(first)?, e)?,
        ExtractKind::HomogeneousStruct => {
            homogeneous_struct(&e.parent, parent_key, first, ty(first)?, e)?
        }
        ExtractKind::ZippedArrays => {
            let typed = e
                .paths
                .iter()
                .map(|p| Ok((p.as_str(), ty(p)?)))
                .collect::<Result<Vec<_>, String>>()?;
            zipped(&e.parent, parent_key, &typed)?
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
                    Some(item) => list_of_keys(&e.parent, parent_key, path, ty(path)?, item, tag)?,
                    None => list_of_records(
                        &e.parent,
                        parent_key,
                        (path, ty(path)?),
                        &whole,
                        tag,
                        None,
                    )?,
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

/// The inner and outer columns of the parent key, then of a combined table's
/// source column holding `label`.
fn lead(
    parent_key: &[String],
    tag: Option<(&str, &str)>,
    names: &mut Names,
) -> (Vec<String>, Vec<String>) {
    let mut inner: Vec<String> = parent_key.iter().map(|k| q(k)).collect();
    let mut outer = inner.clone();
    if let Some((source, label)) = tag {
        let name = q(&names.take(source));
        inner.push(format!("{} AS {name}", lit(label)));
        outer.push(name);
    }
    (inner, outer)
}

/// `SELECT DISTINCT` the parent key and each non-null element: a list may
/// repeat a value, and the distinct pair is the table's key. A JSON element is
/// its string, or its first key when it is an object.
fn list_of_keys(
    parent: &str,
    parent_key: &[String],
    path: &str,
    ty: &NestedType,
    item: &str,
    tag: Option<(&str, &str)>,
) -> Result<String, String> {
    let element = element_of(path, ty)?;
    let mut names = Names::new(parent_key);
    let (mut inner, mut outer) = lead(parent_key, tag, &mut names);
    let item = q(&names.take(item));
    let list = expr(&parts(path));
    let values = if *element == NestedType::Json {
        let x = q(LAMBDA_X);
        format!(
            "list_transform({list}, lambda {x}: CASE WHEN json_type({x}) = 'VARCHAR' \
             THEN json_extract_string({x}, '$') ELSE json_keys({x})[1] END)"
        )
    } else {
        list
    };
    inner.push(format!("unnest({values}) AS {item}"));
    outer.push(item.clone());
    Ok(format!(
        "SELECT DISTINCT {} FROM (SELECT {} FROM {}) AS {} WHERE {item} IS NOT NULL",
        outer.join(", "),
        inner.join(", "),
        from(parent)?,
        q(ROWS_ALIAS)
    ))
}

/// The parent key, the element's 1-based position, a subtype's discriminator,
/// then the element's fields spread, or the element whole as `whole`. A NULL
/// element is no record and makes no row; the positions of the others still
/// count it.
fn list_of_records(
    parent: &str,
    parent_key: &[String],
    (path, ty): (&str, &NestedType),
    whole: &str,
    tag: Option<(&str, &str)>,
    filter: Option<&str>,
) -> Result<String, String> {
    let element = element_of(path, ty)?;
    let mut names = Names::new(parent_key);
    let (mut inner, mut outer) = lead(parent_key, tag, &mut names);
    let list = expr(&parts(path));
    let position = q(&names.take(POSITION));
    inner.push(format!("generate_subscripts({list}, 1) AS {position}"));
    let filter = filter.map(|f| {
        let name = q(&names.take(last_segment(f)));
        inner.push(format!("{} AS {name}", expr(&parts(f))));
        name
    });
    let el = q(ELEMENT);
    inner.push(format!("unnest({list}) AS {el}"));
    outer.push(position);
    let only_filled = if filter.is_some() {
        format!(" WHERE {list} IS NOT NULL")
    } else {
        String::new()
    };
    outer.extend(filter);
    outer.extend(spread(&el, element, whole, &mut names));
    Ok(format!(
        "SELECT {} FROM (SELECT {} FROM {}{only_filled}) AS {} WHERE {el} IS NOT NULL",
        outer.join(", "),
        inner.join(", "),
        from(parent)?,
        q(ROWS_ALIAS)
    ))
}

/// The parent key, each entry's key, and its value: a struct's fields spread,
/// anything else as [`VALUE_COLUMN`].
fn map_keys(
    parent: &str,
    parent_key: &[String],
    path: &str,
    ty: &NestedType,
    e: &Extraction,
) -> Result<String, String> {
    let NestedType::Map(_, value) = ty else {
        return Err(format!("{path} is a {}, not a map", ty.to_sql()));
    };
    let entries = format!("map_entries({})", expr(&parts(path)));
    unpivoted(parent, parent_key, &entries, value, e, None)
}

/// A struct whose field names are values: one row per non-null field, its
/// name as the key and its value spread as a map's is.
fn homogeneous_struct(
    parent: &str,
    parent_key: &[String],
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
    unpivoted(parent, parent_key, &entries, value, e, Some(&base))
}

/// Rows from a list of `{key, value}` entries: the parent key, the key, the
/// value spread. A NULL value, as a struct's empty field, makes no row.
fn unpivoted(
    parent: &str,
    parent_key: &[String],
    entries: &str,
    value: &NestedType,
    e: &Extraction,
    filled: Option<&str>,
) -> Result<String, String> {
    let mut names = Names::new(parent_key);
    let el = q(ELEMENT);
    let key = q(&names.take(e.item_column.as_deref().unwrap_or(KEY_COLUMN)));
    let mut inner: Vec<String> = parent_key.iter().map(|k| q(k)).collect();
    inner.push(format!("unnest({entries}) AS {el}"));
    let mut outer: Vec<String> = parent_key.iter().map(|k| q(k)).collect();
    outer.push(format!("{el}.{} AS {key}", q(KEY_COLUMN)));
    let value_expr = format!("{el}.{}", q(VALUE_COLUMN));
    outer.extend(spread(&value_expr, value, VALUE_COLUMN, &mut names));
    let only_filled = filled
        .map(|f| format!(" WHERE {f} IS NOT NULL"))
        .unwrap_or_default();
    let mut sql = format!(
        "SELECT {} FROM (SELECT {} FROM {}{only_filled}) AS {}",
        outer.join(", "),
        inner.join(", "),
        from(parent)?,
        q(ROWS_ALIAS)
    );
    if filled.is_some() {
        sql.push_str(&format!(" WHERE {value_expr} IS NOT NULL"));
    }
    Ok(sql)
}

/// Lists unnested in lockstep, one row per position up to the longest list in
/// the row, the shorter padded with NULL. A scalar list lands in a column
/// named for its path's last segment, singular; a list of structs spreads.
fn zipped(
    parent: &str,
    parent_key: &[String],
    lists: &[(&str, &NestedType)],
) -> Result<String, String> {
    let mut names = Names::new(parent_key);
    let position = q(&names.take(POSITION));
    let lengths: Vec<String> = lists
        .iter()
        .map(|(p, _)| format!("coalesce(len({}), 0)", expr(&parts(p))))
        .collect();
    let mut inner: Vec<String> = parent_key.iter().map(|k| q(k)).collect();
    inner.push(format!(
        "unnest(range(1, greatest({}) + 1)) AS {position}",
        lengths.join(", ")
    ));
    let mut outer: Vec<String> = parent_key.iter().map(|k| q(k)).collect();
    outer.push(position);
    for (i, (path, ty)) in lists.iter().enumerate() {
        let element = element_of(path, ty)?;
        let held = q(&format!("{ELEMENT}_{}", i + 1));
        inner.push(format!("unnest({}) AS {held}", expr(&parts(path))));
        outer.extend(spread(
            &held,
            element,
            &singular(last_segment(path)),
            &mut names,
        ));
    }
    Ok(format!(
        "SELECT {} FROM (SELECT {} FROM {}) AS {}",
        outer.join(", "),
        inner.join(", "),
        from(parent)?,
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
/// found by name as measurement finds them. A repacked map keeps the first
/// value of a key a row repeats and skips a NULL key, since a map holds each
/// key once.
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
                "CASE WHEN {p} IS NULL THEN NULL ELSE struct_pack({}) END",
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
