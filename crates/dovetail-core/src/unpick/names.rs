//! Names and pointers: how a name splits into words, when an integer
//! overlap is a real pointer, what a child calls its parent pointer, and
//! which key of a table its children point by.

use std::collections::BTreeSet;

use super::{KEY_OVERLAP_MIN, POSITION};
use crate::nested_evidence::KeyOverlap;
use crate::relate::type_family;

/// Whether values named `name`, of type `ty`, really are the keys `o` matched:
/// at least [`KEY_OVERLAP_MIN`] of them fall in the key, their FineType labels
/// do not disagree, and for integers, which match dense keys by chance, the
/// name resembles the target. It resembles it when it shares a whole
/// `_`-separated word, made singular and lower-cased, with the target key
/// column or the target table's name, ignoring words that only say a column
/// identifies something (`id`, `ids`, `key`, `keys`, `code`, `no`, `num`):
/// `order_id`, `order_ids` and `parent_order` resemble `orders.order_id`;
/// `qty`, `id` and `reorder_level` do not. Text needs no name.
pub fn is_real_pointer(name: &str, ty: &str, o: &KeyOverlap) -> bool {
    if o.overlap < KEY_OVERLAP_MIN || !o.types_agree {
        return false;
    }
    if type_family(ty) != "int" {
        return true;
    }
    let mine = name_words(name);
    let theirs: BTreeSet<String> = name_words(&o.column)
        .into_iter()
        .chain(name_words(&o.table))
        .collect();
    !mine.is_disjoint(&theirs)
}

/// Words that name no thing, only that a column identifies one.
const GENERIC_WORDS: &[&str] = &["id", "ids", "key", "keys", "code", "no", "num"];

/// A name's words, lower-cased: split on any character that is not a letter
/// or digit, where a lower-case letter or digit meets a capital (`userId`),
/// and before the last capital of a run followed by a lower-case letter
/// (`HTTPServer` → `http`, `server`).
fn split_words(name: &str) -> Vec<String> {
    let chars: Vec<char> = name.chars().collect();
    let mut words = Vec::new();
    let mut word = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
            continue;
        }
        if !word.is_empty() && c.is_uppercase() {
            let prev = chars[i - 1];
            let next_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            if prev.is_lowercase() || prev.is_ascii_digit() || (prev.is_uppercase() && next_lower) {
                words.push(std::mem::take(&mut word));
            }
        }
        word.push(c);
    }
    if !word.is_empty() {
        words.push(word);
    }
    words.into_iter().map(|w| w.to_lowercase()).collect()
}

/// A name's words ([`split_words`]), singular, less [`GENERIC_WORDS`].
fn name_words(name: &str) -> BTreeSet<String> {
    split_words(name)
        .into_iter()
        .filter(|w| !GENERIC_WORDS.contains(&w.as_str()))
        .map(|w| singular(&w))
        .filter(|w| !GENERIC_WORDS.contains(&w.as_str()))
        .collect()
}

/// The name a child table gives its pointer to `parent`'s key column `key`:
/// `<singular parent>_<key>`, or `key` unchanged when its words already hold
/// the parent's singular name. `orders.order_id` → `order_id`, `orders.id` →
/// `order_id`, `issues.number` → `issue_number`.
pub fn pointer_name(parent: &str, key: &str) -> String {
    let own = split_words(&singular(parent));
    let words = split_words(key);
    if !own.is_empty() && words.windows(own.len()).any(|w| w == own.as_slice()) {
        key.to_string()
    } else {
        format!("{}_{key}", singular(parent))
    }
}

/// The name a child's own list position takes: [`POSITION`], or the first of
/// `position_2`, `position_3` and so on that none of `pointers` has, case
/// ignored. A child of a table unpicking made points by that table's own
/// `position`, so its elements' places take the next name.
pub fn position_name(pointers: &[String]) -> String {
    let taken = |name: &str| pointers.iter().any(|p| p.eq_ignore_ascii_case(name));
    if !taken(POSITION) {
        return POSITION.to_string();
    }
    (2..)
        .map(|n| format!("{POSITION}_{n}"))
        .find(|name| !taken(name))
        .expect("an unbounded range holds a free name")
}

