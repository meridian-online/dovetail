//! unpick: what to do with each nested column, scored from evidence rows.
//!
//! [`propose`] is pure: it reads the [`NestedColumnEvidence`] rows measured in
//! DuckDB and the tables' keys, and scores three actions for every nested
//! column: extract a table ([`Action::ExtractTable`]), neaten it in place
//! ([`Action::SimplifyOrRepack`]) or keep it nested ([`Action::KeepNested`]).
//! Every score change pushes a plain-English sentence onto the decision's
//! evidence, so a reader sees why it went the way it did.
//!
//! Splitting too much is worse than splitting too little, so the scores lean
//! towards keeping. Keeping starts at [`KEEP_PRIOR`] and the others at zero;
//! a table is proposed only when its score leads both others by
//! [`EXTRACT_MARGIN`], and neatening only when it leads keeping by
//! [`SIMPLIFY_MARGIN`]. Every tie and every marginal lead keeps the column.
//!
//! A guard is a named shape that should never become a table (a list that
//! always holds one element, a coordinate pair, a bag of codes pointing
//! nowhere). A guard adds [`KEEP_GUARD`] to keeping, more than any extract
//! score can reach (see [`KEEP_GUARD`]). A guard that also names a neatening adds the same weight
//! to neatening, so the guard settles that no table is made and the
//! neatening's own weight then competes with keeping's prior.
//!
//! Rows are scored alone, then grouped (the `group` submodule). Lists whose
//! lengths agree row for row zip into one table, when one of them makes a
//! table alone or when their alignment is itself the evidence of a hidden
//! list of records ([`EXTRACT_PARALLEL`]); a list that zips is no bag of
//! codes. Then sibling lists of one element type and target combine into one
//! table with a column naming the list each row came from. Every score a
//! group changes pushes its sentence. A list that zips clears the margin on
//! its own scores once its alignment is counted; a sibling list under the
//! margin joins no combined table.
//!
//! The measured overlaps are not thresholded: a dense integer column can
//! match another table's integer key by chance. [`is_real_pointer`] decides
//! which matches count.

use std::collections::{BTreeMap, BTreeSet};

use crate::nested_evidence::{InnerId, KeyOverlap, Lengths, NestedColumnEvidence, Shape, TableKey};
use crate::nested_key::KeptAs;
use crate::nested_type::{parse_type, NestedType};
use crate::relate::type_family;

mod group;
mod names;

use names::key_rank;
pub use names::{
    is_generated, is_real_pointer, item_column_for, pointer_name, position_name, renamed_item,
    singular, SINGULAR_WORDS,
};

// --- Thresholds and margins --------------------------------------------------

/// What keeping a column nested starts with; extracting and neatening start at 0.
pub const KEEP_PRIOR: f64 = 0.35;
/// How far extracting must lead both other actions to propose a table.
pub const EXTRACT_MARGIN: f64 = 0.20;
/// How far neatening must lead keeping to neaten in place.
pub const SIMPLIFY_MARGIN: f64 = 0.10;
/// The overlap with a table's key at which values are that table's keys.
pub const KEY_OVERLAP_MIN: f64 = 0.80;
/// The most distinct keys a key-value list may have to repack into a struct.
pub const REPACK_STRUCT_MAX_KEYS: i64 = 20;
/// The longest fixed-length numeric list that is a tuple, not a table.
pub const TUPLE_MAX_LEN: i64 = 4;
/// The fewest distinct keys a map of integer lists needs to be an inverted
/// index.
pub const INVERTED_INDEX_MIN_KEYS: i64 = 100;
/// The share of distinct keys a key-value list must reuse across rows to
/// repack into a struct.
pub const REPACK_STRUCT_MIN_KEY_REUSE: f64 = 0.5;
/// The share of a map's populated rows its commonest key must be on for the
/// map to be a bag of options. A majority: a bag offers a fixed set of
/// options, so the common one recurs. Recurrence alone does not make a bag
/// (translations and per-platform values recur too), so the guard also asks
/// what the values are; see `option_bag`.
pub const OPTION_BAG_MIN_KEY_SHARE: f64 = 0.5;
/// The most entries a typical row (the median) of a bag of options holds. A
/// bag sets a handful of options a row; a row holding more is a series of
/// values (a month per entry, a file per entry) that reads as rows.
pub const OPTION_BAG_MAX_ENTRIES: f64 = 4.0;
/// The most distinct keys a bag of options has across its table. The options
/// a format offers run to dozens; past a hundred, the keys are open-ended
/// data, the same line [`INVERTED_INDEX_MIN_KEYS`] draws.
pub const OPTION_BAG_MAX_KEYS: i64 = 100;

// --- Weights -----------------------------------------------------------------

/// For a table: a list's values are another table's keys, a bridge.
pub const EXTRACT_KEYS: f64 = 0.6;
/// For a table: a list's elements are records of two or more fields.
pub const EXTRACT_RECORDS: f64 = 0.3;
/// For a table: a field of the elements identifies them or points at a table.
pub const EXTRACT_INNER_ID: f64 = 0.2;
/// For a table: a row holds more than one element.
pub const EXTRACT_MULTIPLE: f64 = 0.3;
/// For a table: a map's keys, or a struct's field names, are data values.
pub const EXTRACT_VALUE_NAMES: f64 = 0.4;
/// For a table: a list's lengths agree row for row with a sibling list's, so
/// together they store one list of records column by column. Granted only to
/// a group that zips; with [`EXTRACT_MULTIPLE`] it clears the margin, and
/// alone it does not.
pub const EXTRACT_PARALLEL: f64 = 0.3;
/// For neatening: a struct of one field, or an XML text struct, unwraps.
pub const SIMPLIFY_WRAPPER: f64 = 0.5;
/// For neatening: a list that always holds one struct collapses to it.
pub const SIMPLIFY_SINGLETON: f64 = 0.5;
/// For neatening: a list of key-value pairs repacks into a struct or map.
pub const SIMPLIFY_KEY_VALUE: f64 = 0.5;
/// For keeping, when a guard fires: more than any extract score can reach, so
/// no extract score beats it. The six extract weights sum to 2.1, but they
/// never all apply to one path: [`EXTRACT_VALUE_NAMES`] is for maps and
/// structs only, [`EXTRACT_KEYS`] for lists of values only, and
/// [`EXTRACT_RECORDS`] and [`EXTRACT_INNER_ID`] for lists of records only. The
/// most a path can score is 1.2, a list of keys holding several values that
/// zips ([`EXTRACT_KEYS`], [`EXTRACT_MULTIPLE`], [`EXTRACT_PARALLEL`]); a list
/// of records reaches 1.1 and a map or struct 0.7. A guarded path gains no
/// extract weight, save a bag of codes that rides in a zipped group (the
/// `group` submodule's `rides` admits no other guard), which sheds its guard
/// first; with [`KEEP_PRIOR`], keeping a guarded path scores 2.35, above the
/// 1.2 any path can reach.
pub const KEEP_GUARD: f64 = 2.0;

// --- Column names ------------------------------------------------------------

/// The parent pointer of a child of a table with no key: the parent's row
/// number.
pub const PARENT_ROW: &str = "parent_row";
/// A list element's 1-based place in its list.
pub const POSITION: &str = "position";
/// The column of a combined table naming the list a row came from.
pub const SOURCE_COLUMN: &str = "kind";
/// The column a map's keys, or a struct's field names, land in.
pub const KEY_COLUMN: &str = "key";

/// Slack for comparing sums of weights against margins.
const EPS: f64 = 1e-9;

// --- Types -------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    ExtractTable,
    SimplifyOrRepack,
    KeepNested,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Action::ExtractTable => "extract_table",
            Action::SimplifyOrRepack => "simplify_or_repack",
            Action::KeepNested => "keep_nested",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ExtractKind {
    Envelope,
    ListOfKeys,
    ListOfRecords,
    MapKeys,
    HomogeneousStruct,
    ZippedArrays,
    CombinedSiblings,
    SubtypeArray,
}

impl ExtractKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ExtractKind::Envelope => "envelope",
            ExtractKind::ListOfKeys => "list_of_keys",
            ExtractKind::ListOfRecords => "list_of_records",
            ExtractKind::MapKeys => "map_keys",
            ExtractKind::HomogeneousStruct => "homogeneous_struct",
            ExtractKind::ZippedArrays => "zipped_arrays",
            ExtractKind::CombinedSiblings => "combined_siblings",
            ExtractKind::SubtypeArray => "subtype_array",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimplifyKind {
    UnwrapStruct,
    UnwrapText,
    CollapseSingleton,
    RepackStruct,
    RepackMap,
}

impl SimplifyKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SimplifyKind::UnwrapStruct => "unwrap_struct",
            SimplifyKind::UnwrapText => "unwrap_text",
            SimplifyKind::CollapseSingleton => "collapse_singleton",
            SimplifyKind::RepackStruct => "repack_struct",
            SimplifyKind::RepackMap => "repack_map",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Scores {
    pub extract: f64,
    pub simplify: f64,
    pub keep: f64,
}

/// A column of a proposed table whose values are another table's key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Target {
    /// The proposed table's column that points.
    pub column: String,
    /// The table it points at.
    pub table: String,
    /// That table's key column.
    pub key: String,
}

/// A proposed table.
#[derive(Debug, Clone, PartialEq)]
pub struct Extraction {
    /// The proposed table, before any renaming to avoid a table of that name.
    pub name: String,
    pub kind: ExtractKind,
    pub parent: String,
    /// Every column path it consumes, sorted.
    pub paths: Vec<String>,
    /// The parent pointer column(s) (see [`pointer_name`]), then the item key
    /// or `position`.
    pub key: Vec<String>,
    /// The parent table's own key column(s) the pointer reads from; empty
    /// when the parent has no key and children point by [`PARENT_ROW`].
    pub parent_key: Vec<String>,
    /// The child's name for each `parent_key` column, when it is not the one
    /// [`pointer_name`] gives: a table unpicking made keeps its key columns'
    /// own names (`order_id`, `position`), since they already say what they
    /// point at. Set by [`propose_in`] for a child of a table unpicking made;
    /// empty for a child of a table of the file, which points by
    /// [`pointer_name`]. See [`Extraction::pointer_columns`].
    pub pointers: Vec<String>,
    /// Every column that points at a table's key, sorted by column: a list of
    /// keys' item column, a list of records' pointing fields, and every
    /// member's for a zipped or combined table.
    pub targets: Vec<Target>,
    /// The name the item takes: the singular of the path's last segment for a
    /// list of keys, [`KEY_COLUMN`] for map keys and struct field names.
    pub item_column: Option<String>,
    /// Combined siblings: the column naming the source list.
    pub source_column: Option<String>,
    /// Subtype arrays: the discriminator column.
    pub filter: Option<String>,
}

impl Extraction {
    /// The child's parent pointer columns: [`PARENT_ROW`] when the parent
    /// has no key, else one per `parent_key` column, named by `pointers` when
    /// it is set and by [`pointer_name`] otherwise.
    pub fn pointer_columns(&self) -> Vec<String> {
        if self.parent_key.is_empty() {
            vec![PARENT_ROW.to_string()]
        } else if self.pointers.len() == self.parent_key.len() {
            self.pointers.clone()
        } else {
            self.parent_key
                .iter()
                .map(|k| pointer_name(&self.parent, k))
                .collect()
        }
    }

    /// The column holding an element's place in its list: [`POSITION`], or
    /// `position_2`, `position_3` and so on when a pointer already has that
    /// name (see [`position_name`]).
    pub fn position_column(&self) -> String {
        position_name(&self.pointer_columns())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub table: String,
    pub column_path: String,
    pub duckdb_type: String,
    pub action: Action,
    /// Shared by every path the extraction consumes.
    pub extraction: Option<Extraction>,
    pub simplify: Option<SimplifyKind>,
    pub kept_as: Option<KeptAs>,
    pub scores: Scores,
    /// Plain-English sentences, the deciding one first.
    pub evidence: Vec<String>,
    /// The keep-nested guard that fired.
    pub guard: Option<&'static str>,
}

fn last_segment(path: &str) -> &str {
    path.rsplit('.').next().unwrap_or(path)
}

fn parent_path(path: &str) -> Option<&str> {
    path.rsplit_once('.').map(|(parent, _)| parent)
}

/// The word naming a table built from several lists, before it is made
/// singular: the struct holding them all, or else the longest run of
/// `_`-separated words their names end with. `None` when they share neither.
fn group_word(paths: &[String]) -> Option<String> {
    let parents: BTreeSet<Option<&str>> = paths.iter().map(|p| parent_path(p)).collect();
    if let [Some(parent)] = parents.into_iter().collect::<Vec<_>>()[..] {
        return Some(last_segment(parent).to_string());
    }
    let words: Vec<Vec<&str>> = paths
        .iter()
        .map(|p| last_segment(p).split('_').collect())
        .collect();
    let shortest = words.iter().map(Vec::len).min().unwrap_or(0);
    let mut common = 0;
    while common < shortest {
        let word = words[0][words[0].len() - 1 - common];
        if !words.iter().all(|w| w[w.len() - 1 - common] == word) {
            break;
        }
        common += 1;
    }
    (common > 0).then(|| words[0][words[0].len() - common..].join("_"))
}

fn percent(x: f64) -> String {
    format!("{:.0}%", x * 100.0)
}

fn kept_as(shape: Shape) -> KeptAs {
    match shape {
        Shape::Struct | Shape::TextStruct => KeptAs::Struct,
        Shape::ListScalar
        | Shape::ListStruct
        | Shape::ListMap
        | Shape::ListJson
        | Shape::ListList => KeptAs::List,
        Shape::Map => KeptAs::Map,
        Shape::Json | Shape::Variant | Shape::Union => KeptAs::Variant,
    }
}

fn is_list(shape: Shape) -> bool {
    matches!(
        shape,
        Shape::ListScalar | Shape::ListStruct | Shape::ListMap | Shape::ListJson | Shape::ListList
    )
}

fn is_numeric(ty: &str) -> bool {
    ty.to_ascii_uppercase().starts_with("DECIMAL")
        || (!ty.contains('(') && matches!(type_family(ty), "int" | "float"))
}

// --- Scoring one row ---------------------------------------------------------

/// One row's scores and sentences, before grouping and margins.
struct Scored<'a> {
    ev: &'a NestedColumnEvidence,
    scores: Scores,
    evidence: Vec<String>,
    /// The guard that fired and the index of its sentence.
    guard: Option<(&'static str, usize)>,
    /// The neatening scored and the index of its sentence.
    simplify: Option<(SimplifyKind, usize)>,
    /// The table extracting would make.
    candidate: Option<Extraction>,
    /// Whether [`EXTRACT_MULTIPLE`] has been added.
    multiple: bool,
}

impl Scored<'_> {
    fn extract(&mut self, weight: f64, sentence: String) {
        self.scores.extract += weight;
        self.evidence.push(sentence);
    }

