//! The grouping stage of [`super::propose`]: lists whose lengths agree row
//! for row zip into one table, then sibling lists of one element type and
//! target combine into one.

use std::collections::{BTreeMap, BTreeSet};

use super::{
    added_column, group_word, key_then, last_segment, multiple, position_name, renamed_item,
    single, singular, ExtractKind, Extraction, Scored, Shape, Target, EXTRACT_PARALLEL, KEEP_GUARD,
    POSITION, SOURCE_COLUMN, TUPLE_MAX_LEN,
};
use crate::nested_evidence::NestedColumnEvidence;

/// The guard a list that zips sheds: its values pointing nowhere is no
/// reason to keep it when it is one column of a hidden list of records.
const CODE_BAG: &str = "code_bag";

/// Whether a list can ride in a zipped table: a list of values or records
/// with no guard but [`CODE_BAG`]. A subtype's child list extracts alone,
/// since zipping would lose its filter.
fn rides(s: &Scored) -> bool {
    let subtype = s.candidate.as_ref().map(|c| c.kind) == Some(ExtractKind::SubtypeArray);
    !subtype
        && matches!(s.guard.map(|(name, _)| name), None | Some(CODE_BAG))
        && matches!(
            s.ev.shape,
            Shape::ListScalar | Shape::ListJson | Shape::ListStruct | Shape::ListMap
        )
        && s.ev.lengths.is_some()
}

/// Whether a list makes a table on its own: a list of keys or of records
/// whose lead clears the margin.
fn alone(s: &Scored) -> bool {
    s.extract_leads()
        && matches!(
            s.candidate.as_ref().map(|c| c.kind),
            Some(ExtractKind::ListOfKeys | ExtractKind::ListOfRecords)
        )
}

/// Whether aligned lists with no table of their own hide a list of records:
/// past one element a row at the 95th percentile, and not all tuples of a
/// fixed length up to [`TUPLE_MAX_LEN`].
fn hide_records(members: &[&NestedColumnEvidence]) -> bool {
    let lengths: Vec<_> = members.iter().filter_map(|e| e.lengths.as_ref()).collect();
    let p95 = lengths.iter().map(|l| l.p95).fold(f64::INFINITY, f64::min);
    let tuples = lengths
        .iter()
        .all(|l| l.fixed.is_some_and(|n| n <= TUPLE_MAX_LEN));
    p95 > 1.0 && !tuples
}