/// Whether `name` is one of the columns a proposed table adds besides its
/// elements' own: `generated` (its position, source column, ...) or one of
/// `pointers`, the parent pointers. Case is ignored, as DuckDB ignores it.
pub fn is_generated(name: &str, generated: &[&str], pointers: &[String]) -> bool {
    generated
        .iter()
        .copied()
        .chain(pointers.iter().map(String::as_str))
        .any(|g| g.eq_ignore_ascii_case(name))
}

/// The column a list's items take when `item` (the singular of `plural`,
/// the list's last path segment) is a name the table adds
/// ([`is_generated`]): `plural` when that is free, else `<item>_item`.
/// `None` when `item` is free.
pub fn renamed_item(
    item: &str,
    plural: &str,
    generated: &[&str],
    pointers: &[String],
) -> Option<String> {
    if !is_generated(item, generated, pointers) {
        None
    } else if !is_generated(plural, generated, pointers) && !plural.eq_ignore_ascii_case(item) {
        Some(plural.to_string())
    } else {
        Some(format!("{item}_item"))
    }
}

/// The column the items of the scalar list at `path` land in: the singular
/// of its last segment, renamed by [`renamed_item`] when it is [`POSITION`]
/// (the list may zip) or a parent pointer.
pub fn item_column_for(path: &str, pointers: &[String]) -> String {
    let plural = path.rsplit('.').next().unwrap_or(path);
    let item = singular(plural);
    renamed_item(&item, plural, &[POSITION], pointers).unwrap_or(item)
}

/// How much a key column of `table` is preferred as the parent key, lowest
/// first: 0 for `id` or `<singular table>_id`, 1 for a name ending in `id` or
/// `key`, 2 for any other.
pub(super) fn key_rank(table: &str, column: &str) -> u8 {
    let words = split_words(column);
    let mut own_id = split_words(&singular(table));
    own_id.push("id".into());
    if words == ["id"] || words == own_id {
        0
    } else if matches!(words.last().map(String::as_str), Some("id" | "key")) {
        1
    } else {
        2
    }
}