    fn guard(&mut self, name: &'static str, sentence: String) {
        self.scores.keep += KEEP_GUARD;
        self.guard = Some((name, self.evidence.len()));
        self.evidence.push(sentence);
    }

    /// A guard that also names a neatening: the guard's weight counts for
    /// neatening as for keeping, then the neatening's own.
    fn neaten(&mut self, kind: SimplifyKind, weight: f64, sentence: String) {
        self.scores.simplify += KEEP_GUARD + weight;
        self.simplify = Some((kind, self.evidence.len()));
        self.evidence.push(sentence);
    }

    fn extract_leads(&self) -> bool {
        let s = self.scores;
        self.candidate.is_some() && s.extract - s.keep.max(s.simplify) >= EXTRACT_MARGIN - EPS
    }

    fn simplify_leads(&self) -> bool {
        let s = self.scores;
        self.simplify.is_some()
            && s.simplify - s.keep >= SIMPLIFY_MARGIN - EPS
            && s.simplify > s.extract
    }
}

/// What a row is scored against: its table's rows, its parent's pointer, and
/// the explorer's refusals.
struct Context<'a, 'b> {
    table_rows: &'b [&'a NestedColumnEvidence],
    /// The child's pointer column(s), which lead every key.
    parent_key: Vec<String>,
    /// The parent's own key column(s) the pointer reads from.
    source_key: Vec<String>,
    /// The column an element's place takes: [`POSITION`] unless a pointer
    /// has that name ([`position_name`]).
    position: String,
    rejected: bool,
}

/// The name a column the table adds takes: `want`, or `want_2`, `want_3`
/// and so on when a pointer or the position column has that name.
pub(crate) fn added_column(want: &str, pointers: &[String]) -> String {
    let position = position_name(pointers);
    let taken = |name: &str| {
        pointers.iter().any(|p| p.eq_ignore_ascii_case(name)) || position.eq_ignore_ascii_case(name)
    };
    if !taken(want) {
        return want.to_string();
    }
    (2..)
        .map(|n| format!("{want}_{n}"))
        .find(|name| !taken(name))
        .expect("an unbounded range holds a free name")
}

/// The sentence naming an added column renamed from `want`.
fn added_sentence(s: &mut Scored, what: &str, want: &str, got: &str) {
    if got != want {
        s.evidence.push(format!(
            "its {what} are named {got}, since the table already adds a column named {want}"
        ));
    }
}

fn score<'a>(ev: &'a NestedColumnEvidence, cx: &Context) -> Scored<'a> {
    let mut s = Scored {
        ev,
        scores: Scores {
            extract: 0.0,
            simplify: 0.0,
            keep: KEEP_PRIOR,
        },
        evidence: Vec::new(),
        guard: None,
        simplify: None,
        candidate: None,
        multiple: false,
    };
    if cx.rejected {
        s.guard(
            "rejected",
            "the explorer rejected extracting it, so it stays nested".into(),
        );
        return s;
    }
    let populated = ev.non_null_rows > 0 && (!is_list_or_map(ev.shape) || ev.lengths.is_some());
    if !populated {
        s.guard(
            "no_populated_rows",
            format!("no populated rows among {}: nothing to unpick", ev.rows),
        );
        return s;
    }
    if let Some(reason) = &ev.bounded {
        s.guard(
            "bounded",
            format!("measurement stopped short ({reason}), so it stays nested"),
        );
        return s;
    }
    if ev.beside_text {
        s.guard(
            "inline_markup",
            "inline formatting beside #text, which already holds the element's text".into(),
        );
        return s;
    }
    match ev.shape {
        Shape::Variant | Shape::Union => s.guard(
            "discriminated_union",
            format!(
                "a {} holds values of several shapes together",
                ev.shape.as_str()
            ),
        ),
        Shape::Json => s.evidence.push("a JSON value is kept whole".into()),
        Shape::ListList => s
            .evidence
            .push("a list of lists has no record to make a row of".into()),
        Shape::Struct | Shape::TextStruct => score_struct(&mut s, cx),
        Shape::Map => score_map(&mut s, cx),
        Shape::ListScalar | Shape::ListJson => score_value_list(&mut s, cx),
        Shape::ListStruct | Shape::ListMap => score_record_list(&mut s, cx),
    }
    if let Some(x) = s.candidate.as_mut() {
        x.parent_key = cx.source_key.clone();
    }
    s
}

fn is_list_or_map(shape: Shape) -> bool {
    is_list(shape) || shape == Shape::Map
}

fn score_struct(s: &mut Scored, cx: &Context) {
    let ev = s.ev;
    let below = format!("{}.", ev.column_path);
    let list_beneath = cx
        .table_rows
        .iter()
        .any(|r| r.column_path.starts_with(&below) && is_list(r.shape));
    if let Some(d) = ev.discriminator.as_ref().filter(|_| !list_beneath) {
        s.guard(
            "discriminated_union",
            format!(
                "{} says whether it is filled on {} of rows: one subtype's fields, kept on the row",
                d.column,
                percent(d.explained)
            ),
        );
        return;
    }
    if ev.shape == Shape::TextStruct {
        s.guard(
            "text_struct",
            "an XML element's text with its attributes".into(),
        );
        s.neaten(
            SimplifyKind::UnwrapText,
            SIMPLIFY_WRAPPER,
            "unwrap its #text field in place".into(),
        );
        return;
    }
    if !ev.field_names_look_like_values {
        let names: Vec<&str> = ev.fields.iter().map(|(n, _)| n.as_str()).collect();
        s.guard(
            "attribute_struct",
            format!("a struct of named attributes ({})", names.join(", ")),
        );
        if let [(only, _)] = &ev.fields[..] {
            s.neaten(
                SimplifyKind::UnwrapStruct,
                SIMPLIFY_WRAPPER,
                format!("a struct of one field, {only}: unwrap it in place"),
            );
        }
        return;
    }
    s.extract(
        EXTRACT_VALUE_NAMES,
        format!(
            "its {} field names are data values of one type",
            ev.fields.len()
        ),
    );
    if ev.fields.len() > 1 {
        s.extract(
            EXTRACT_MULTIPLE,
            format!(
                "the struct has {} fields whose names are values, one row each",
                ev.fields.len()
            ),
        );
    }
    let item = added_column(KEY_COLUMN, &cx.parent_key);
    added_sentence(s, "field names", KEY_COLUMN, &item);
    s.candidate = Some(single(
        ev,
        ExtractKind::HomogeneousStruct,
        key_then(&cx.parent_key, &item),
        Vec::new(),
        Some(item),
    ));
}

fn score_map(s: &mut Scored, cx: &Context) {
    let ev = s.ev;
    let lengths = ev.lengths.as_ref().expect("a populated map has lengths");
    let value = ev.element_type.as_deref().unwrap_or("");
    let int_lists = value
        .strip_suffix("[]")
        .is_some_and(|e| !e.contains('(') && type_family(e) == "int");
    let keys = lengths.distinct_elements.unwrap_or(0);
    if int_lists && keys >= INVERTED_INDEX_MIN_KEYS {
        s.guard(
            "inverted_index",
            format!("{keys} distinct keys mapping to integer lists: an inverted index"),
        );
        return;
    }
    if let Some(sentence) = option_bag(ev, lengths, value) {
        s.guard("option_bag", sentence);
        return;
    }
    s.extract(EXTRACT_VALUE_NAMES, "its keys are data values".to_string());
    multiple(s, lengths.max, lengths.median);
    let item = added_column(KEY_COLUMN, &cx.parent_key);
    added_sentence(s, "keys", KEY_COLUMN, &item);
    let targets = pointer(ev, ev.key_type.as_deref().unwrap_or(""))
        .map(|o| target_of(&item, o))
        .into_iter()
        .collect();
    s.candidate = Some(single(
        ev,
        ExtractKind::MapKeys,
        key_then(&cx.parent_key, &item),
        targets,
        Some(item),
    ));
}

/// Why a map of `value` values is a bag of options, when it is one. Its keys
/// must point at no table (keys that are another table's keys are the first
/// evidence for a table), it must be small (at most [`OPTION_BAG_MAX_KEYS`]
/// distinct keys and [`OPTION_BAG_MAX_ENTRIES`] entries a row at the median),
/// its commonest key must be on at least [`OPTION_BAG_MIN_KEY_SHARE`] of its
/// rows, and its values must say so:
///
/// - `JSON` or `VARIANT` values of more than one kind (text, object, array,
///   number) are the measured evidence of a bag: settings vary in shape,
///   data keyed by name does not; values all text are judged as text values
///   are, and values all of one other kind are no bag;
/// - text values are a judgement: settings and translations (`{"en": ...,
///   "fr": ...}`) look alike, and keeping is the cheaper error, so the map is
///   kept and the sentence says it is a likely bag the explorer may overrule;
/// - numbers, booleans, dates and times are data by key (counts per day,
///   weights, flags), and a struct, map or list holds a record per key, a
///   row of a table whatever its keys: neither is a bag.
fn option_bag(ev: &NestedColumnEvidence, lengths: &Lengths, value: &str) -> Option<String> {
    if pointer(ev, ev.key_type.as_deref().unwrap_or("")).is_some() {
        return None;
    }
    let keys = lengths.distinct_elements?;
    let top = lengths.top_key_share?;
    let small = keys <= OPTION_BAG_MAX_KEYS && lengths.median <= OPTION_BAG_MAX_ENTRIES + EPS;
    if !small || top < OPTION_BAG_MIN_KEY_SHARE - EPS {
        return None;
    }
    let measures = format!(
        "{keys} distinct keys, the commonest on {} of rows, {} a row at the median",
        percent(top),
        lengths.median
    );
    let text = || {
        format!(
            "kept as a likely bag of options: text values, {measures}; settings and translations look alike, so overrule it if its keys are data"
        )
    };
    match parse_type(value).ok()? {
        NestedType::Json | NestedType::Variant => match lengths.value_kinds.as_deref()? {
            [only] if only == "TEXT" => Some(text()),
            kinds if kinds.len() > 1 => Some(format!(
                "a bag of options: values of {} kinds, {measures}",
                kinds.len()
            )),
            _ => None,
        },
        NestedType::Scalar(t) if type_family(&t) == "text" => Some(text()),
        _ => None,
    }
}

fn score_value_list(s: &mut Scored, cx: &Context) {
    let ev = s.ev;
    let lengths = ev.lengths.as_ref().expect("a populated list has lengths");
    let element = ev.element_type.as_deref().unwrap_or("");
    if lengths.max <= 1 {
        s.guard(
            "singleton_list",
            "never more than one element in a row".into(),
        );
        return;
    }
    if ev.shape == Shape::ListScalar && is_numeric(element) {
        if let Some(n) = lengths.fixed.filter(|n| (2..=TUPLE_MAX_LEN).contains(n)) {
            s.guard(
                "numeric_tuple",
                format!("always {n} numbers: a tuple such as a coordinate"),
            );
            return;
        }
    }
    let Some(o) = pointer(ev, element) else {
        let best = ev
            .key_overlaps
            .first()
            .map(|o| {
                format!(
                    "; its best match, {}.{}, holds {}",
                    o.table,
                    o.column,
                    percent(o.overlap)
                )
            })
            .unwrap_or_default();
        s.guard(
            "code_bag",
            format!("its values are no table's keys{best}: a bag of codes"),
        );
        return;
    };
    s.extract(
        EXTRACT_KEYS,
        format!(
            "{} of its {} distinct values are {}.{}",
            percent(o.overlap),
            o.distinct,
            o.table,
            o.column
        ),
    );
    multiple(s, lengths.max, lengths.median);
    let item = item_column_for(&ev.column_path, &cx.parent_key);
    if item != singular(last_segment(&ev.column_path)) {
        s.evidence.push(format!(
            "its items are named {item}, since the table already adds a column named {}",
            singular(last_segment(&ev.column_path))
        ));
    }
    // A list may repeat a value within a row; the table is read with SELECT
    // DISTINCT, so the parent key and the item stay a key.
    s.candidate = Some(single(
        ev,
        ExtractKind::ListOfKeys,
        key_then(&cx.parent_key, &item),
        vec![target_of(&item, o)],
        Some(item),
    ));
}