/// Score the lists of each parallel group that zips. A group zips when one of
/// its lists makes a table alone, or when [`hide_records`] holds and every
/// list was aligned on enough rows (none has
/// [`few_aligned_rows`](crate::nested_evidence::Lengths::few_aligned_rows)).
/// A list whose lengths agree with a sibling's on too few rows filling both,
/// or whose group does not zip for that reason, says so. Each list of
/// such a group sheds the [`CODE_BAG`] guard and gains [`EXTRACT_PARALLEL`],
/// and [`EXTRACT_MULTIPLE`](super::EXTRACT_MULTIPLE) if it lacks it. A list
/// with no table of its own rides as a plain column.
pub(super) fn align<'a>(scored: &mut [Scored<'a>]) {
    for s in scored.iter_mut() {
        let apart = s.ev.lengths.as_ref().map(|l| l.apart_from.clone());
        if let Some(apart) = apart.filter(|a| !a.is_empty()) {
            s.evidence.push(format!(
                "its lengths agree with {} where both are filled, but too few rows fill both to show they are aligned, so it is judged alone",
                apart.join(", ")
            ));
        }
    }
    let mut groups: BTreeMap<(&str, &[String]), Vec<usize>> = BTreeMap::new();
    for (i, s) in scored.iter().enumerate() {
        let ev: &'a NestedColumnEvidence = s.ev;
        if ev.parallel_group.len() >= 2 && rides(s) {
            groups
                .entry((ev.table.as_str(), ev.parallel_group.as_slice()))
                .or_default()
                .push(i);
        }
    }
    let groups: Vec<Vec<usize>> = groups.into_values().filter(|m| m.len() >= 2).collect();
    for members in groups {
        let anchors: Vec<bool> = members.iter().map(|&i| alone(&scored[i])).collect();
        let evs: Vec<&'a NestedColumnEvidence> = members.iter().map(|&i| scored[i].ev).collect();
        let few = evs
            .iter()
            .filter_map(|e| e.lengths.as_ref()?.few_aligned_rows)
            .min();
        if !anchors.contains(&true) && (few.is_some() || !hide_records(&evs)) {
            if let Some(rows) = few {
                for &i in &members {
                    let s = &mut scored[i];
                    let others: Vec<&str> = evs
                        .iter()
                        .map(|e| e.column_path.as_str())
                        .filter(|p| *p != s.ev.column_path)
                        .collect();
                    s.evidence.push(format!(
                        "its lengths agree with {} on only {rows} rows filling both, which chance could explain, and no list of them makes a table alone, so it is judged alone",
                        others.join(", ")
                    ));
                }
            }
            continue;
        }
        let paths: Vec<&str> = evs.iter().map(|e| e.column_path.as_str()).collect();
        for (&i, anchor) in members.iter().zip(anchors) {
            let s = &mut scored[i];
            let others: Vec<&str> = paths
                .iter()
                .copied()
                .filter(|p| *p != s.ev.column_path)
                .collect();
            if let Some((CODE_BAG, _)) = s.guard {
                s.scores.keep -= KEEP_GUARD;
                s.guard = None;
                s.evidence.push(format!(
                    "it rides with its aligned list {}, so the code-bag guard does not apply",
                    others.join(", ")
                ));
            }
            s.extract(
                EXTRACT_PARALLEL,
                format!(
                    "its lengths agree row for row with {}: one list of records stored column by column",
                    others.join(", ")
                ),
            );
            let lengths = s.ev.lengths.clone().expect("a list that rides has lengths");
            multiple(s, lengths.max, lengths.median);
            if !anchor {
                // It rides as columns, keeping any pointers its fields hold.
                let targets = s
                    .candidate
                    .as_ref()
                    .map(|c| c.targets.clone())
                    .unwrap_or_default();
                s.candidate = Some(single(
                    s.ev,
                    ExtractKind::ZippedArrays,
                    Vec::new(),
                    targets,
                    None,
                ));
            }
        }
    }
}

/// The table several lists of one parent make together.
fn grouped(
    members: &[&Scored],
    kind: ExtractKind,
    parent_key: &[String],
    source_key: &[String],
) -> (Extraction, String) {
    let first = members[0]
        .candidate
        .as_ref()
        .expect("members are candidates");
    let mut paths: Vec<String> = members.iter().map(|m| m.ev.column_path.clone()).collect();
    paths.sort();
    // Lists sharing neither a struct nor a word take the first list's name.
    let plural = group_word(&paths).unwrap_or_else(|| last_segment(&paths[0]).to_string());
    let word = singular(&plural);
    let list = paths.join(", ");
    let candidates: Vec<&Extraction> = members
        .iter()
        .filter_map(|m| m.candidate.as_ref())
        .collect();
    let (key, targets, item_column, source_column, sentence) = if kind == ExtractKind::ZippedArrays
    {
        // Riders make rows distinct, so only the position keys a zipped
        // table; each member's pointers stay pointers.
        let anchors: Vec<&&Extraction> = candidates
            .iter()
            .filter(|c| c.kind != ExtractKind::ZippedArrays)
            .collect();
        let item = match anchors[..] {
            [one] => one.item_column.clone(),
            _ => None,
        };
        let targets: BTreeSet<Target> = candidates
            .iter()
            .flat_map(|c| c.targets.iter().cloned())
            .collect();
        let position = position_name(parent_key);
        let mut sentence = format!("zipped with {list}: their lengths agree row for row");
        if position != POSITION {
            sentence.push_str(&format!(
                "; its positions are named {position}, since the table already adds a column named {POSITION}"
            ));
        }
        (
            key_then(parent_key, &position),
            targets,
            item,
            None,
            sentence,
        )
    } else {
        // An item named as a column the table adds is renamed, as a lone
        // list's is.
        let source = added_column(SOURCE_COLUMN, parent_key);
        let renamed = renamed_item(&word, &plural, &[source.as_str()], parent_key);
        let item = (first.kind == ExtractKind::ListOfKeys)
            .then(|| renamed.clone().unwrap_or_else(|| word.clone()));
        // Each list of keys' items land in the one item column.
        let targets: BTreeSet<Target> = candidates
            .iter()
            .flat_map(|c| {
                c.targets.iter().map(|t| Target {
                    column: item.clone().unwrap_or_else(|| t.column.clone()),
                    ..t.clone()
                })
            })
            .collect();
        // A record's field named as the source column is renamed, so it
        // points at nothing.
        let targets: BTreeSet<Target> = targets
            .into_iter()
            .filter(|t| !t.column.eq_ignore_ascii_case(&source))
            .collect();
        let mut key = key_then(parent_key, &source);
        let position = position_name(parent_key);
        key.push(item.clone().unwrap_or_else(|| position.clone()));
        let mut sentence =
            format!("combined with {list}: one element type and target, {source} naming the list");
        if source != SOURCE_COLUMN {
            sentence.push_str(&format!(
                ", since the table already adds a column named {SOURCE_COLUMN}"
            ));
        }
        if let (Some(i), true) = (&item, renamed.is_some()) {
            sentence.push_str(&format!(
                "; its items are named {i}, since the table already adds a column named {word}"
            ));
        }
        if item.is_none() && position != POSITION {
            sentence.push_str(&format!(
                "; its positions are named {position}, since the table already adds a column named {POSITION}"
            ));
        }
        (key, targets, item, Some(source), sentence)
    };
    let x = Extraction {
        name: format!("{}_{word}", first.parent),
        kind,
        parent: first.parent.clone(),
        paths,
        key,
        parent_key: source_key.to_vec(),
        pointers: Vec::new(),
        targets: targets.into_iter().collect(),
        item_column,
        source_column,
        filter: None,
    };
    (x, sentence)
}