/// A word's singular: `dependencies` → `dependency`, `addresses` → `address`,
/// `formulae` → `formula`, `files` → `file`, `line_items` → `line_item`. A
/// word ending in `ss` is left alone, and so is one whose last `_`-separated
/// word ends in `os`, `us` or `is` after a stem holding a vowel (`macos`,
/// `status`, `analysis`, `various`): those endings are usually part of the
/// word, and a plural left as it is reads better than a wrong singular. After
/// a stem of consonants alone the word is an initialism's plural and loses
/// its `s` (`skus` → `sku`, `cpus` → `cpu`).
pub fn singular(word: &str) -> String {
    let last = word.rsplit('_').next().unwrap_or(word).to_ascii_lowercase();
    let latin = ["os", "us", "is"].iter().any(|ending| {
        last.strip_suffix(ending)
            .is_some_and(|stem| stem.is_empty() || stem.chars().any(|c| "aeiouy".contains(c)))
    });
    if latin {
        return word.to_string();
    }
    if word.len() > 3 {
        if let Some(stem) = word.strip_suffix("ies") {
            return format!("{stem}y");
        }
    }
    if let Some(stem) = word.strip_suffix("ae") {
        return format!("{stem}a");
    }
    for ending in ["sses", "xes", "zes", "ches", "shes"] {
        if word.ends_with(ending) {
            return word[..word.len() - 2].to_string();
        }
    }
    if word.ends_with("ss") {
        return word.to_string();
    }
    match word.strip_suffix('s') {
        Some(stem) if !stem.is_empty() => stem.to_string(),
        _ => word.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn words_split_on_case_and_punctuation() {
        assert_eq!(split_words("userId"), ["user", "id"]);
        assert_eq!(split_words("HTTPServer-name"), ["http", "server", "name"]);
        assert_eq!(split_words("order_ids"), ["order", "ids"]);
        assert_eq!(split_words("sha256"), ["sha256"]);
    }

    #[test]
    fn a_position_takes_the_next_free_name() {
        let names = |xs: &[&str]| xs.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(position_name(&names(&["order_id"])), "position");
        assert_eq!(
            position_name(&names(&["order_id", "position"])),
            "position_2"
        );
        assert_eq!(
            position_name(&names(&["order_id", "Position", "position_2"])),
            "position_3"
        );
    }

    #[test]
    fn a_pointer_is_named_for_its_parent() {
        assert_eq!(pointer_name("orders", "order_id"), "order_id");
        assert_eq!(pointer_name("orders", "id"), "order_id");
        assert_eq!(pointer_name("issues", "number"), "issue_number");
    }

    #[test]
    fn singular_handles_ies_es_s() {
        assert_eq!(singular("dependencies"), "dependency");
        assert_eq!(singular("files"), "file");
        assert_eq!(singular("line_items"), "line_item");
        assert_eq!(singular("addresses"), "address");
        assert_eq!(singular("boxes"), "box");
        assert_eq!(singular("matches"), "match");
        assert_eq!(singular("versioned_formulae"), "versioned_formula");
        assert_eq!(singular("related_skus"), "related_sku");
        assert_eq!(singular("address"), "address");
        assert_eq!(singular("data"), "data");
    }

    #[test]
    fn singular_leaves_latin_and_greek_endings_alone() {
        // Words whose -os, -us or -is is part of the word, not a plural.
        for word in [
            "macos",
            "uses_from_macos",
            "status",
            "address",
            "analysis",
            "census",
            "various",
            "ios",
        ] {
            assert_eq!(singular(word), word, "{word}");
        }
        // Plurals still lose their ending as before.
        assert_eq!(singular("orders"), "order");
        assert_eq!(singular("boxes"), "box");
        assert_eq!(singular("categories"), "category");
        // An ending after a stem with no vowel is a plural of an initialism.
        assert_eq!(singular("related_skus"), "related_sku");
        assert_eq!(singular("cpus"), "cpu");
    }

    // --- Pointers and constants ----------------------------------------------

    #[test]
    fn a_pointer_needs_overlap_agreement_and_for_integers_a_name() {
        let o = overlap("orders", "order_id", 1.0);
        // The fixture's coincidence: quantities 1 to 4 are order ids too.
        assert!(!is_real_pointer("qty", "INTEGER", &o));
        assert!(is_real_pointer("order_id", "INTEGER", &o));
        assert!(is_real_pointer("order_ids", "BIGINT", &o));
        assert!(is_real_pointer("parent_order", "INTEGER", &o));
        // Whole words only, and generic words name nothing.
        assert!(!is_real_pointer("id", "INTEGER", &o));
        assert!(!is_real_pointer("reorder_level", "INTEGER", &o));
        assert!(!is_real_pointer("paid_cents", "INTEGER", &o));
        assert!(!is_real_pointer(
            "width",
            "INTEGER",
            &overlap("shapes", "id", 1.0)
        ));
        // Camel case splits into words.
        assert!(is_real_pointer(
            "userId",
            "INTEGER",
            &overlap("users", "id", 1.0)
        ));
        assert!(is_real_pointer("orderIds", "INTEGER", &o));
        assert!(!is_real_pointer(
            "reorder_level",
            "INTEGER",
            &overlap("orders", "id", 1.0)
        ));
        // Text needs no name.
        let sku = overlap("products", "sku", 0.95);
        assert!(is_real_pointer("anything", "VARCHAR", &sku));
        assert!(!is_real_pointer(
            "anything",
            "VARCHAR",
            &overlap("products", "sku", 0.79)
        ));
        let mut disagree = sku.clone();
        disagree.types_agree = false;
        assert!(!is_real_pointer("sku", "VARCHAR", &disagree));
    }

    #[test]
    fn an_item_named_as_an_added_column_is_renamed() {
        let pointers = vec!["customer_id".to_string()];
        assert_eq!(item_column_for("customer_ids", &pointers), "customer_ids");
        assert_eq!(item_column_for("tags", &pointers), "tag");
        assert_eq!(item_column_for("positions", &[]), "positions");
        // No plural to fall back on: the item takes `_item`.
        assert_eq!(
            renamed_item("position", "position", &[POSITION], &[]).as_deref(),
            Some("position_item")
        );
        assert_eq!(renamed_item("tag", "tags", &[POSITION], &pointers), None);
    }
}