fn score_record_list(s: &mut Scored, cx: &Context) {
    let ev = s.ev;
    let lengths = ev.lengths.as_ref().expect("a populated list has lengths");
    let records = ev.shape == Shape::ListStruct;
    if lengths.max <= 1 {
        s.guard(
            "singleton_list",
            "never more than one element in a row".into(),
        );
        if records {
            s.neaten(
                SimplifyKind::CollapseSingleton,
                SIMPLIFY_SINGLETON,
                "always one record: collapse the list to it".into(),
            );
        }
        return;
    }
    let field_type = |name: &str| {
        ev.fields
            .iter()
            .find(|(n, _)| n == name)
            .map_or("", |(_, t)| t.as_str())
    };
    // A field named as a column the table adds (its pointer, `position`,
    // `kind`, ...) is renamed in the table, so it is neither key nor pointer.
    let generated = |f: &str| is_generated(f, &[POSITION, &cx.position], &cx.parent_key);
    if records {
        for (f, _) in ev.fields.iter().filter(|(f, _)| generated(f)) {
            s.evidence.push(format!(
                "its field {f} has the name of a column the table adds, so it is renamed and is neither key nor pointer"
            ));
        }
    }
    let ids: Vec<&InnerId> = ev
        .inner_ids
        .iter()
        .filter(|id| !generated(&id.field))
        .collect();
    let pointers: Vec<(&InnerId, &KeyOverlap)> = ids
        .iter()
        .copied()
        .filter_map(|id| {
            let o = id.points_at.as_ref()?;
            is_real_pointer(&id.field, field_type(&id.field), o).then_some((id, o))
        })
        .collect();
    let pointing = pointers.first().copied();
    // A key repeating within a row cannot be repacked without losing values.
    let repackable = ev
        .key_value
        .as_ref()
        .filter(|kv| kv.max_duplicate_keys_per_row <= 1);
    if let Some(kv) = ev.key_value.as_ref().filter(|_| repackable.is_none()) {
        s.evidence.push(format!(
            "its key {} repeats up to {} times in a row, so repacking would lose values",
            kv.key_field, kv.max_duplicate_keys_per_row
        ));
    }
    // A filled field besides the key and value would be dropped by a repack,
    // so the list is kept as it is.
    if let Some(kv) = repackable.filter(|kv| !kv.populated_extras.is_empty()) {
        if records {
            s.guard(
                "small_pair",
                format!(
                    "key-value pairs ({}, {}) whose {} {} filled, which a repack would drop: kept as a list",
                    kv.key_field,
                    kv.value_field,
                    kv.populated_extras.join(", "),
                    if kv.populated_extras.len() == 1 { "is" } else { "are" }
                ),
            );
            return;
        }
    }
    if records && (repackable.is_some() || (ev.fields.len() == 2 && pointing.is_none())) {
        match repackable {
            Some(kv) => {
                s.guard(
                    "small_pair",
                    format!(
                        "key-value pairs ({}, {}) rather than records",
                        kv.key_field, kv.value_field
                    ),
                );
                let fits = kv.distinct_keys <= REPACK_STRUCT_MAX_KEYS
                    && kv.max_duplicate_keys_per_row <= 1
                    && kv.key_reuse >= REPACK_STRUCT_MIN_KEY_REUSE;
                let (kind, how) = if fits {
                    (SimplifyKind::RepackStruct, "a struct")
                } else {
                    (SimplifyKind::RepackMap, "a map")
                };
                s.neaten(
                    kind,
                    SIMPLIFY_KEY_VALUE,
                    format!(
                        "{} distinct keys, at most {} per key in a row, {} reused across rows: repack into {how}",
                        kv.distinct_keys,
                        kv.max_duplicate_keys_per_row,
                        percent(kv.key_reuse)
                    ),
                );
            }
            None => s.guard(
                "small_pair",
                "two fields and neither points at a table".into(),
            ),
        }
        return;
    }
    let unique = ids.iter().copied().find(|id| id.unique_overall);
    let in_parent = ids.iter().copied().find(|id| id.unique_in_parent);
    // A substantial record: several fields, or one that identifies the
    // element or points at a table.
    let identified = unique.or(in_parent).is_some() || pointing.is_some();
    if !records || ev.fields.len() >= 2 || identified {
        let what = match (records, ev.fields.len()) {
            (false, _) => "maps".to_string(),
            (true, 1) => format!(
                "records of one field, {}, that identifies or points",
                ev.fields[0].0
            ),
            (true, n) => format!("records of {n} fields"),
        };
        s.extract(EXTRACT_RECORDS, format!("its elements are {what}"));
    }
    multiple(s, lengths.max, lengths.median);
    if let Some(id) = unique.or(in_parent) {
        let scope = if id.unique_overall {
            "every"
        } else {
            "its parent's"
        };
        s.extract(
            EXTRACT_INNER_ID,
            format!("{} identifies an element among {scope} elements", id.field),
        );
    } else if let Some((id, o)) = pointing {
        s.extract(
            EXTRACT_INNER_ID,
            format!(
                "{} points at {}.{} ({} of its values)",
                id.field,
                o.table,
                o.column,
                percent(o.overlap)
            ),
        );
    }
    let key = match (unique, in_parent) {
        (Some(id), _) => vec![id.field.clone()],
        (None, Some(id)) => key_then(&cx.parent_key, &id.field),
        (None, None) => {
            added_sentence(s, "positions", POSITION, &cx.position);
            key_then(&cx.parent_key, &cx.position)
        }
    };
    let mut targets: Vec<Target> = pointers
        .iter()
        .map(|(id, o)| target_of(&id.field, o))
        .collect();
    targets.sort();
    let mut x = single(ev, ExtractKind::ListOfRecords, key, targets, None);
    if let Some(filter) = discriminator_over(ev, cx.table_rows) {
        x.kind = ExtractKind::SubtypeArray;
        s.evidence.push(format!(
            "filled only for some values of {filter}: one subtype's child list"
        ));
        x.filter = Some(filter);
    }
    s.candidate = Some(x);
}

/// Adds [`EXTRACT_MULTIPLE`], once, when a row holds more than one element.
fn multiple(s: &mut Scored, max: i64, median: f64) {
    if max > 1 && !s.multiple {
        s.multiple = true;
        s.extract(
            EXTRACT_MULTIPLE,
            format!("up to {max} elements in a row, {median} at the median"),
        );
    }
}

/// The first of the path's key overlaps that is a real pointer for its values
/// of type `ty`, named by the path's last segment.
fn pointer<'a>(ev: &'a NestedColumnEvidence, ty: &str) -> Option<&'a KeyOverlap> {
    let name = last_segment(&ev.column_path);
    ev.key_overlaps
        .iter()
        .find(|o| is_real_pointer(name, ty, o))
}

/// The proposed table's `column` pointing where `o` matched.
fn target_of(column: &str, o: &KeyOverlap) -> Target {
    Target {
        column: column.to_string(),
        table: o.table.clone(),
        key: o.column.clone(),
    }
}

/// The discriminator of the path or the nearest struct holding it.
fn discriminator_over(ev: &NestedColumnEvidence, rows: &[&NestedColumnEvidence]) -> Option<String> {
    let mut path = Some(ev.column_path.as_str());
    while let Some(p) = path {
        let found = rows
            .iter()
            .find(|r| r.column_path == p)
            .and_then(|r| r.discriminator.as_ref());
        if let Some(d) = found {
            return Some(d.column.clone());
        }
        path = parent_path(p);
    }
    None
}

fn key_then(parent: &[String], last: &str) -> Vec<String> {
    let mut key = parent.to_vec();
    key.push(last.to_string());
    key
}

/// The table one path makes: `<parent>_<last path segment>`.
fn single(
    ev: &NestedColumnEvidence,
    kind: ExtractKind,
    key: Vec<String>,
    targets: Vec<Target>,
    item_column: Option<String>,
) -> Extraction {
    Extraction {
        name: format!("{}_{}", ev.table, last_segment(&ev.column_path)),
        kind,
        parent: ev.table.clone(),
        paths: vec![ev.column_path.clone()],
        key,
        parent_key: Vec::new(),
        pointers: Vec::new(),
        targets,
        item_column,
        source_column: None,
        filter: None,
    }
}

// --- Proposing ---------------------------------------------------------------

/// One decision per evidence row, sorted by (table, column_path). `rejected`
/// names (table, column_path) pairs the explorer has refused: each is kept,
/// its evidence saying so.
///
/// A table's children point at it by its preferred key (`id` or
/// `<singular table>_id` first, then a name ending in `id` or `key`, then the
/// rest), ties going to the key that comes first in `keys`, or by
/// [`PARENT_ROW`] when it has none. `keys` is in schema order, as
/// [`table_keys`](crate::nested_evidence::table_keys) returns it; that order
/// is part of this function's contract. The pointer column is named by
/// [`pointer_name`].
pub fn propose(
    evidence: &[NestedColumnEvidence],
    keys: &[TableKey],
    rejected: &[(String, String)],
) -> Vec<Decision> {
    propose_in(evidence, keys, rejected, &BTreeMap::new())
}

/// As [`propose`], for tables some of which unpicking made: `made_keys`
/// holds each such table's checked key of several columns. A child of one
/// points at that whole key, each column under its own name, and is
/// proposed against those pointers as a child of a table of the file is
/// against its one: a field or item named as a key column is renamed and
/// is no key or pointer, and a column the table adds takes the next free
/// name. One rule names columns in every round.
pub fn propose_in(
    evidence: &[NestedColumnEvidence],
    keys: &[TableKey],
    rejected: &[(String, String)],
    made_keys: &BTreeMap<String, Vec<String>>,
) -> Vec<Decision> {
    let mut rows: Vec<&NestedColumnEvidence> = evidence.iter().collect();
    rows.sort_by(|a, b| (&a.table, &a.column_path).cmp(&(&b.table, &b.column_path)));
    let refused: BTreeSet<(&str, &str)> = rejected
        .iter()
        .map(|(t, p)| (t.as_str(), p.as_str()))
        .collect();
    let mut by_table: BTreeMap<&str, Vec<&NestedColumnEvidence>> = BTreeMap::new();
    let mut parent_keys: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    let mut source_keys: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for r in &rows {
        by_table.entry(&r.table).or_default().push(r);
        if parent_keys.contains_key(r.table.as_str()) {
            continue;
        }
        let key = keys
            .iter()
            .enumerate()
            .filter(|(_, k)| k.table == r.table)
            .min_by_key(|(i, k)| (key_rank(&k.table, &k.column), *i))
            .map(|(_, k)| k.column.clone());
        if let Some(made) = made_keys.get(&r.table).filter(|k| k.len() > 1) {
            parent_keys.insert(&r.table, made.clone());
            source_keys.insert(&r.table, made.clone());
            continue;
        }
        let pointer = key
            .as_ref()
            .map_or(PARENT_ROW.to_string(), |k| pointer_name(&r.table, k));
        parent_keys.insert(&r.table, vec![pointer]);
        source_keys.insert(&r.table, key.into_iter().collect());
    }

    let mut scored: Vec<Scored> = rows
        .iter()
        .map(|ev| {
            let cx = Context {
                table_rows: &by_table[ev.table.as_str()],
                parent_key: parent_keys[ev.table.as_str()].clone(),
                source_key: source_keys[ev.table.as_str()].clone(),
                position: position_name(&parent_keys[ev.table.as_str()]),
                rejected: refused.contains(&(ev.table.as_str(), ev.column_path.as_str())),
            };
            score(ev, &cx)
        })
        .collect();
    group::align(&mut scored);
    // A list riding in a zip has a new candidate; every candidate reads the
    // source table's key from here, as `score` set it.
    for s in &mut scored {
        if let Some(x) = s.candidate.as_mut() {
            x.parent_key = source_keys[s.ev.table.as_str()].clone();
        }
    }
    let passing: BTreeSet<usize> = (0..scored.len())
        .filter(|&i| scored[i].extract_leads())
        .collect();
    let mut groups = group::group(&scored, &passing, &parent_keys, &source_keys);

    let shapes: Vec<Shape> = rows.iter().map(|r| r.shape).collect();
    let mut decisions: Vec<Decision> = scored
        .into_iter()
        .enumerate()
        .map(|(i, s)| decide(s, passing.contains(&i), groups.remove(&i)))
        .collect();
    // A child of a table unpicking made names its pointers as that table's
    // key columns.
    for d in &mut decisions {
        if let Some(x) = d.extraction.as_mut() {
            if let Some(made) = made_keys.get(&x.parent).filter(|k| k.len() > 1) {
                x.pointers = made.clone();
            }
        }
    }
    settle_nesting(&mut decisions, &shapes);
    note_uncombined(&mut decisions, &rows);
    decisions
}