/// Group passing candidates: parallel lists zip, then siblings combine. Returns
/// each grouped row's table and the sentence saying why.
pub(super) fn group(
    scored: &[Scored],
    passing: &BTreeSet<usize>,
    parent_keys: &BTreeMap<&str, Vec<String>>,
    source_keys: &BTreeMap<&str, Vec<String>>,
) -> BTreeMap<usize, (Extraction, String)> {
    let kind = |i: usize| scored[i].candidate.as_ref().map(|c| c.kind);
    let groupable = |i: usize| {
        matches!(
            kind(i),
            Some(ExtractKind::ListOfKeys | ExtractKind::ListOfRecords)
        )
    };
    let mut out = BTreeMap::new();
    let mut zips: BTreeMap<(&str, &[String]), Vec<usize>> = BTreeMap::new();
    for &i in passing {
        let ev = scored[i].ev;
        let zippable = groupable(i) || kind(i) == Some(ExtractKind::ZippedArrays);
        if zippable && ev.parallel_group.len() >= 2 {
            zips.entry((&ev.table, &ev.parallel_group))
                .or_default()
                .push(i);
        }
    }
    for ((table, _), members) in zips.into_iter().filter(|(_, m)| m.len() >= 2) {
        let rows: Vec<&Scored> = members.iter().map(|&i| &scored[i]).collect();
        let x = grouped(
            &rows,
            ExtractKind::ZippedArrays,
            &parent_keys[table],
            &source_keys[table],
        );
        for i in members {
            out.insert(i, x.clone());
        }
    }
    let mut siblings: BTreeMap<(&str, &[String], ExtractKind), Vec<usize>> = BTreeMap::new();
    for i in passing
        .iter()
        .copied()
        .filter(|&i| groupable(i) && !out.contains_key(&i))
    {
        let ev = scored[i].ev;
        if ev.sibling_group.len() >= 2 {
            siblings
                .entry((&ev.table, &ev.sibling_group, kind(i).unwrap()))
                .or_default()
                .push(i);
        }
    }
    for ((table, _, _), members) in siblings.into_iter().filter(|(_, m)| m.len() >= 2) {
        let rows: Vec<&Scored> = members.iter().map(|&i| &scored[i]).collect();
        let x = grouped(
            &rows,
            ExtractKind::CombinedSiblings,
            &parent_keys[table],
            &source_keys[table],
        );
        for i in members {
            out.insert(i, x.clone());
        }
    }
    out
}