/// Sibling lists of records with the same field names but not the same
/// field types do not combine, since one table cannot hold both; each
/// extracted one says so, naming the first field whose type differs.
fn note_uncombined(decisions: &mut [Decision], rows: &[&NestedColumnEvidence]) {
    let parent = |p: &str| p.rsplit_once('.').map_or("", |(head, _)| head).to_string();
    let names = |r: &&NestedColumnEvidence| -> Vec<String> {
        let mut out: Vec<String> = r.fields.iter().map(|(n, _)| n.to_lowercase()).collect();
        out.sort();
        out
    };
    let extracted: Vec<usize> = (0..rows.len())
        .filter(|&i| {
            rows[i].shape == Shape::ListStruct
                && decisions[i].action == Action::ExtractTable
                && !rows[i].fields.is_empty()
        })
        .collect();
    for &i in &extracted {
        for &j in extracted.iter().filter(|&&j| j != i) {
            let (a, b) = (&rows[i], &rows[j]);
            if a.table != b.table
                || parent(&a.column_path) != parent(&b.column_path)
                || a.element_type == b.element_type
                || names(a) != names(b)
            {
                continue;
            }
            let differs = a.fields.iter().find_map(|(n, t)| {
                let (_, u) = b.fields.iter().find(|(m, _)| m.eq_ignore_ascii_case(n))?;
                (t != u).then(|| format!("{n} is {t} here and {u} there"))
            });
            if let Some(why) = differs {
                decisions[i].evidence.push(format!(
                    "not combined with {}: their records share field names but not types ({why})",
                    b.column_path
                ));
            }
        }
    }
}

/// The decision for one scored row, its deciding sentence first.
fn decide(s: Scored, passes: bool, group: Option<(Extraction, String)>) -> Decision {
    let neatens = s.simplify_leads();
    let Scored {
        ev,
        scores,
        mut evidence,
        guard,
        simplify,
        candidate,
        ..
    } = s;
    let sc = |x: f64| format!("{x:.2}");
    let mut d = Decision {
        table: ev.table.clone(),
        column_path: ev.column_path.clone(),
        duckdb_type: ev.duckdb_type.clone(),
        action: Action::KeepNested,
        extraction: None,
        simplify: None,
        kept_as: None,
        scores,
        evidence: Vec::new(),
        guard: guard.map(|(name, _)| name),
    };
    let lead = if passes {
        let (x, why) = match group {
            Some((x, why)) => (x, Some(why)),
            None => (candidate.expect("a passing row has a candidate"), None),
        };
        let first = format!(
            "extract {} as a {} table: extracting scores {}, at least {EXTRACT_MARGIN} ahead of keeping ({}) and neatening ({})",
            x.name,
            x.kind.as_str(),
            sc(scores.extract),
            sc(scores.keep),
            sc(scores.simplify)
        );
        evidence.extend(why);
        d.action = Action::ExtractTable;
        d.extraction = Some(x);
        first
    } else if let Some((kind, at)) = simplify.filter(|_| neatens) {
        d.action = Action::SimplifyOrRepack;
        d.simplify = Some(kind);
        evidence.remove(at)
    } else {
        d.kept_as = Some(kept_as(ev.shape));
        match (guard, candidate) {
            (Some((_, at)), _) => evidence.remove(at),
            (None, Some(_)) => format!(
                "keep nested: extracting scores {} against keeping's {}, short of the {EXTRACT_MARGIN} margin",
                sc(scores.extract),
                sc(scores.keep)
            ),
            (None, None) => format!(
                "keep nested: nothing argues for a table (keeping scores {})",
                sc(scores.keep)
            ),
        }
    };
    evidence.insert(0, lead);
    d.evidence = evidence;
    d
}

/// Keep what an extraction carries or holds consistent: a path inside an
/// extracted path travels with that table, a struct holding an extracted
/// path is not neatened, and a path inside a neatened path is not neatened
/// again, since the outer neatening rewrites the whole value. All are kept
/// nested and say why.
fn settle_nesting(decisions: &mut [Decision], shapes: &[Shape]) {
    let extracted = |decisions: &[Decision]| -> Vec<(String, String)> {
        decisions
            .iter()
            .filter(|d| d.action == Action::ExtractTable)
            .map(|d| (d.table.clone(), d.column_path.clone()))
            .collect()
    };
    let keep = |d: &mut Decision, shape: Shape, why: String| {
        d.action = Action::KeepNested;
        d.extraction = None;
        d.simplify = None;
        d.kept_as = Some(kept_as(shape));
        d.evidence.insert(0, why);
    };
    let before = extracted(decisions);
    // A zipped or combined group shares one parent path, so all of it is
    // inside an extracted path or none of it is.
    for (d, &shape) in decisions.iter_mut().zip(shapes) {
        let inside = before
            .iter()
            .find(|(t, p)| *t == d.table && d.column_path.starts_with(&format!("{p}.")));
        if let Some((_, p)) = inside {
            let why = format!("travels inside {p}, which is extracted as a table");
            keep(d, shape, why);
        }
    }
    let after = extracted(decisions);
    for (d, &shape) in decisions.iter_mut().zip(shapes) {
        let holds = after
            .iter()
            .find(|(t, p)| *t == d.table && p.starts_with(&format!("{}.", d.column_path)));
        if let (Some((_, p)), Action::SimplifyOrRepack) = (holds, d.action) {
            let why = format!("holds {p}, which is extracted as a table, so it is not neatened");
            keep(d, shape, why);
        }
    }
    let neatened: Vec<(String, String, Option<SimplifyKind>)> = decisions
        .iter()
        .filter(|d| d.action == Action::SimplifyOrRepack)
        .map(|d| (d.table.clone(), d.column_path.clone(), d.simplify))
        .collect();
    for (d, &shape) in decisions.iter_mut().zip(shapes) {
        let inside = neatened
            .iter()
            .find(|(t, p, _)| *t == d.table && d.column_path.starts_with(&format!("{p}.")));
        if let Some((_, p, kind)) = inside {
            if *kind == Some(SimplifyKind::UnwrapText) {
                // Unwrapping `p` replaces the whole struct with `p."#text"`,
                // so any nested sibling field beneath `p` is dropped rather
                // than kept in the rewritten table.
                d.action = Action::KeepNested;
                d.extraction = None;
                d.simplify = None;
                d.kept_as = None;
                d.evidence.insert(
                    0,
                    format!("dropped when {p} unwraps to #text (not kept in the rewritten table)"),
                );
            } else if d.action == Action::SimplifyOrRepack {
                let why = format!(
                    "sits inside {p}, which is neatened as a whole, so it is kept as it lands there"
                );
                keep(d, shape, why);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nested_evidence::{
        Discriminator, InnerId, KeyOverlap, KeyValue, Lengths, NestedColumnEvidence, Shape,
        TableKey,
    };
    use crate::nested_key::KeptAs;

    /// A row of `shape` at `t.c`, 100 rows all populated, with neutral
    /// defaults: lists and maps run 1 to 3 long, nothing points anywhere.
    fn row(shape: Shape) -> NestedColumnEvidence {
        let listy = matches!(
            shape,
            Shape::ListScalar
                | Shape::ListStruct
                | Shape::ListMap
                | Shape::ListJson
                | Shape::ListList
                | Shape::Map
        );
        NestedColumnEvidence {
            table: "t".into(),
            column_path: "c".into(),
            duckdb_type: String::new(),
            shape,
            rows: 100,
            non_null_rows: 100,
            lengths: listy.then_some(Lengths {
                min: 1,
                median: 2.0,
                p95: 3.0,
                max: 3,
                total_elements: 200,
                distinct_elements: None,
                fixed: None,
                top_key_share: None,
                value_kinds: None,
                few_aligned_rows: None,
                apart_from: Vec::new(),
            }),
            element_type: None,
            key_type: None,
            fields: Vec::new(),
            all_fields_same_type: false,
            field_names_look_like_values: false,
            beside_text: false,
            key_overlaps: Vec::new(),
            inner_ids: Vec::new(),
            parallel_group: Vec::new(),
            sibling_group: Vec::new(),
            key_value: None,
            discriminator: None,
            bounded: None,
        }
    }

    fn at(mut r: NestedColumnEvidence, table: &str, path: &str) -> NestedColumnEvidence {
        r.table = table.into();
        r.column_path = path.into();
        r
    }

    fn fields(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(n, t)| (n.to_string(), t.to_string()))
            .collect()
    }

    fn overlap(table: &str, column: &str, overlap: f64) -> KeyOverlap {
        KeyOverlap {
            table: table.into(),
            column: column.into(),
            matched: (overlap * 100.0).round() as i64,
            distinct: 100,
            overlap,
            types_agree: true,
        }
    }

    fn key(table: &str, column: &str, ty: &str) -> TableKey {
        TableKey {
            table: table.into(),
            column: column.into(),
            duckdb_type: ty.into(),
        }
    }

    fn t(column: &str, table: &str, key: &str) -> Target {
        Target {
            column: column.into(),
            table: table.into(),
            key: key.into(),
        }
    }

    fn one(r: NestedColumnEvidence) -> Decision {
        let keys = [key("t", "id", "INTEGER")];
        let mut out = propose(&[r], &keys, &[]);
        assert_eq!(out.len(), 1);
        out.remove(0)
    }

    fn lengths(min: i64, max: i64) -> Option<Lengths> {
        Some(Lengths {
            min,
            median: (min + max) as f64 / 2.0,
            p95: max as f64,
            max,
            total_elements: 100 * (min + max) / 2,
            distinct_elements: None,
            fixed: (min == max).then_some(min),
            top_key_share: None,
            value_kinds: None,
            few_aligned_rows: None,
            apart_from: Vec::new(),
        })
    }

    fn keep_beats_extract(d: &Decision) {
        assert!(
            d.scores.keep > d.scores.extract,
            "keep {} should beat extract {}",
            d.scores.keep,
            d.scores.extract
        );
    }

    fn keep_is_largest(d: &Decision) {
        keep_beats_extract(d);
        assert!(d.scores.keep > d.scores.simplify, "{:?}", d.scores);
    }

    fn kv(distinct: i64, dup: i64, reuse: f64) -> Option<KeyValue> {
        Some(KeyValue {
            key_field: "key".into(),
            value_field: "value".into(),
            distinct_keys: distinct,
            max_duplicate_keys_per_row: dup,
            key_reuse: reuse,
            populated_extras: Vec::new(),
        })
    }

    // --- Guards --------------------------------------------------------------

    #[test]
    fn fhir_telecom_singleton_list_is_collapsed_not_split() {
        let mut r = at(row(Shape::ListStruct), "patient", "telecom");
        r.lengths = lengths(1, 1);
        r.fields = fields(&[
            ("system", "VARCHAR"),
            ("value", "VARCHAR"),
            ("use", "VARCHAR"),
        ]);
        let d = one(r);
        assert_eq!(d.action, Action::SimplifyOrRepack);
        assert_eq!(d.simplify, Some(SimplifyKind::CollapseSingleton));
        assert_eq!(d.guard, Some("singleton_list"));
        keep_beats_extract(&d);

        let mut scalars = at(row(Shape::ListScalar), "place", "websites");
        scalars.lengths = lengths(1, 1);
        scalars.element_type = Some("VARCHAR".into());
        let d = one(scalars);
        assert_eq!(d.action, Action::KeepNested);
        assert_eq!(d.guard, Some("singleton_list"));
        assert_eq!(d.kept_as, Some(KeptAs::List));
        keep_is_largest(&d);
    }

    #[test]
    fn coordinates_stay_a_list() {
        let mut r = at(row(Shape::ListScalar), "event", "location");
        r.lengths = lengths(2, 2);
        r.element_type = Some("DOUBLE".into());
        let d = one(r);
        assert_eq!(d.action, Action::KeepNested);
        assert_eq!(d.guard, Some("numeric_tuple"));
        assert_eq!(d.kept_as, Some(KeptAs::List));
        keep_is_largest(&d);
    }

    #[test]
    fn pmid_text_struct_is_unwrapped() {
        let mut r = at(row(Shape::TextStruct), "article", "PMID");
        r.fields = fields(&[("#text", "VARCHAR"), ("Version", "VARCHAR")]);
        let d = one(r);
        assert_eq!(d.action, Action::SimplifyOrRepack);
        assert_eq!(d.simplify, Some(SimplifyKind::UnwrapText));
        assert_eq!(d.guard, Some("text_struct"));
        keep_beats_extract(&d);
    }

    #[test]
    fn abstract_inverted_index_stays_a_map() {
        let mut r = at(row(Shape::Map), "work", "abstract_inverted_index");
        r.key_type = Some("VARCHAR".into());
        r.element_type = Some("BIGINT[]".into());
        r.lengths = Some(Lengths {
            distinct_elements: Some(INVERTED_INDEX_MIN_KEYS),
            ..lengths(20, 300).unwrap()
        });
        r.field_names_look_like_values = true;
        let d = one(r);
        assert_eq!(d.action, Action::KeepNested);
        assert_eq!(d.guard, Some("inverted_index"));
        assert_eq!(d.kept_as, Some(KeptAs::Map));
        keep_is_largest(&d);
    }

    /// A map of `value` values whose `distinct` keys recur so that the
    /// commonest is on `top` of its rows, `median` entries a row.
    fn keyed_map(value: &str, distinct: i64, top: f64, median: f64) -> NestedColumnEvidence {
        let mut r = at(row(Shape::Map), "t", "m");
        r.key_type = Some("VARCHAR".into());
        r.element_type = Some(value.into());
        r.all_fields_same_type = true;
        r.field_names_look_like_values = true;
        r.lengths = Some(Lengths {
            median,
            distinct_elements: Some(distinct),
            top_key_share: Some(top),
            ..lengths(1, 3).unwrap()
        });
        r
    }

    fn option_bag_kept(d: &Decision) {
        assert_eq!(d.action, Action::KeepNested, "{:?}", d.evidence);
        assert_eq!(d.guard, Some("option_bag"));
        assert_eq!(d.kept_as, Some(KeptAs::Map));
        assert!(d.evidence[0].contains("options"), "{:?}", d.evidence);
        keep_is_largest(d);
    }

    fn map_extracted(d: &Decision) {
        assert_eq!(d.action, Action::ExtractTable, "{:?}", d.evidence);
        assert_eq!(d.guard, None);
        assert_eq!(d.extraction.as_ref().unwrap().kind, ExtractKind::MapKeys);
    }

    fn with_kinds(mut r: NestedColumnEvidence, kinds: &[&str]) -> NestedColumnEvidence {
        r.lengths.as_mut().unwrap().value_kinds =
            Some(kinds.iter().map(|k| k.to_string()).collect());
        r
    }

    #[test]
    fn a_small_bag_of_options_stays_a_map() {
        // Download options: seven keys, the commonest on most rows, two a
        // row, values of mixed kinds (text and objects).
        option_bag_kept(&one(with_kinds(
            keyed_map("JSON", 7, 0.85, 2.0),
            &["OBJECT", "TEXT"],
        )));
        option_bag_kept(&one(with_kinds(
            keyed_map("VARIANT", 7, 0.85, 2.0),
            &["ARRAY", "NUMBER", "TEXT"],
        )));
        // Environment variables: text values, one setting most rows carry.
        // Kept, but as a judgement the explorer may overrule.
        let d = one(keyed_map("VARCHAR", 38, 0.55, 1.0));
        option_bag_kept(&d);
        assert!(
            d.evidence[0].starts_with("kept as a likely bag of options"),
            "{:?}",
            d.evidence
        );
        // The same text values typed JSON are judged the same way.
        for value in ["JSON", "VARIANT"] {
            let d = one(with_kinds(keyed_map(value, 38, 0.55, 1.0), &["TEXT"]));
            option_bag_kept(&d);
            assert!(
                d.evidence[0].starts_with("kept as a likely bag of options"),
                "{:?}",
                d.evidence
            );
        }
    }

    #[test]
    fn a_map_of_values_of_one_kind_is_no_bag_of_options() {
        // The same size and recurrence, but every value an object, or a number.
        for kind in ["OBJECT", "NUMBER"] {
            map_extracted(&one(with_kinds(keyed_map("JSON", 7, 0.85, 2.0), &[kind])));
        }
        // A JSON map whose kinds were not measured is not guarded.
        map_extracted(&one(keyed_map("JSON", 7, 0.85, 2.0)));
        // Counts per date, weights and flags by key are data.
        for value in [
            "BIGINT",
            "DOUBLE",
            "DECIMAL(9,2)",
            "BOOLEAN",
            "DATE",
            "TIMESTAMP",
        ] {
            let mut r = keyed_map(value, 7, 1.0, 3.0);
            r.key_type = Some("DATE".into());
            map_extracted(&one(r));
        }
    }

    #[test]
    fn a_map_whose_keys_point_at_a_table_is_no_bag_of_options() {
        let mut r = with_kinds(keyed_map("JSON", 7, 0.85, 2.0), &["OBJECT", "TEXT"]);
        r.key_overlaps = vec![overlap("languages", "code", 1.0)];
        map_extracted(&one(r));
        let mut r = keyed_map("VARCHAR", 7, 0.85, 2.0);
        r.key_overlaps = vec![overlap("languages", "code", 1.0)];
        map_extracted(&one(r));
    }

    #[test]
    fn a_map_keyed_by_data_of_the_same_size_still_extracts() {
        // File path to checksum: as few entries a row, but each row's keys
        // are its own, so no key is on most rows.
        map_extracted(&one(keyed_map("VARCHAR", 38, 0.18, 1.0)));
        // Platform to a record: every row carries the same keys, but each
        // value is a record of its own fields.
        map_extracted(&one(keyed_map(
            "STRUCT(url VARCHAR, sha256 VARCHAR)",
            7,
            1.0,
            2.0,
        )));
        map_extracted(&one(keyed_map("MAP(VARCHAR, JSON)", 7, 1.0, 2.0)));
        map_extracted(&one(keyed_map("VARCHAR[]", 7, 1.0, 2.0)));
    }

    #[test]
    fn the_option_bag_guard_holds_to_its_bounds() {
        let bag = |distinct, top, median| one(keyed_map("VARCHAR", distinct, top, median));
        // The commonest key's share of rows.
        option_bag_kept(&bag(7, OPTION_BAG_MIN_KEY_SHARE, 2.0));
        map_extracted(&bag(7, OPTION_BAG_MIN_KEY_SHARE - 0.01, 2.0));
        // Entries a row at the median.
        option_bag_kept(&bag(7, 0.9, OPTION_BAG_MAX_ENTRIES));
        map_extracted(&bag(7, 0.9, OPTION_BAG_MAX_ENTRIES + 0.5));
        // Distinct keys across the table.
        option_bag_kept(&bag(OPTION_BAG_MAX_KEYS, 0.9, 2.0));
        map_extracted(&bag(OPTION_BAG_MAX_KEYS + 1, 0.9, 2.0));
        // A map with no measured share is not guarded.
        let mut unmeasured = keyed_map("VARCHAR", 7, 0.9, 2.0);
        unmeasured.lengths.as_mut().unwrap().top_key_share = None;
        map_extracted(&one(unmeasured));
    }

    #[test]
    fn package_ndc_code_bag_stays_a_list() {
        let mut r = at(row(Shape::ListScalar), "drug", "package_ndc");
        r.element_type = Some("VARCHAR".into());
        r.lengths = lengths(1, 3921);
        r.key_overlaps = vec![overlap("product", "ndc", 0.4)];
        let d = one(r);
        assert_eq!(d.action, Action::KeepNested);
        assert_eq!(d.guard, Some("code_bag"));
        keep_is_largest(&d);
    }

    #[test]
    fn otel_attributes_are_repacked_not_split() {
        let mut r = at(row(Shape::ListStruct), "span", "attributes");
        r.fields = fields(&[("key", "VARCHAR"), ("value", "VARCHAR")]);
        r.key_value = kv(40, 1, 0.9);
        let d = one(r);
        assert_eq!(d.action, Action::SimplifyOrRepack);
        assert_eq!(d.simplify, Some(SimplifyKind::RepackMap));
        assert_eq!(d.guard, Some("small_pair"));
        keep_beats_extract(&d);

        // Two fields that are no key-value pair and point nowhere: kept.
        let mut pair = at(row(Shape::ListStruct), "formula_patch", "resolves");
        pair.fields = fields(&[("url", "VARCHAR"), ("note", "VARCHAR")]);
        let d = one(pair);
        assert_eq!(d.action, Action::KeepNested);
        assert_eq!(d.guard, Some("small_pair"));
        keep_is_largest(&d);
    }

    #[test]
    fn versions_attribute_struct_stays() {
        let mut r = at(row(Shape::Struct), "formula", "versions");
        r.fields = fields(&[
            ("stable", "VARCHAR"),
            ("head", "VARCHAR"),
            ("bottle", "BOOLEAN"),
        ]);
        let d = one(r);
        assert_eq!(d.action, Action::KeepNested);
        assert_eq!(d.guard, Some("attribute_struct"));
        assert_eq!(d.kept_as, Some(KeptAs::Struct));
        keep_is_largest(&d);
    }

    #[test]
    fn ruby_source_checksum_one_field_struct_is_unwrapped() {
        let mut r = at(row(Shape::Struct), "formula", "ruby_source_checksum");
        r.fields = fields(&[("sha256", "VARCHAR")]);
        r.all_fields_same_type = true;
        let d = one(r);
        assert_eq!(d.action, Action::SimplifyOrRepack);
        assert_eq!(d.simplify, Some(SimplifyKind::UnwrapStruct));
        assert_eq!(d.guard, Some("attribute_struct"));
        keep_beats_extract(&d);
    }

    #[test]
    fn github_payload_variant_stays() {
        let d = one(at(row(Shape::Variant), "event", "payload"));
        assert_eq!(d.action, Action::KeepNested);
        assert_eq!(d.guard, Some("discriminated_union"));
        assert_eq!(d.kept_as, Some(KeptAs::Variant));
        keep_is_largest(&d);

        // A sparse struct explained by a type column, with no list beneath.
        let mut shot = at(row(Shape::Struct), "event", "shot");
        shot.non_null_rows = 3;
        shot.fields = fields(&[("xg", "DOUBLE"), ("outcome", "VARCHAR")]);
        shot.discriminator = Some(Discriminator {
            column: "type".into(),
            explained: 1.0,
        });
        let d = one(shot);
        assert_eq!(d.guard, Some("discriminated_union"));
        assert_eq!(d.kept_as, Some(KeptAs::Struct));
    }

    #[test]
    fn an_empty_column_is_kept() {
        let mut r = at(row(Shape::ListStruct), "t", "items");
        r.non_null_rows = 0;
        r.lengths = None;
        r.fields = fields(&[("a", "VARCHAR"), ("b", "VARCHAR"), ("c", "VARCHAR")]);
        let d = one(r);
        assert_eq!(d.action, Action::KeepNested);
        assert_eq!(d.guard, Some("no_populated_rows"));
        assert!(
            d.evidence[0].contains("no populated rows"),
            "{:?}",
            d.evidence
        );
        assert!(d.scores.extract.is_finite() && d.scores.keep.is_finite());
        keep_is_largest(&d);

        let mut none = at(row(Shape::Struct), "t", "s");
        none.rows = 0;
        none.non_null_rows = 0;
        let d = one(none);
        assert_eq!(d.guard, Some("no_populated_rows"));
    }

    #[test]
    fn a_bounded_column_is_kept() {
        let mut r = at(row(Shape::ListScalar), "t", "huge");
        r.element_type = Some("VARCHAR".into());
        r.key_overlaps = vec![overlap("p", "sku", 1.0)];
        r.bounded = Some(
            "40 sibling lists, over the 32 compared for parallel lengths: not compared".into(),
        );
        let d = one(r);
        assert_eq!(d.action, Action::KeepNested);
        assert_eq!(d.guard, Some("bounded"));
        assert!(d.evidence[0].contains("not compared"), "{:?}", d.evidence);
        keep_is_largest(&d);
    }

    // --- Extractions ---------------------------------------------------------

    #[test]
    fn a_list_of_keys_becomes_a_bridge() {
        let mut r = at(row(Shape::ListScalar), "formula", "versioned_formulae");
        r.element_type = Some("VARCHAR".into());
        r.key_overlaps = vec![overlap("formula", "name", 0.95)];
        let keys = [key("formula", "name", "VARCHAR")];
        let d = propose(&[r], &keys, &[]).remove(0);
        assert_eq!(d.action, Action::ExtractTable);
        let x = d.extraction.unwrap();
        assert_eq!(x.kind, ExtractKind::ListOfKeys);
        assert_eq!(x.name, "formula_versioned_formulae");
        assert_eq!(x.parent, "formula");
        assert_eq!(x.paths, vec!["versioned_formulae"]);
        assert_eq!(x.item_column.as_deref(), Some("versioned_formula"));
        assert_eq!(x.key, vec!["formula_name", "versioned_formula"]);
        assert_eq!(x.targets, vec![t("versioned_formula", "formula", "name")]);
        assert!(d.scores.extract >= d.scores.keep + EXTRACT_MARGIN);
    }

    /// A child of a table unpicking made points at its whole key, each column
    /// under its own name, and its place takes the next free name.
    #[test]
    fn a_child_of_a_made_table_points_by_its_key() {
        let mut r = at(row(Shape::ListStruct), "orders_line_items", "discounts");
        r.lengths = lengths(1, 5);
        r.fields = fields(&[
            ("code", "VARCHAR"),
            ("amount", "DOUBLE"),
            ("reason", "VARCHAR"),
        ]);
        let made: BTreeMap<String, Vec<String>> = [(
            "orders_line_items".to_string(),
            vec!["order_id".to_string(), "position".to_string()],
        )]
        .into();
        let x = propose_in(&[r], &[], &[], &made)
            .remove(0)
            .extraction
            .unwrap();
        assert_eq!(x.key, ["order_id", "position", "position_2"]);
        assert_eq!(x.parent_key, ["order_id", "position"]);
        assert_eq!(x.pointer_columns(), ["order_id", "position"]);
        assert_eq!(x.position_column(), "position_2");
    }

    fn line_items() -> NestedColumnEvidence {
        let mut r = at(row(Shape::ListStruct), "orders", "line_items");
        r.duckdb_type = "STRUCT(sku VARCHAR, qty INTEGER, unit_price DECIMAL(9,2))[]".into();
        r.rows = 200;
        r.non_null_rows = 200;
        r.lengths = lengths(1, 5);
        r.element_type = Some("STRUCT(sku VARCHAR, qty INTEGER, unit_price DECIMAL(9,2))".into());
        r.fields = fields(&[
            ("sku", "VARCHAR"),
            ("qty", "INTEGER"),
            ("unit_price", "DECIMAL(9,2)"),
        ]);
        r.inner_ids = vec![
            InnerId {
                field: "sku".into(),
                unique_overall: false,
                unique_in_parent: false,
                points_at: Some(overlap("products", "sku", 1.0)),
            },
            // A coincidence: quantities 1 to 4 are also order ids.
            InnerId {
                field: "qty".into(),
                unique_overall: false,
                unique_in_parent: false,
                points_at: Some(overlap("orders", "order_id", 1.0)),
            },
        ];
        r
    }

    fn orders_keys() -> Vec<TableKey> {
        vec![
            key("customers", "customer_id", "VARCHAR"),
            key("orders", "order_id", "INTEGER"),
            key("products", "sku", "VARCHAR"),
        ]
    }

    #[test]
    fn a_list_of_records_becomes_a_child_keyed_by_position() {
        let d = propose(&[line_items()], &orders_keys(), &[]).remove(0);
        assert_eq!(d.action, Action::ExtractTable);
        let x = d.extraction.unwrap();
        assert_eq!(x.kind, ExtractKind::ListOfRecords);
        assert_eq!(x.name, "orders_line_items");
        assert_eq!(x.key, vec!["order_id", "position"]);
        assert_eq!(x.targets, vec![t("sku", "products", "sku")]);
        assert_eq!(x.item_column, None);
    }

    #[test]
    fn siblings_whose_field_types_differ_say_why_they_are_apart() {
        let list = |path: &str, n: &str| {
            let mut r = at(row(Shape::ListStruct), "formula", path);
            r.lengths = lengths(1, 5);
            r.fields = fields(&[("cve", "VARCHAR"), ("score", n), ("note", "VARCHAR")]);
            r.element_type = Some(format!("STRUCT(cve VARCHAR, score {n}, note VARCHAR)"));
            r
        };
        let keys = [key("formula", "name", "VARCHAR")];
        let out = propose(
            &[list("open", "DOUBLE"), list("patched", "VARCHAR")],
            &keys,
            &[],
        );
        for (d, other, why) in [
            (&out[0], "patched", "score is DOUBLE here and VARCHAR there"),
            (&out[1], "open", "score is VARCHAR here and DOUBLE there"),
        ] {
            assert_eq!(d.action, Action::ExtractTable, "{:?}", d.evidence);
            let want = format!(
                "not combined with {other}: their records share field names but not types ({why})"
            );
            assert!(d.evidence.contains(&want), "{:?}", d.evidence);
        }
    }

    /// The key the proposer writes starts with the pointer columns the SQL
    /// builds, as [`pointer_name`] names them.
    #[test]
    fn a_keys_pointer_entries_are_pointer_names() {
        let mut keys_list = at(row(Shape::ListScalar), "formula", "versioned_formulae");
        keys_list.element_type = Some("VARCHAR".into());
        keys_list.key_overlaps = vec![overlap("formula", "name", 0.95)];
        let cases = [
            (line_items(), orders_keys()),
            (keys_list, vec![key("formula", "name", "VARCHAR")]),
        ];
        for (r, keys) in cases {
            let x = propose(&[r], &keys, &[]).remove(0).extraction.unwrap();
            let named: Vec<String> = x
                .parent_key
                .iter()
                .map(|k| pointer_name(&x.parent, k))
                .collect();
            assert!(!named.is_empty(), "{x:?}");
            assert_eq!(x.key[..named.len()], named[..], "{x:?}");
            assert_eq!(x.pointer_columns(), named, "{x:?}");
        }
    }

    #[test]
    fn an_inner_id_unique_overall_is_the_key() {
        let mut r = line_items();
        r.inner_ids.push(InnerId {
            field: "line_id".into(),
            unique_overall: true,
            unique_in_parent: true,
            points_at: None,
        });
        let x = propose(&[r.clone()], &orders_keys(), &[])
            .remove(0)
            .extraction
            .unwrap();
        assert_eq!(x.key, vec!["line_id"]);

        // Unique only within its order: the order's key, then the id.
        r.inner_ids.last_mut().unwrap().unique_overall = false;
        let x = propose(&[r], &orders_keys(), &[])
            .remove(0)
            .extraction
            .unwrap();
        assert_eq!(x.key, vec!["order_id", "line_id"]);
    }

    #[test]
    fn value_named_struct_fields_become_rows() {
        let mut r = at(row(Shape::Struct), "bottle", "stable.files");
        r.fields = fields(&[
            ("arm64_sonoma", "STRUCT(url VARCHAR, sha256 VARCHAR)"),
            ("arm64_ventura", "STRUCT(url VARCHAR, sha256 VARCHAR)"),
            ("x86_64_linux", "STRUCT(url VARCHAR, sha256 VARCHAR)"),
        ]);
        r.all_fields_same_type = true;
        r.field_names_look_like_values = true;
        // A struct field below it is carried inside the table, not decided alone.
        let mut inner = at(row(Shape::Struct), "bottle", "stable.files.arm64_sonoma");
        inner.fields = fields(&[("url", "VARCHAR"), ("sha256", "VARCHAR")]);
        let keys = [key("bottle", "name", "VARCHAR")];
        let out = propose(&[inner, r], &keys, &[]);
        let d = &out[0];
        assert_eq!(d.column_path, "stable.files");
        assert_eq!(d.action, Action::ExtractTable);
        let x = d.extraction.as_ref().unwrap();
        assert_eq!(x.kind, ExtractKind::HomogeneousStruct);
        assert_eq!(x.name, "bottle_files");
        assert_eq!(x.key, vec!["bottle_name", "key"]);
        assert_eq!(x.item_column.as_deref(), Some("key"));
        assert_eq!(out[1].action, Action::KeepNested);
        assert!(
            out[1].evidence[0].contains("stable.files"),
            "{:?}",
            out[1].evidence
        );
    }

    #[test]
    fn a_map_becomes_rows() {
        let mut r = at(row(Shape::Map), "formula", "variations");
        r.key_type = Some("VARCHAR".into());
        r.element_type = Some("STRUCT(dependencies VARCHAR[])".into());
        r.all_fields_same_type = true;
        r.field_names_look_like_values = true;
        let keys = [key("formula", "name", "VARCHAR")];
        let d = propose(&[r], &keys, &[]).remove(0);
        assert_eq!(d.action, Action::ExtractTable);
        let x = d.extraction.unwrap();
        assert_eq!(x.kind, ExtractKind::MapKeys);
        assert_eq!(x.name, "formula_variations");
        assert_eq!(x.key, vec!["formula_name", "key"]);
        assert_eq!(x.item_column.as_deref(), Some("key"));
    }

    fn key_list(table: &str, path: &str, target: (&str, &str)) -> NestedColumnEvidence {
        let mut r = at(row(Shape::ListScalar), table, path);
        r.element_type = Some("VARCHAR".into());
        r.key_overlaps = vec![overlap(target.0, target.1, 1.0)];
        r
    }

    #[test]
    fn parallel_lists_zip_into_one_table() {
        let group = vec![
            "answers.answer_id".to_string(),
            "answers.question_id".to_string(),
        ];
        let mut a = key_list("squad", "answers.answer_id", ("answer", "answer_id"));
        let mut b = key_list("squad", "answers.question_id", ("question", "question_id"));
        a.parallel_group = group.clone();
        b.parallel_group = group.clone();
        // A list outside the parallel group, a bag of codes, stays out.
        let mut c = at(row(Shape::ListScalar), "squad", "context_tags");
        c.element_type = Some("VARCHAR".into());
        let keys = [key("squad", "id", "VARCHAR")];
        let out = propose(&[c, b, a], &keys, &[]);
        let x = out[0].extraction.clone().unwrap();
        assert_eq!(x.kind, ExtractKind::ZippedArrays);
        assert_eq!(x.paths, group);
        assert_eq!(x.name, "squad_answer");
        // Keyed by position; both lists' pointers survive.
        assert_eq!(x.key, vec!["squad_id", "position"]);
        assert_eq!(
            x.targets,
            vec![
                t("answer_id", "answer", "answer_id"),
                t("question_id", "question", "question_id"),
            ]
        );
        assert_eq!(x.item_column, None);
        assert_eq!(out[1].extraction.as_ref(), Some(&x));
        assert_eq!(out[2].column_path, "context_tags");
        assert_eq!(out[2].action, Action::KeepNested);
        assert_eq!(out[2].guard, Some("code_bag"));
    }

    fn parallel(mut r: NestedColumnEvidence, group: &[&str]) -> NestedColumnEvidence {
        r.parallel_group = group.iter().map(|p| p.to_string()).collect();
        r
    }

    fn value_list(path: &str, ty: &str, lengths: Option<Lengths>) -> NestedColumnEvidence {
        let mut r = at(row(Shape::ListScalar), "t", path);
        r.element_type = Some(ty.into());
        r.lengths = lengths;
        r
    }

    #[test]
    fn a_reasons_list_rides_with_its_parallel_keys() {
        let group = ["conflicts_with", "conflicts_with_reasons"];
        let names = parallel(key_list("formula", group[0], ("formula", "name")), &group);
        let mut reasons = at(row(Shape::ListScalar), "formula", group[1]);
        reasons.element_type = Some("VARCHAR".into());
        let reasons = parallel(reasons, &group);
        let keys = [key("formula", "name", "VARCHAR")];
        let out = propose(&[reasons, names], &keys, &[]);
        let x = out[0].extraction.clone().unwrap();
        assert_eq!(x.kind, ExtractKind::ZippedArrays);
        assert_eq!(x.paths, group);
        assert_eq!(x.targets, vec![t("conflicts_with", "formula", "name")]);
        assert_eq!(x.key, vec!["formula_name", "position"]);
        assert_eq!(x.item_column.as_deref(), Some("conflicts_with"));
        let rider = &out[1];
        assert_eq!(rider.column_path, "conflicts_with_reasons");
        assert_eq!(rider.action, Action::ExtractTable);
        assert_eq!(rider.guard, None);
        assert_eq!(rider.extraction.as_ref(), Some(&x));
        assert!(rider.scores.extract >= rider.scores.keep + EXTRACT_MARGIN);
        assert!(
            rider
                .evidence
                .iter()
                .any(|e| e.contains("code-bag guard does not apply")),
            "{:?}",
            rider.evidence
        );
    }

    #[test]
    fn aligned_value_lists_zip_without_a_target() {
        let group = ["answers.answer_start", "answers.text"];
        let three = Some(Lengths {
            p95: 3.0,
            ..lengths(1, 4).unwrap()
        });
        let rows = vec![
            parallel(value_list(group[0], "INTEGER", three.clone()), &group),
            parallel(value_list(group[1], "VARCHAR", three), &group),
        ];
        let out = propose(&rows, &[key("t", "id", "VARCHAR")], &[]);
        for d in &out {
            assert_eq!(d.action, Action::ExtractTable, "{:?}", d.evidence);
            assert_eq!(d.guard, None);
        }
        let x = out[0].extraction.clone().unwrap();
        assert_eq!(x.kind, ExtractKind::ZippedArrays);
        assert_eq!(x.name, "t_answer");
        assert!(x.targets.is_empty());
        assert_eq!(x.item_column, None);
        assert_eq!(x.key, vec!["t_id", "position"]);
        assert_eq!(x.parent_key, vec!["id"]);
        assert_eq!(out[1].extraction.as_ref(), Some(&x));
    }

    #[test]
    fn a_subtype_array_extracts_alone_beside_aligned_lists() {
        let group = ["payload.commits", "payload.labels", "payload.notes"];
        let mut payload = at(row(Shape::Struct), "event", "payload");
        payload.fields = fields(&[("size", "INTEGER")]);
        payload.discriminator = Some(Discriminator {
            column: "type".into(),
            explained: 1.0,
        });
        let mut commits = at(row(Shape::ListStruct), "event", group[0]);
        commits.fields = fields(&[
            ("sha", "VARCHAR"),
            ("message", "VARCHAR"),
            ("url", "VARCHAR"),
        ]);
        let mut labels = at(row(Shape::ListScalar), "event", group[1]);
        labels.element_type = Some("VARCHAR".into());
        let mut notes = at(row(Shape::ListScalar), "event", group[2]);
        notes.element_type = Some("VARCHAR".into());
        let rows = vec![
            payload,
            parallel(commits, &group),
            parallel(labels, &group),
            parallel(notes, &group),
        ];
        let out = propose(&rows, &[key("event", "id", "VARCHAR")], &[]);
        let by = |p: &str| out.iter().find(|d| d.column_path == p).unwrap();
        let sub = by_extraction(by("payload.commits"));
        assert_eq!(sub.kind, ExtractKind::SubtypeArray);
        assert_eq!(sub.filter.as_deref(), Some("type"));
        assert_eq!(sub.paths, vec!["payload.commits"]);
        let zip = by_extraction(by("payload.labels"));
        assert_eq!(zip.kind, ExtractKind::ZippedArrays);
        assert_eq!(zip.paths, vec!["payload.labels", "payload.notes"]);
    }

    fn by_extraction(d: &Decision) -> Extraction {
        d.extraction
            .clone()
            .unwrap_or_else(|| panic!("{:?}", d.evidence))
    }

    #[test]
    fn aligned_singleton_or_tuple_lists_do_not_zip() {
        let group = ["a", "b"];
        let kept = |rows: Vec<NestedColumnEvidence>, guard: &str| {
            for d in propose(&rows, &[], &[]) {
                assert_eq!(d.action, Action::KeepNested, "{:?}", d.evidence);
                assert_eq!(d.guard, Some(guard));
                keep_is_largest(&d);
            }
        };
        // Mostly one element a row: no hidden list of records.
        let one_ish = Some(Lengths {
            p95: 1.0,
            ..lengths(1, 2).unwrap()
        });
        kept(
            vec![
                parallel(value_list("a", "VARCHAR", one_ish.clone()), &group),
                parallel(value_list("b", "VARCHAR", one_ish), &group),
            ],
            "code_bag",
        );
        // Pairs of numbers: tuples, guarded before any zipping.
        kept(
            vec![
                parallel(value_list("a", "DOUBLE", lengths(2, 2)), &group),
                parallel(value_list("b", "DOUBLE", lengths(2, 2)), &group),
            ],
            "numeric_tuple",
        );
        // Fixed pairs of text are tuples too.
        kept(
            vec![
                parallel(value_list("a", "VARCHAR", lengths(2, 2)), &group),
                parallel(value_list("b", "VARCHAR", lengths(2, 2)), &group),
            ],
            "code_bag",
        );
    }

    #[test]
    fn sibling_lists_combine_with_a_kind_column() {
        let group = vec![
            "build_dependencies".to_string(),
            "dependencies".to_string(),
            "test_dependencies".to_string(),
        ];
        let rows: Vec<_> = group
            .iter()
            .map(|p| {
                let mut r = key_list("formula", p, ("formula", "name"));
                r.sibling_group = group.clone();
                r
            })
            .collect();
        let keys = [key("formula", "name", "VARCHAR")];
        let out = propose(&rows, &keys, &[]);
        let x = out[0].extraction.clone().unwrap();
        assert_eq!(x.kind, ExtractKind::CombinedSiblings);
        assert_eq!(x.name, "formula_dependency");
        assert_eq!(x.paths, group);
        assert_eq!(x.source_column.as_deref(), Some("kind"));
        assert_eq!(x.item_column.as_deref(), Some("dependency"));
        assert_eq!(x.key, vec!["formula_name", "kind", "dependency"]);
        assert_eq!(x.targets, vec![t("dependency", "formula", "name")]);
        assert!(out.iter().all(|d| d.extraction.as_ref() == Some(&x)));

        // Lists inside one struct take the struct's name.
        let group = vec![
            "vulnerabilities.open".to_string(),
            "vulnerabilities.patched".to_string(),
        ];
        let mut rows = Vec::new();
        for p in &group {
            let mut r = at(row(Shape::ListStruct), "formula", p);
            r.fields = fields(&[
                ("id", "VARCHAR"),
                ("severity", "VARCHAR"),
                ("url", "VARCHAR"),
            ]);
            r.sibling_group = group.clone();
            rows.push(r);
        }
        let x = propose(&rows, &keys, &[]).remove(0).extraction.unwrap();
        assert_eq!(x.name, "formula_vulnerability");
        assert_eq!(x.key, vec!["formula_name", "kind", "position"]);
    }

    #[test]
    fn a_subtype_array_is_filtered_by_its_discriminator() {
        let mut payload = at(row(Shape::Struct), "event", "payload");
        payload.non_null_rows = 30;
        payload.fields = fields(&[
            ("size", "INTEGER"),
            (
                "commits",
                "STRUCT(sha VARCHAR, message VARCHAR, url VARCHAR)[]",
            ),
        ]);
        payload.discriminator = Some(Discriminator {
            column: "type".into(),
            explained: 1.0,
        });
        let mut commits = at(row(Shape::ListStruct), "event", "payload.commits");
        commits.non_null_rows = 30;
        commits.fields = fields(&[
            ("sha", "VARCHAR"),
            ("message", "VARCHAR"),
            ("url", "VARCHAR"),
        ]);
        let keys = [key("event", "id", "VARCHAR")];
        let out = propose(&[commits, payload], &keys, &[]);
        assert_eq!(out[0].column_path, "payload");
        assert_eq!(out[0].action, Action::KeepNested);
        assert_eq!(out[0].guard, Some("attribute_struct"));
        let x = out[1].extraction.clone().unwrap();
        assert_eq!(x.kind, ExtractKind::SubtypeArray);
        assert_eq!(x.filter.as_deref(), Some("type"));
        assert_eq!(x.name, "event_commits");
        assert_eq!(x.key, vec!["event_id", "position"]);
    }

    #[test]
    fn twenty_keys_repack_to_a_struct_twenty_one_to_a_map() {
        let repack = |distinct, dup, reuse| {
            let mut r = row(Shape::ListStruct);
            r.fields = fields(&[("key", "VARCHAR"), ("value", "VARCHAR")]);
            r.key_value = kv(distinct, dup, reuse);
            one(r).simplify
        };
        assert_eq!(
            repack(REPACK_STRUCT_MAX_KEYS, 1, 1.0),
            Some(SimplifyKind::RepackStruct)
        );
        assert_eq!(
            repack(REPACK_STRUCT_MAX_KEYS + 1, 1, 1.0),
            Some(SimplifyKind::RepackMap)
        );
        // A key repeating within a row is never repacked.
        assert_eq!(repack(5, 2, 1.0), None);
        assert_eq!(repack(5, 1, 0.4), Some(SimplifyKind::RepackMap));
        assert_eq!(repack(5, 1, 0.5), Some(SimplifyKind::RepackStruct));
    }

    #[test]
    fn a_marginal_lead_keeps_nested() {
        // A map of at most one key a row: its keys are values, but no more.
        let mut r = at(row(Shape::Map), "t", "options");
        r.key_type = Some("VARCHAR".into());
        r.element_type = Some("VARCHAR".into());
        r.lengths = lengths(1, 1);
        let d = one(r);
        assert!(d.scores.extract > d.scores.keep, "{:?}", d.scores);
        assert!(d.scores.extract < d.scores.keep + EXTRACT_MARGIN);
        assert_eq!(d.action, Action::KeepNested);
        assert_eq!(d.guard, None);
        assert_eq!(d.kept_as, Some(KeptAs::Map));
        assert!(d.evidence[0].contains("margin"), "{:?}", d.evidence);
    }

    #[test]
    fn a_one_field_record_list_with_a_unique_id_is_extracted() {
        let mut r = at(row(Shape::ListStruct), "t", "shas");
        r.fields = fields(&[("sha", "VARCHAR")]);
        r.inner_ids = vec![InnerId {
            field: "sha".into(),
            unique_overall: true,
            unique_in_parent: true,
            points_at: None,
        }];
        let d = one(r);
        assert_eq!(d.action, Action::ExtractTable, "{:?}", d.evidence);
        let x = d.extraction.unwrap();
        assert_eq!(x.kind, ExtractKind::ListOfRecords);
        assert_eq!(x.key, vec!["sha"]);
    }

    #[test]
    fn a_one_field_record_list_pointing_at_a_key_is_extracted() {
        let mut r = at(row(Shape::ListStruct), "orders", "items");
        r.fields = fields(&[("sku", "VARCHAR")]);
        r.inner_ids = vec![InnerId {
            field: "sku".into(),
            unique_overall: false,
            unique_in_parent: false,
            points_at: Some(overlap("products", "sku", 1.0)),
        }];
        let d = propose(&[r], &orders_keys(), &[]).remove(0);
        assert_eq!(d.action, Action::ExtractTable, "{:?}", d.evidence);
        let x = d.extraction.unwrap();
        assert_eq!(x.key, vec!["order_id", "position"]);
        assert_eq!(x.targets, vec![t("sku", "products", "sku")]);
    }

    #[test]
    fn a_wrapper_inside_a_wrapper_is_neatened_once() {
        // STRUCT(meta STRUCT(total INTEGER)): both are structs of one field.
        let mut outer = at(row(Shape::Struct), "t", "header");
        outer.fields = fields(&[("meta", "STRUCT(total INTEGER)")]);
        let mut inner = at(row(Shape::Struct), "t", "header.meta");
        inner.fields = fields(&[("total", "INTEGER")]);
        let out = propose(&[outer, inner], &[], &[]);
        assert_eq!(out[0].simplify, Some(SimplifyKind::UnwrapStruct));
        assert_eq!(out[1].action, Action::KeepNested, "{:?}", out[1].evidence);
        assert_eq!(out[1].simplify, None);
        assert!(
            out[1].evidence[0].contains("inside header"),
            "{:?}",
            out[1].evidence
        );
    }

    #[test]
    fn a_group_inside_an_extracted_struct_is_kept_whole() {
        // A struct whose field names are values holds two aligned key lists.
        let mut s = at(row(Shape::Struct), "t", "by_platform");
        s.fields = fields(&[
            ("arm64", "VARCHAR[]"),
            ("x86_64", "VARCHAR[]"),
            ("linux", "VARCHAR[]"),
        ]);
        s.all_fields_same_type = true;
        s.field_names_look_like_values = true;
        let group = ["by_platform.arm64", "by_platform.x86_64"];
        let a = parallel(key_list("t", group[0], ("p", "sku")), &group);
        let b = parallel(key_list("t", group[1], ("p", "sku")), &group);
        let out = propose(&[a, b, s], &[key("t", "id", "VARCHAR")], &[]);
        assert_eq!(out[0].column_path, "by_platform");
        assert_eq!(out[0].action, Action::ExtractTable);
        for d in &out[1..] {
            assert_eq!(d.action, Action::KeepNested, "{:?}", d.evidence);
            assert_eq!(d.extraction, None);
        }
    }

    #[test]
    fn a_rejected_extraction_is_kept_and_says_so() {
        let rejected = [("orders".to_string(), "line_items".to_string())];
        let d = propose(&[line_items()], &orders_keys(), &rejected).remove(0);
        assert_eq!(d.action, Action::KeepNested);
        assert_eq!(d.guard, Some("rejected"));
        assert_eq!(d.extraction, None);
        assert!(d.evidence[0].contains("explorer"), "{:?}", d.evidence);
        keep_is_largest(&d);
    }

    #[test]
    fn a_keyless_parent_points_by_row() {
        let x = propose(&[line_items()], &[], &[])
            .remove(0)
            .extraction
            .unwrap();
        assert_eq!(x.key, vec!["parent_row", "position"]);
        let r = key_list("orders", "related_skus", ("products", "sku"));
        let x = propose(&[r], &[], &[]).remove(0).extraction.unwrap();
        assert_eq!(x.key, vec!["parent_row", "related_sku"]);
    }

    #[test]
    fn decisions_are_sorted_and_deterministic() {
        let mut rows = orders_rows();
        let zip = ["conflicts_with", "conflicts_with_reasons"];
        rows.push(parallel(
            key_list("orders", zip[0], ("orders", "order_ref")),
            &zip,
        ));
        rows.push(parallel(value_list(zip[1], "VARCHAR", lengths(1, 3)), &zip));
        rows.last_mut().unwrap().table = "orders".into();
        let siblings = vec!["build_skus".to_string(), "test_skus".to_string()];
        for p in &siblings {
            let mut r = key_list("orders", p, ("products", "sku"));
            r.sibling_group = siblings.clone();
            rows.push(r);
        }
        let mut keys = orders_keys();
        keys.insert(1, key("orders", "order_ref", "VARCHAR"));
        keys.push(key("orders", "placed_at", "DATE"));
        let first = propose(&rows, &keys, &[]);
        let grouped: BTreeSet<ExtractKind> = first
            .iter()
            .filter_map(|d| d.extraction.as_ref().map(|x| x.kind))
            .collect();
        assert!(grouped.contains(&ExtractKind::ZippedArrays), "{grouped:?}");
        assert!(
            grouped.contains(&ExtractKind::CombinedSiblings),
            "{grouped:?}"
        );
        // An id is preferred over the other unique columns.
        let items = first
            .iter()
            .find(|d| d.column_path == "line_items")
            .unwrap();
        assert_eq!(items.extraction.as_ref().unwrap().key[0], "order_id");
        let paths: Vec<_> = first
            .iter()
            .map(|d| (d.table.clone(), d.column_path.clone()))
            .collect();
        let mut sorted = paths.clone();
        sorted.sort();
        assert_eq!(paths, sorted);
        for shift in 1..rows.len() {
            let mut shuffled = rows.clone();
            shuffled.rotate_left(shift);
            shuffled.swap(0, rows.len() - 1);
            // Tables' keys move relative to each other; each table's own
            // keys stay in schema order.
            let mut tables: Vec<Vec<TableKey>> = Vec::new();
            for k in &keys {
                match tables.iter().position(|t| t[0].table == k.table) {
                    Some(i) => tables[i].push(k.clone()),
                    None => tables.push(vec![k.clone()]),
                }
            }
            let n = tables.len();
            tables.rotate_left(shift % n);
            let moved: Vec<TableKey> = tables.into_iter().flatten().collect();
            assert_eq!(propose(&shuffled, &moved, &[]), first);
        }
    }

    fn comments() -> NestedColumnEvidence {
        let mut r = at(row(Shape::ListStruct), "posts", "comments");
        r.fields = fields(&[
            ("author", "VARCHAR"),
            ("text", "VARCHAR"),
            ("at", "VARCHAR"),
        ]);
        r
    }

    #[test]
    fn the_parent_key_prefers_an_id() {
        let keys = [
            key("posts", "created_at", "TIMESTAMP"),
            key("posts", "body", "VARCHAR"),
            key("posts", "id", "INTEGER"),
        ];
        let x = propose(&[comments()], &keys, &[])
            .remove(0)
            .extraction
            .unwrap();
        assert_eq!(x.parent_key, vec!["id"]);
        assert_eq!(x.key, vec!["post_id", "position"]);
        // A name ending in id or key beats the rest; ties keep schema order.
        let keys = [
            key("posts", "body", "VARCHAR"),
            key("posts", "slug_key", "VARCHAR"),
            key("posts", "legacy_id", "INTEGER"),
        ];
        let x = propose(&[comments()], &keys, &[])
            .remove(0)
            .extraction
            .unwrap();
        assert_eq!(x.parent_key, vec!["slug_key"]);
        // No key: children point by row and read no parent column.
        let x = propose(&[line_items()], &[], &[])
            .remove(0)
            .extraction
            .unwrap();
        assert!(x.parent_key.is_empty());
    }

    #[test]
    fn an_element_column_named_as_the_pointer_is_neither_key_nor_pointer() {
        let mut r = at(row(Shape::ListStruct), "orders", "lines");
        r.fields = fields(&[
            ("order_id", "INTEGER"),
            ("sku", "VARCHAR"),
            ("qty", "INTEGER"),
        ]);
        r.inner_ids = vec![InnerId {
            field: "order_id".into(),
            unique_overall: false,
            unique_in_parent: true,
            points_at: Some(overlap("orders", "id", 1.0)),
        }];
        let d = propose(&[r], &[key("orders", "id", "INTEGER")], &[]).remove(0);
        let x = d.extraction.clone().unwrap();
        assert_eq!(x.parent_key, vec!["id"]);
        assert_eq!(x.key, vec!["order_id", "position"]);
        assert!(x.targets.is_empty());
        assert!(
            d.evidence
                .iter()
                .any(|e| e.contains("order_id has the name of a column the table adds")),
            "{:?}",
            d.evidence
        );
    }

    #[test]
    fn a_back_pointer_is_no_identifier_so_a_pair_is_held() {
        // The element's order_id repeats the parent's key: it is renamed in
        // the table, so it neither points nor keys, and the pair is small.
        let mut r = at(row(Shape::ListStruct), "orders", "notes");
        r.fields = fields(&[("order_id", "INTEGER"), ("text", "VARCHAR")]);
        r.inner_ids = vec![InnerId {
            field: "order_id".into(),
            unique_overall: false,
            unique_in_parent: false,
            points_at: Some(overlap("orders", "id", 1.0)),
        }];
        let d = propose(&[r], &[key("orders", "id", "INTEGER")], &[]).remove(0);
        assert_eq!(d.action, Action::KeepNested);
        assert_eq!(d.guard, Some("small_pair"));
        assert_eq!(d.scores.extract, 0.0, "{:?}", d.evidence);
    }

    #[test]
    fn a_list_of_keys_named_as_its_pointer_renames_its_items() {
        // issues.issue_numbers under a parent keyed number: the pointer is
        // issue_number, so the items keep the list's own name.
        let mut r = at(row(Shape::ListScalar), "issues", "issue_numbers");
        r.element_type = Some("INTEGER".into());
        r.key_overlaps = vec![overlap("issues", "number", 1.0)];
        let d = propose(&[r], &[key("issues", "number", "INTEGER")], &[]).remove(0);
        assert_eq!(d.action, Action::ExtractTable);
        let x = d.extraction.unwrap();
        assert_eq!(x.item_column.as_deref(), Some("issue_numbers"));
        assert_eq!(x.key, vec!["issue_number", "issue_numbers"]);
        assert_eq!(x.targets, vec![t("issue_numbers", "issues", "number")]);
        assert!(
            d.evidence.iter().any(|e| e.contains(
                "named issue_numbers, since the table already adds a column named issue_number"
            )),
            "{:?}",
            d.evidence
        );
    }

    #[test]
    fn combined_lists_of_keys_named_as_their_pointer_rename_their_items() {
        let group = vec![
            "build_dependency_names".to_string(),
            "test_dependency_names".to_string(),
        ];
        let rows: Vec<_> = group
            .iter()
            .map(|p| {
                let mut r = key_list("dependencies", p, ("dependencies", "name"));
                r.sibling_group = group.clone();
                r
            })
            .collect();
        let d = propose(&rows, &[key("dependencies", "name", "VARCHAR")], &[]).remove(0);
        let x = d.extraction.unwrap();
        assert_eq!(x.kind, ExtractKind::CombinedSiblings);
        assert_eq!(x.parent_key, vec!["name"]);
        assert_eq!(x.item_column.as_deref(), Some("dependency_names"));
        assert_eq!(x.key, vec!["dependency_name", "kind", "dependency_names"]);
        assert_eq!(
            x.targets,
            vec![t("dependency_names", "dependencies", "name")]
        );
        assert!(
            d.evidence
                .iter()
                .any(|e| e.contains("items are named dependency_names")),
            "{:?}",
            d.evidence
        );
    }

    #[test]
    fn a_key_repeating_in_a_row_is_not_repacked() {
        // Two fields: no repack, so the pair is kept.
        let mut pair = at(row(Shape::ListStruct), "span", "attributes");
        pair.fields = fields(&[("key", "VARCHAR"), ("value", "VARCHAR")]);
        pair.key_value = kv(6, 3, 1.0);
        let d = one(pair);
        assert_eq!(d.action, Action::KeepNested);
        assert_eq!(d.simplify, None);
        assert_eq!(d.guard, Some("small_pair"));
        assert!(
            d.evidence.iter().any(|e| e.contains("would lose values")),
            "{:?}",
            d.evidence
        );
        // With a third field the elements are records: a child table.
        let mut records = at(row(Shape::ListStruct), "span", "attributes");
        records.fields = fields(&[
            ("key", "VARCHAR"),
            ("value", "VARCHAR"),
            ("type", "VARCHAR"),
        ]);
        records.key_value = kv(6, 3, 1.0);
        let d = one(records);
        assert_eq!(d.action, Action::ExtractTable, "{:?}", d.evidence);
        assert_eq!(d.extraction.unwrap().kind, ExtractKind::ListOfRecords);
    }

    #[test]
    fn a_filled_extra_field_keeps_a_key_value_list() {
        let mut r = at(row(Shape::ListStruct), "item", "properties");
        r.fields = fields(&[
            ("name", "VARCHAR"),
            ("value", "VARCHAR"),
            ("type", "VARCHAR"),
        ]);
        r.key_value = kv(6, 1, 1.0);
        let repacked = one(r.clone());
        assert_eq!(repacked.action, Action::SimplifyOrRepack);
        r.key_value.as_mut().unwrap().populated_extras = vec!["type".into()];
        let d = one(r);
        assert_eq!(d.action, Action::KeepNested, "{:?}", d.evidence);
        assert_eq!((d.simplify, d.guard), (None, Some("small_pair")));
        assert!(
            d.evidence
                .iter()
                .any(|e| e.contains("type is filled, which a repack would drop")),
            "{:?}",
            d.evidence
        );
    }

    #[test]
    fn no_extract_score_beats_a_guard() {
        let every = EXTRACT_KEYS
            + EXTRACT_RECORDS
            + EXTRACT_INNER_ID
            + EXTRACT_MULTIPLE
            + EXTRACT_VALUE_NAMES
            + EXTRACT_PARALLEL;
        assert!(every < KEEP_PRIOR + KEEP_GUARD + EXTRACT_MARGIN);
        // Alignment alone is no table; with more than one element a row it is.
        const {
            assert!(EXTRACT_PARALLEL < KEEP_PRIOR + EXTRACT_MARGIN);
            assert!(EXTRACT_PARALLEL + EXTRACT_MULTIPLE >= KEEP_PRIOR + EXTRACT_MARGIN);
        }
        // A neatening guard's own weight decides it against keeping.
        for w in [SIMPLIFY_WRAPPER, SIMPLIFY_SINGLETON, SIMPLIFY_KEY_VALUE] {
            assert!(w >= KEEP_PRIOR + SIMPLIFY_MARGIN);
        }
    }

    #[test]
    fn wire_names_are_snake_case() {
        assert_eq!(Action::ExtractTable.as_str(), "extract_table");
        assert_eq!(Action::SimplifyOrRepack.as_str(), "simplify_or_repack");
        assert_eq!(Action::KeepNested.as_str(), "keep_nested");
        assert_eq!(ExtractKind::ListOfKeys.as_str(), "list_of_keys");
        assert_eq!(
            ExtractKind::HomogeneousStruct.as_str(),
            "homogeneous_struct"
        );
        assert_eq!(ExtractKind::CombinedSiblings.as_str(), "combined_siblings");
        assert_eq!(
            SimplifyKind::CollapseSingleton.as_str(),
            "collapse_singleton"
        );
        assert_eq!(SimplifyKind::RepackMap.as_str(), "repack_map");
    }

    // --- The orders fixture --------------------------------------------------

    /// The seven nested columns of `tests/role-fixtures/nested-orders`, as
    /// measurement reads them.
    fn orders_rows() -> Vec<NestedColumnEvidence> {
        let o = |shape, path: &str, ty: &str| {
            let mut r = at(row(shape), "orders", path);
            r.duckdb_type = ty.into();
            r.rows = 200;
            r.non_null_rows = 200;
            r
        };
        let mut shipping = o(
            Shape::Struct,
            "shipping_address",
            "STRUCT(street VARCHAR, city VARCHAR, postcode VARCHAR)",
        );
        shipping.fields = fields(&[
            ("street", "VARCHAR"),
            ("city", "VARCHAR"),
            ("postcode", "VARCHAR"),
        ]);
        shipping.all_fields_same_type = true;

        let mut tags = o(Shape::ListScalar, "tags", "VARCHAR[]");
        tags.non_null_rows = 150;
        tags.lengths = Some(Lengths {
            distinct_elements: Some(8),
            ..lengths(1, 3).unwrap()
        });
        tags.element_type = Some("VARCHAR".into());

        let mut attributes = o(
            Shape::ListStruct,
            "attributes",
            "STRUCT(\"key\" VARCHAR, \"value\" VARCHAR)[]",
        );
        attributes.non_null_rows = 150;
        attributes.lengths = lengths(1, 3);
        attributes.fields = fields(&[("key", "VARCHAR"), ("value", "VARCHAR")]);
        attributes.all_fields_same_type = true;
        attributes.inner_ids = vec![InnerId {
            field: "key".into(),
            unique_overall: false,
            unique_in_parent: true,
            points_at: None,
        }];
        attributes.key_value = kv(6, 1, 1.0);

        let mut billing = o(
            Shape::ListStruct,
            "billing_contacts",
            "STRUCT(\"name\" VARCHAR, email VARCHAR)[]",
        );
        billing.lengths = lengths(1, 1);
        billing.fields = fields(&[("name", "VARCHAR"), ("email", "VARCHAR")]);
        billing.all_fields_same_type = true;
        billing.inner_ids = vec![
            InnerId {
                field: "name".into(),
                unique_overall: true,
                unique_in_parent: true,
                points_at: None,
            },
            InnerId {
                field: "email".into(),
                unique_overall: true,
                unique_in_parent: true,
                points_at: None,
            },
        ];

        let mut related = o(Shape::ListScalar, "related_skus", "VARCHAR[]");
        related.non_null_rows = 150;
        related.lengths = Some(Lengths {
            distinct_elements: Some(25),
            ..lengths(1, 3).unwrap()
        });
        related.element_type = Some("VARCHAR".into());
        related.key_overlaps = vec![overlap("products", "sku", 1.0)];

        let mut note = o(
            Shape::TextStruct,
            "note",
            "STRUCT(\"#text\" VARCHAR, lang VARCHAR)",
        );
        note.fields = fields(&[("#text", "VARCHAR"), ("lang", "VARCHAR")]);
        note.all_fields_same_type = true;

        let mut items = line_items();
        items.duckdb_type = "STRUCT(sku VARCHAR, qty INTEGER, unit_price DECIMAL(9,2))[]".into();
        vec![shipping, tags, attributes, billing, related, note, items]
    }

    #[test]
    fn the_orders_fixture_shapes_decide_as_the_answer_key_says() {
        let out = propose(&orders_rows(), &orders_keys(), &[]);
        let by = |p: &str| out.iter().find(|d| d.column_path == p).unwrap();

        let items = by("line_items");
        assert_eq!(items.action, Action::ExtractTable);
        let x = items.extraction.as_ref().unwrap();
        assert_eq!(x.kind, ExtractKind::ListOfRecords);
        assert_eq!(x.name, "orders_line_items");
        assert_eq!(x.key, vec!["order_id", "position"]);
        assert_eq!(x.targets, vec![t("sku", "products", "sku")]);

        let related = by("related_skus");
        assert_eq!(related.action, Action::ExtractTable);
        let x = related.extraction.as_ref().unwrap();
        assert_eq!(x.kind, ExtractKind::ListOfKeys);
        assert_eq!(x.name, "orders_related_skus");
        assert_eq!(x.key, vec!["order_id", "related_sku"]);
        assert_eq!(x.targets, vec![t("related_sku", "products", "sku")]);

        let shipping = by("shipping_address");
        assert_eq!(shipping.action, Action::KeepNested);
        assert_eq!(shipping.kept_as, Some(KeptAs::Struct));

        let tags = by("tags");
        assert_eq!(tags.action, Action::KeepNested);
        assert_eq!(tags.kept_as, Some(KeptAs::List));

        let simplified = |p: &str| (by(p).action, by(p).simplify);
        assert_eq!(
            simplified("attributes"),
            (Action::SimplifyOrRepack, Some(SimplifyKind::RepackStruct))
        );
        assert_eq!(
            simplified("billing_contacts"),
            (
                Action::SimplifyOrRepack,
                Some(SimplifyKind::CollapseSingleton)
            )
        );
        assert_eq!(
            simplified("note"),
            (Action::SimplifyOrRepack, Some(SimplifyKind::UnwrapText))
        );
        assert_eq!(out.len(), 7);
        assert!(out.iter().all(|d| !d.evidence.is_empty()));
    }
}
