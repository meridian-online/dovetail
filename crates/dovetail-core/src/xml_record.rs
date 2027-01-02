//! Choosing the repeating row element of an XML file before handing it to
//! DuckDB's `webbed` extension (`read_xml`).
//!
//! `webbed` guesses poorly on envelopes such as RSS (it lands one `<channel>`
//! row unless told the repeating `<item>`) and on configuration files such as
//! Maven `pom.xml` (it mixes 21 distinct child elements of `<project>` into
//! one table unless told `/project`). `webbed` exposes no streaming element
//! inventory, so dovetail scans the tag structure here, bounded in bytes, and
//! passes the chosen element path as `record_element` to `read_xml`.
//!
//! Every row is still read by DuckDB (`read_xml`): this scanner decodes no
//! values or entities and skips non-UTF-8 text bytes cleanly (so Latin-1 files
//! still get their row element chosen).

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;

use crate::unpick_run::ENVELOPE_MIN_RATIO;

/// Soft byte budget for scanning an XML file's element tree. Once at least
/// this many bytes have been read and a repeating candidate has been seen, the
/// scan stops; small and medium files (RSS, sitemaps, configuration files) are
/// read whole.
pub(crate) const XML_SCAN_SOFT_BYTES: u64 = 8 * 1024 * 1024;
/// Hard byte cap so a huge file with a long leading header never scans without
/// bound.
pub(crate) const XML_SCAN_HARD_BYTES: u64 = 32 * 1024 * 1024;

/// Which element path becomes the rows of an XML file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum XmlRecordChoice {
    /// One repeating non-mixed element with fields whose ancestors each appear
    /// once and hold no mixed content (e.g. `/rss/channel/item`,
    /// `/PubmedArticleSet/PubmedArticle`, `/labels/label`). `omitted` lists
    /// any non-`xmlns` attributes on ancestors and direct sibling elements
    /// along the ancestor path seen outside the chosen element (empty for plain
    /// wrappers with no non-`xmlns` attributes). `scan_truncated` is true when
    /// the scan stopped at the byte budget before reaching EOF, so elements
    /// after the scanned prefix may also have been left out.
    Repeating {
        path: String,
        seen: u64,
        omitted: Vec<String>,
        scan_truncated: bool,
    },
    /// The document holds more than one repeating list of records (e.g. a
    /// Maven `pom.xml` with dependencies and plugins, or two attribute-only
    /// lists), so it lands as one row at the root element rather than picking
    /// one list and dropping the rest.
    Crowded { root: String, lists: Vec<String> },
    /// No eligible repeating record element was chosen (no element repeats
    /// with fields, the only repeating elements are short attribute-only tags
    /// beside other content such as `<link/>` in a one-entry feed, or a short
    /// lone structured list sits inside a single record beneath outer metadata
    /// such as two `<author>` children in a one-entry feed), so the document
    /// lands as one row at its root element.
    Root { path: String },
}

impl XmlRecordChoice {
    /// The `record_element` path passed to `read_xml`, using local element
    /// names from the root (e.g. `/rss/channel/item` or `/project`).
    pub(crate) fn path(&self) -> &str {
        match self {
            XmlRecordChoice::Repeating { path, .. } | XmlRecordChoice::Root { path } => path,
            XmlRecordChoice::Crowded { root, .. } => root,
        }
    }
}

#[derive(Default)]
struct Node {
    /// Local element name (namespace prefix stripped), matching `webbed`'s
    /// `ParseRecordPath`.
    local_name: String,
    parent: usize,
    kids: HashMap<Vec<u8>, usize>,
    order: Vec<usize>,
    count: u64,
    has_child_element: bool,
    has_attr: bool,
    /// Non-`xmlns` attribute names seen on this node's first occurrence (used
    /// when this node is a single-occurrence ancestor of the chosen row
    /// element).
    attrs: Vec<String>,
    has_text: bool,
    mixed: bool,
}

struct Frame {
    id: usize,
    saw_child: bool,
    saw_text: bool,
}

/// Scan `path` and choose its `record_element`, or `None` when the file has no
/// readable ASCII/UTF-8 tag tree (UTF-16, empty, or malformed before the byte
/// budget), in which case `read_xml` still runs and decides or reports the
/// parse error itself.
pub(crate) fn pick_record_element(path: &Path) -> Option<XmlRecordChoice> {
    let mut file = File::open(path).ok()?;
    let mut head = [0u8; 4];
    let n = file.read(&mut head).ok()?;
    // UTF-16 BOM: leave the file to libxml2 inside webbed.
    if n >= 2 && (head[..2] == [0xFF, 0xFE] || head[..2] == [0xFE, 0xFF]) {
        return None;
    }
    let file = File::open(path).ok()?;
    pick_from_reader(file, XML_SCAN_SOFT_BYTES, XML_SCAN_HARD_BYTES)
}

fn pick_from_reader<R: Read>(
    reader: R,
    soft_bytes: u64,
    hard_bytes: u64,
) -> Option<XmlRecordChoice> {
    let limited = reader.take(hard_bytes);
    let mut xml = Reader::from_reader(BufReader::with_capacity(64 * 1024, limited));
    xml.config_mut().check_end_names = true;

    let mut nodes = vec![Node::default()];
    let mut repeated_nodes: Vec<usize> = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();
    let mut buf = Vec::with_capacity(4096);
    let mut stopped_early = false;
    // Check for a repeating candidate at `soft_bytes` and then only once per
    // 256 KiB block (and only over nodes whose count has reached 2), so a file
    // with hundreds of thousands of unique data-named tags stays linear in the
    // hard byte cap instead of scanning every node before every event.
    const SOFT_CHECK_STRIDE_BYTES: u64 = 256 * 1024;
    let mut next_soft_check = soft_bytes;

    loop {
        buf.clear();
        let pos = xml.buffer_position();
        if pos >= next_soft_check {
            if has_repeating_candidate(&nodes, &repeated_nodes) {
                stopped_early = true;
                break;
            }
            next_soft_check = pos.saturating_add(SOFT_CHECK_STRIDE_BYTES);
        }
        match xml.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if !open(&mut nodes, &mut repeated_nodes, &mut stack, &e) {
                    return None;
                }
            }
            Ok(Event::Empty(e)) => {
                if !open(&mut nodes, &mut repeated_nodes, &mut stack, &e) {
                    return None;
                }
                close(&mut nodes, &mut stack);
            }
            Ok(Event::End(_)) => {
                close(&mut nodes, &mut stack);
            }
            Ok(Event::Text(t)) => {
                if let Some(frame) = stack.last_mut() {
                    if t.iter().any(|b| !b.is_ascii_whitespace()) {
                        frame.saw_text = true;
                    }
                }
            }
            Ok(Event::CData(c)) => {
                if let Some(frame) = stack.last_mut() {
                    if c.iter().any(|b| !b.is_ascii_whitespace()) {
                        frame.saw_text = true;
                    }
                }
            }
            Ok(Event::GeneralRef(_)) => {
                if let Some(frame) = stack.last_mut() {
                    frame.saw_text = true;
                }
            }
            Ok(Event::Eof) => {
                // If Take hit hard_bytes exactly at a tag boundary, the file
                // may still have trailing content past the cap.
                if xml.get_ref().get_ref().limit() == 0 && xml.buffer_position() >= hard_bytes {
                    stopped_early = true;
                }
                break;
            }
            Ok(_) => {}
            Err(_) => {
                // Stopping cleanly at the hard byte cap may cut a tag in half;
                // BufReader prefetches up to 64 KiB ahead, so check that the
                // parser actually exhausted both the Take limit and BufReader's
                // buffered bytes before treating an error as hard-cap truncation.
                // Any earlier error means malformed XML, which webbed should
                // report itself.
                let reached_cap =
                    xml.get_ref().get_ref().limit() == 0 && xml.get_ref().buffer().is_empty();
                if reached_cap {
                    stopped_early = true;
                    break;
                }
                return None;
            }
        }
    }

    // Close any frames left open at a bounded stop so their child/text flags
    // are recorded on the nodes already seen.
    while !stack.is_empty() {
        close(&mut nodes, &mut stack);
    }

    choose(&nodes, stopped_early)
}

fn local_bytes(raw: &[u8]) -> &[u8] {
    match raw.iter().rposition(|&b| b == b':') {
        Some(pos) => &raw[pos + 1..],
        None => raw,
    }
}

fn is_xmlns(key: &[u8]) -> bool {
    key == b"xmlns" || key.starts_with(b"xmlns:")
}

fn open(
    nodes: &mut Vec<Node>,
    repeated_nodes: &mut Vec<usize>,
    stack: &mut Vec<Frame>,
    e: &BytesStart<'_>,
) -> bool {
    let parent = stack.last().map_or(0, |f| f.id);
    let raw = e.name().into_inner();
    let local = local_bytes(raw);
    if local.is_empty() {
        return false;
    }
    let id = match nodes[parent].kids.get(local).copied() {
        Some(id) => id,
        None => {
            let Ok(name) = std::str::from_utf8(local) else {
                return false;
            };
            let id = nodes.len();
            nodes.push(Node {
                local_name: name.to_string(),
                parent,
                ..Default::default()
            });
            nodes[parent].kids.insert(local.to_vec(), id);
            nodes[parent].order.push(id);
            id
        }
    };
    nodes[id].count += 1;
    if nodes[id].count == 2 {
        repeated_nodes.push(id);
    }
    if let Some(frame) = stack.last_mut() {
        frame.saw_child = true;
    }
    // Disable duplicate-attribute checks (RUSTSEC-2026-0194): this bounded
    // tag-tree scan does not validate XML syntax, which webbed enforces
    // afterwards, and avoids quadratic work on tags with many xmlns:* pairs.
    // On a node's first occurrence we collect its non-`xmlns` attribute names
    // so omitted ancestor attributes (e.g. `<Cube time="..."/>`) are reported;
    // any candidate's ancestors must have `count == 1`, so later occurrences
    // only need to set `has_attr` once.
    if nodes[id].count == 1 {
        const MAX_RECORDED_ATTRS: usize = 64;
        for attr in e.attributes().with_checks(false) {
            let Ok(attr) = attr else {
                return false;
            };
            let key = attr.key.into_inner();
            if !is_xmlns(key) {
                nodes[id].has_attr = true;
                if nodes[id].attrs.len() < MAX_RECORDED_ATTRS {
                    if let Ok(name) = std::str::from_utf8(key) {
                        if !nodes[id].attrs.iter().any(|existing| existing == name) {
                            nodes[id].attrs.push(name.to_string());
                        }
                    }
                }
            }
        }
    } else if !nodes[id].has_attr {
        for attr in e.attributes().with_checks(false) {
            let Ok(attr) = attr else {
                return false;
            };
            if !is_xmlns(attr.key.into_inner()) {
                nodes[id].has_attr = true;
                break;
            }
        }
    }
    stack.push(Frame {
        id,
        saw_child: false,
        saw_text: false,
    });
    true
}

fn close(nodes: &mut [Node], stack: &mut Vec<Frame>) {
    let Some(frame) = stack.pop() else {
        return;
    };
    let node = &mut nodes[frame.id];
    if frame.saw_child {
        node.has_child_element = true;
    }
    if frame.saw_text {
        node.has_text = true;
        if frame.saw_child {
            node.mixed = true;
        }
    }
}

fn is_candidate(nodes: &[Node], i: usize) -> bool {
    let n = &nodes[i];
    if n.count < 2 || !(n.has_child_element || n.has_attr) || n.mixed {
        return false;
    }
    let mut p = n.parent;
    while p != 0 {
        if nodes[p].count != 1 || nodes[p].mixed {
            return false;
        }
        p = nodes[p].parent;
    }
    true
}

fn has_repeating_candidate(nodes: &[Node], repeated_nodes: &[usize]) -> bool {
    repeated_nodes.iter().any(|&i| is_candidate(nodes, i))
}

fn node_path(nodes: &[Node], mut id: usize) -> String {
    let mut parts = Vec::new();
    while id != 0 {
        parts.push(nodes[id].local_name.as_str());
        id = nodes[id].parent;
    }
    parts.reverse();
    format!("/{}", parts.join("/"))
}

/// Non-`xmlns` attributes on ancestors and direct sibling elements along the
/// ancestor chain from root down to `target` that lie outside the chosen
/// `target` path (in document order). Empty for a plain wrapper with no
/// non-`xmlns` attributes such as `<records><record>...</record></records>`.
fn omitted_along_path(nodes: &[Node], target: usize) -> Vec<String> {
    let mut chain = Vec::new();
    let mut cur = target;
    while cur != 0 {
        chain.push(cur);
        cur = nodes[cur].parent;
    }
    chain.reverse();
    let mut omitted = Vec::new();
    for pair in chain.windows(2) {
        let (ancestor, on_path) = (pair[0], pair[1]);
        let ancestor_path = node_path(nodes, ancestor);
        for attr in &nodes[ancestor].attrs {
            omitted.push(format!("{ancestor_path}/@{attr}"));
        }
        for &child in &nodes[ancestor].order {
            if child != on_path {
                omitted.push(node_path(nodes, child));
            }
        }
    }
    omitted
}

/// How many ancestor levels along the chain from root down to `target` have at
/// least one sibling element outside the chosen path. Plain wrappers have 0,
/// a feed/envelope with metadata beside its items has 1, and a repeating child
/// inside a single record inside a feed with metadata has 2 or more.
fn omitted_sibling_levels(nodes: &[Node], target: usize) -> usize {
    let mut chain = Vec::new();
    let mut cur = target;
    while cur != 0 {
        chain.push(cur);
        cur = nodes[cur].parent;
    }
    chain.reverse();
    chain
        .windows(2)
        .filter(|pair| {
            let (ancestor, on_path) = (pair[0], pair[1]);
            nodes[ancestor].order.iter().any(|&child| child != on_path)
        })
        .count()
}

/// Whether `candidate` is an attribute-only repeating element whose parent
/// holds only attribute-only repeating candidates (no sibling metadata,
/// titles, or single structured records beside it). That admits pure record
/// containers such as `<items><item id="1"/><item id="2"/></items>`,
/// `<config><users><user/>...</users><roles><role/>...</roles></config>`,
/// `<config><user/>...<role/>...</config>`, and ECB rate tables
/// (`<Cube time="..."><Cube currency="USD" rate="..."/>...</Cube>`), while
/// rejecting `<link/>` beside `<entry>` in a one-entry feed and
/// `<media:content/>` beside `<title>` inside a single `<item>`.
fn is_standalone_attr_list(nodes: &[Node], candidate: usize) -> bool {
    let parent = nodes[candidate].parent;
    parent != 0
        && !nodes[parent].order.is_empty()
        && nodes[parent]
            .order
            .iter()
            .all(|&c| is_candidate(nodes, c) && !nodes[c].has_child_element)
}

fn choose(nodes: &[Node], scan_truncated: bool) -> Option<XmlRecordChoice> {
    let root = *nodes[0].order.first()?;
    let root_path = node_path(nodes, root);

    // Prefer structured repeating elements (those with child elements) over
    // short attribute-only metadata tags (such as Atom `<link rel=... href=.../>`),
    // while still counting large attribute-only record lists (`>= ENVELOPE_MIN_RATIO`,
    // such as OpenStreetMap `<node id lat lon/>` beside `<way>`) alongside
    // structured lists so they are never dropped silently.
    let structured: Vec<usize> = (1..nodes.len())
        .filter(|&i| is_candidate(nodes, i) && nodes[i].has_child_element)
        .collect();
    let large_attr_lists: Vec<usize> = (1..nodes.len())
        .filter(|&i| {
            is_candidate(nodes, i)
                && !nodes[i].has_child_element
                && nodes[i].count >= ENVELOPE_MIN_RATIO as u64
        })
        .collect();
    let mut candidates = if !structured.is_empty() {
        let mut combined = structured;
        combined.extend(large_attr_lists);
        combined
    } else {
        // When no structured list repeats, collect all standalone
        // attribute-only lists first so multiple such lists (even at different
        // wrapper depths) report Crowded together. When only one exists and it
        // leaves sibling content outside its path (such as a wrapped `<links>`
        // or `<media:group>` beside a single `<entry>` or `<title>`), require
        // at least `ENVELOPE_MIN_RATIO` entries so a short attribute-only list
        // never drops a single record while real rate tables (ECB) still land.
        let standalone: Vec<usize> = (1..nodes.len())
            .filter(|&i| {
                is_candidate(nodes, i)
                    && !nodes[i].has_child_element
                    && is_standalone_attr_list(nodes, i)
            })
            .collect();
        if standalone.len() == 1
            && nodes[standalone[0]].count < ENVELOPE_MIN_RATIO as u64
            && omitted_sibling_levels(nodes, standalone[0]) > 0
        {
            Vec::new()
        } else {
            standalone
        }
    };
    // Most repeated first; ties break by document order (lower node id).
    candidates.sort_by_key(|&i| (std::cmp::Reverse(nodes[i].count), i));

    // Unlike JSON envelopes, `read_xml` has no header struct to carry sibling
    // lists: when two or more repeating lists exist in the winning tier, stay
    // one row at the root rather than dropping the others silently.
    if candidates.len() > 1 {
        let lists = candidates
            .into_iter()
            .map(|i| node_path(nodes, i))
            .collect();
        return Some(XmlRecordChoice::Crowded {
            root: root_path,
            lists,
        });
    }
    if let Some(&best) = candidates.first() {
        // A short lone structured candidate (`< ENVELOPE_MIN_RATIO`) nested
        // below two or more ancestor levels that carry sibling elements is
        // typically a repeating child inside a single record (e.g. two
        // `<author><name/></author>` or structured `<media:content>` elements
        // inside a one-entry feed). Keep the document at its root rather than
        // dropping the single record and flipping table shape when a second
        // record arrives.
        if nodes[best].has_child_element
            && nodes[best].count < ENVELOPE_MIN_RATIO as u64
            && omitted_sibling_levels(nodes, best) >= 2
        {
            return Some(XmlRecordChoice::Root { path: root_path });
        }
        return Some(XmlRecordChoice::Repeating {
            path: node_path(nodes, best),
            seen: nodes[best].count,
            omitted: omitted_along_path(nodes, best),
            scan_truncated,
        });
    }
    Some(XmlRecordChoice::Root { path: root_path })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pick(xml: &[u8]) -> Option<XmlRecordChoice> {
        pick_from_reader(xml, XML_SCAN_SOFT_BYTES, XML_SCAN_HARD_BYTES)
    }

    #[test]
    fn rss_picks_channel_item_and_ignores_scalar_repeats() {
        let rss = br#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:dc="http://purl.org/dc/elements/1.1/">
  <channel>
    <title>Feed</title>
    <language>en</language>
    <language>en-gb</language>
    <language>en-au</language>
    <item><title>One</title><dc:creator>Ada</dc:creator></item>
    <item><title>Two</title><dc:creator>Bob</dc:creator></item>
  </channel>
</rss>"#;
        assert_eq!(
            pick(rss),
            Some(XmlRecordChoice::Repeating {
                path: "/rss/channel/item".into(),
                seen: 2,
                omitted: vec![
                    "/rss/@version".into(),
                    "/rss/channel/title".into(),
                    "/rss/channel/language".into(),
                ],
                scan_truncated: false,
            })
        );
    }

    #[test]
    fn config_with_multiple_lists_stays_one_root_row() {
        // Even a small pom with 12 dependencies and 5 plugins stays one row at
        // `/project` so sibling record lists are never silently dropped.
        let mut xml = String::from("<project><name>demo</name><dependencies>");
        for i in 0..12 {
            xml.push_str(&format!("<dependency><id>d{i}</id></dependency>"));
        }
        xml.push_str("</dependencies><plugins>");
        for i in 0..5 {
            xml.push_str(&format!("<plugin><id>p{i}</id></plugin>"));
        }
        xml.push_str("</plugins></project>");
        assert_eq!(
            pick(xml.as_bytes()),
            Some(XmlRecordChoice::Crowded {
                root: "/project".into(),
                lists: vec![
                    "/project/dependencies/dependency".into(),
                    "/project/plugins/plugin".into(),
                ],
            })
        );
    }

    #[test]
    fn atom_feed_prefers_entries_over_attribute_only_links() {
        let atom = br#"<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Updates</title>
  <link rel="self" href="https://example.com/feed.xml"/>
  <link rel="alternate" href="https://example.com/"/>
  <link rel="hub" href="https://hub.example.com/"/>
  <link rel="next" href="https://example.com/feed?p=2"/>
  <entry><id>1</id><title>First</title></entry>
  <entry><id>2</id><title>Second</title></entry>
  <entry><id>3</id><title>Third</title></entry>
</feed>"#;
        assert_eq!(
            pick(atom),
            Some(XmlRecordChoice::Repeating {
                path: "/feed/entry".into(),
                seen: 3,
                omitted: vec!["/feed/title".into(), "/feed/link".into()],
                scan_truncated: false,
            })
        );

        // When no structured child-element records exist, attribute-only
        // repeating elements still become the rows.
        let attr_only = br#"<items><item id="1" name="a"/><item id="2" name="b"/></items>"#;
        assert_eq!(
            pick(attr_only),
            Some(XmlRecordChoice::Repeating {
                path: "/items/item".into(),
                seen: 2,
                omitted: Vec::new(),
                scan_truncated: false,
            })
        );
    }

    #[test]
    fn attribute_only_multi_list_ecb_and_osm_shapes() {
        // Two attribute-only lists under separate wrappers stay one row as Crowded.
        let two_wrappers = br#"<config>
  <users><user id="1"/><user id="2"/></users>
  <roles><role id="1"/><role id="2"/></roles>
</config>"#;
        assert_eq!(
            pick(two_wrappers),
            Some(XmlRecordChoice::Crowded {
                root: "/config".into(),
                lists: vec!["/config/users/user".into(), "/config/roles/role".into()],
            })
        );

        // Two attribute-only lists directly under one parent also report Crowded.
        let same_parent =
            br#"<config><user id="1"/><user id="2"/><role id="1"/><role id="2"/></config>"#;
        assert_eq!(
            pick(same_parent),
            Some(XmlRecordChoice::Crowded {
                root: "/config".into(),
                lists: vec!["/config/user".into(), "/config/role".into()],
            })
        );

        // ECB daily rates: small structured <Sender> header beside a long
        // (>= ENVELOPE_MIN_RATIO) standalone attribute-only rate table lands
        // the rates and names the omitted header.
        let mut ecb = String::from(
            "<Envelope><subject>Reference rates</subject><Sender><name>European Central Bank</name></Sender><Cube><Cube time=\"2026-12-01\">",
        );
        for i in 0..25 {
            ecb.push_str(&format!("<Cube currency=\"C{i:02}\" rate=\"1.{i:02}\"/>"));
        }
        ecb.push_str("</Cube></Cube></Envelope>");
        assert_eq!(
            pick(ecb.as_bytes()),
            Some(XmlRecordChoice::Repeating {
                path: "/Envelope/Cube/Cube/Cube".into(),
                seen: 25,
                omitted: vec![
                    "/Envelope/subject".into(),
                    "/Envelope/Sender".into(),
                    "/Envelope/Cube/Cube/@time".into(),
                ],
                scan_truncated: false,
            })
        );

        // Non-xmlns attributes on a wrapper ancestor are reported in omitted,
        // while plain wrappers with only xmlns declarations report nothing.
        let dated_rates =
            br#"<rates date="2026-12-01"><rate cur="USD" val="1.1"/><rate cur="GBP" val="0.8"/></rates>"#;
        assert_eq!(
            pick(dated_rates),
            Some(XmlRecordChoice::Repeating {
                path: "/rates/rate".into(),
                seen: 2,
                omitted: vec!["/rates/@date".into()],
                scan_truncated: false,
            })
        );
        let xmlns_rates = br#"<rates xmlns="https://example.com/rates"><rate cur="USD" val="1.1"/><rate cur="GBP" val="0.8"/></rates>"#;
        assert_eq!(
            pick(xmlns_rates),
            Some(XmlRecordChoice::Repeating {
                path: "/rates/rate".into(),
                seen: 2,
                omitted: Vec::new(),
                scan_truncated: false,
            })
        );

        // Two attribute-only lists at different wrapper depths still report Crowded.
        let nested_wrappers = br#"<config>
  <security><users><user id="1"/><user id="2"/></users></security>
  <roles><role id="1"/><role id="2"/></roles>
</config>"#;
        assert_eq!(
            pick(nested_wrappers),
            Some(XmlRecordChoice::Crowded {
                root: "/config".into(),
                lists: vec![
                    "/config/security/users/user".into(),
                    "/config/roles/role".into(),
                ],
            })
        );

        // Wrapped short attribute-only list beside a single structured record
        // (whether sibling or nested inside the single record beside a scalar
        // leaf such as `<title>`): must stay at root rather than dropping it.
        let wrapped_links = br#"<feed>
  <entry><title>T</title><author><name>N</name></author></entry>
  <links><link href="a"/><link href="b"/></links>
</feed>"#;
        assert_eq!(
            pick(wrapped_links),
            Some(XmlRecordChoice::Root {
                path: "/feed".into(),
            })
        );

        let wrapped_media = br#"<rss version="2.0" xmlns:media="http://search.yahoo.com/mrss/">
  <channel>
    <item>
      <title>T</title>
      <media:group>
        <media:content url="1"/>
        <media:content url="2"/>
      </media:group>
    </item>
  </channel>
</rss>"#;
        assert_eq!(
            pick(wrapped_media),
            Some(XmlRecordChoice::Root {
                path: "/rss".into(),
            })
        );

        let nested_links = br#"<feed>
  <entry><title>T</title><links><link href="a"/><link href="b"/></links></entry>
</feed>"#;
        assert_eq!(
            pick(nested_links),
            Some(XmlRecordChoice::Root {
                path: "/feed".into(),
            })
        );

        // OpenStreetMap-like file with a large attribute-only <node/> list
        // alongside structured <way> records stays Crowded at /osm rather than
        // dropping all nodes silently.
        let mut osm = String::from("<osm>");
        for i in 0..25 {
            osm.push_str(&format!("<node id=\"{i}\" lat=\"0\" lon=\"0\"/>"));
        }
        for i in 0..3 {
            osm.push_str(&format!("<way id=\"{i}\"><nd ref=\"1\"/></way>"));
        }
        osm.push_str("</osm>");
        assert_eq!(
            pick(osm.as_bytes()),
            Some(XmlRecordChoice::Crowded {
                root: "/osm".into(),
                lists: vec!["/osm/node".into(), "/osm/way".into()],
            })
        );
    }

    #[test]
    fn single_record_feeds_do_not_pick_attribute_only_links_or_media() {
        // One-item RSS feed with <link> + <atom:link> (merged by local name):
        // must stay at /rss rather than landing /rss/channel/link and dropping <item>.
        let rss_one = br#"<rss version="2.0" xmlns:atom="http://www.w3.org/2005/Atom">
  <channel>
    <title>Solo</title>
    <link>https://example.com/</link>
    <atom:link rel="self" href="https://example.com/rss.xml"/>
    <item><title>Only story</title></item>
  </channel>
</rss>"#;
        assert_eq!(
            pick(rss_one),
            Some(XmlRecordChoice::Root {
                path: "/rss".into(),
            })
        );

        // One-entry Atom feed with two <link/> elements: must stay at /feed.
        let atom_one = br#"<feed xmlns="http://www.w3.org/2005/Atom">
  <link rel="self" href="https://example.com/atom.xml"/>
  <link rel="alternate" href="https://example.com/"/>
  <entry><id>1</id><title>Only entry</title></entry>
</feed>"#;
        assert_eq!(
            pick(atom_one),
            Some(XmlRecordChoice::Root {
                path: "/feed".into(),
            })
        );

        // One-item RSS feed whose sole <item> holds repeated <media:content/>
        // tags beside <title>: must stay at /rss rather than dropping <title>.
        let rss_media = br#"<rss version="2.0" xmlns:media="http://search.yahoo.com/mrss/">
  <channel>
    <item>
      <title>Photo essay</title>
      <media:content url="https://example.com/1.jpg" width="800"/>
      <media:content url="https://example.com/2.jpg" width="800"/>
    </item>
  </channel>
</rss>"#;
        assert_eq!(
            pick(rss_media),
            Some(XmlRecordChoice::Root {
                path: "/rss".into(),
            })
        );

        // One-item RSS feed whose sole <item> holds repeating structured
        // <media:content> elements: must stay at /rss rather than dropping
        // the item's title and flipping table shape once a second item arrives.
        let rss_structured_media =
            br#"<rss version="2.0" xmlns:media="http://search.yahoo.com/mrss/">
  <channel>
    <title>Feed</title>
    <item>
      <title>Photo essay</title>
      <media:content url="https://example.com/1.jpg"><media:title>One</media:title></media:content>
      <media:content url="https://example.com/2.jpg"><media:title>Two</media:title></media:content>
    </item>
  </channel>
</rss>"#;
        assert_eq!(
            pick(rss_structured_media),
            Some(XmlRecordChoice::Root {
                path: "/rss".into(),
            })
        );

        // One-entry Atom feed with two structured <author><name/></author>
        // children: must stay at /feed rather than landing two author rows.
        let atom_two_authors = br#"<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Updates</title>
  <entry>
    <id>1</id>
    <title>Joint post</title>
    <author><name>Ada</name></author>
    <author><name>Bob</name></author>
  </entry>
</feed>"#;
        assert_eq!(
            pick(atom_two_authors),
            Some(XmlRecordChoice::Root {
                path: "/feed".into(),
            })
        );
    }

    #[test]
    fn namespaced_and_nested_same_name_elements_use_local_path() {
        let xml = br#"<atom:feed xmlns:atom="http://www.w3.org/2005/Atom">
  <atom:entry id="1"><atom:title>A</atom:title><atom:sub><atom:entry id="9"/></atom:sub></atom:entry>
  <atom:entry id="2"><atom:title>B</atom:title></atom:entry>
</atom:feed>"#;
        assert_eq!(
            pick(xml),
            Some(XmlRecordChoice::Repeating {
                path: "/feed/entry".into(),
                seen: 2,
                omitted: Vec::new(),
                scan_truncated: false,
            })
        );
    }

    #[test]
    fn mixed_content_paragraphs_are_not_chosen_as_records() {
        let xml = br#"<doc>
  <p>Hello <b>world</b></p>
  <p>More <i>text</i></p>
</doc>"#;
        assert_eq!(
            pick(xml),
            Some(XmlRecordChoice::Root {
                path: "/doc".into(),
            })
        );
    }

    #[test]
    fn attributed_inline_tags_inside_mixed_content_are_not_records() {
        let xml = br#"<doc>
  <p>See <a href="https://example.com/a">A</a> and <a href="https://example.com/b">B</a>.</p>
</doc>"#;
        assert_eq!(
            pick(xml),
            Some(XmlRecordChoice::Root {
                path: "/doc".into(),
            })
        );

        let rss = br#"<rss version="2.0">
  <channel>
    <description>Links: <a href="https://a">a</a>, <a href="https://b">b</a>, <a href="https://c">c</a>, <a href="https://d">d</a>.</description>
    <item><title>One</title></item>
    <item><title>Two</title></item>
  </channel>
</rss>"#;
        assert_eq!(
            pick(rss),
            Some(XmlRecordChoice::Repeating {
                path: "/rss/channel/item".into(),
                seen: 2,
                omitted: vec!["/rss/@version".into(), "/rss/channel/description".into(),],
                scan_truncated: false,
            })
        );
    }

    #[test]
    fn latin1_text_bytes_do_not_stop_row_element_selection() {
        let mut xml = Vec::new();
        xml.extend_from_slice(b"<?xml version=\"1.0\" encoding=\"ISO-8859-1\"?><items>");
        xml.extend_from_slice(b"<item><name>caf\xe9</name></item>");
        xml.extend_from_slice(b"<item><name>na\xefve</name></item>");
        xml.extend_from_slice(b"</items>");
        assert_eq!(
            pick(&xml),
            Some(XmlRecordChoice::Repeating {
                path: "/items/item".into(),
                seen: 2,
                omitted: Vec::new(),
                scan_truncated: false,
            })
        );
    }

    #[test]
    fn bounded_scan_picks_from_prefix_even_when_cut_mid_tag() {
        let mut xml = String::from("<labels>");
        for i in 0..200 {
            xml.push_str(&format!("<label id=\"{i}\"><name>Label {i}</name></label>"));
        }
        xml.push_str("</labels>");
        // Soft cap above hard cap forces scanning all the way into the byte-600
        // mid-tag cut rather than stopping early on the soft cap.
        let choice = pick_from_reader(xml.as_bytes(), 700, 600);
        assert!(
            matches!(
                &choice,
                Some(XmlRecordChoice::Repeating {
                    path,
                    seen,
                    scan_truncated: true,
                    ..
                }) if path == "/labels/label" && *seen >= 10
            ),
            "{choice:?}"
        );

        // Soft cap below hard cap stops early once parsed bytes reach soft_bytes,
        // marking scan_truncated so callers know trailing siblings (such as a
        // `<summary>` after the records) were not scanned.
        let mut with_tail = String::from("<export>");
        for i in 0..40 {
            with_tail.push_str(&format!("<item><name>Item {i}</name></item>"));
        }
        with_tail.push_str("<summary><total>40</total></summary></export>");
        let early = pick_from_reader(with_tail.as_bytes(), 250, 5000);
        assert!(
            matches!(
                &early,
                Some(XmlRecordChoice::Repeating {
                    path,
                    seen,
                    omitted,
                    scan_truncated: true,
                }) if path == "/export/item" && *seen >= 2 && *seen < 20 && omitted.is_empty()
            ),
            "{early:?}"
        );

        // A genuinely malformed tag well before the hard cap (even inside
        // BufReader's 64 KiB prefetch window) returns None so webbed reports it.
        let mut broken = String::from("<labels><label id=\"1\"><name>A</wrong></label>");
        for i in 2..40 {
            broken.push_str(&format!("<label id=\"{i}\"><name>Label {i}</name></label>"));
        }
        broken.push_str("</labels>");
        assert_eq!(pick_from_reader(broken.as_bytes(), 700, 600), None);

        // Many distinct non-repeating tag names past the soft cap finish
        // linearly at the hard cap and return Root without quadratic work.
        let mut unique_tags = String::from("<catalog>");
        for i in 0..500 {
            unique_tags.push_str(&format!("<item_{i}><name>n{i}</name></item_{i}>"));
        }
        unique_tags.push_str("</catalog>");
        assert_eq!(
            pick_from_reader(unique_tags.as_bytes(), 256, 4096),
            Some(XmlRecordChoice::Root {
                path: "/catalog".into(),
            })
        );
    }

    #[test]
    fn single_record_document_stays_at_root() {
        let xml = br#"<config><setting name="a">1</setting></config>"#;
        assert_eq!(
            pick(xml),
            Some(XmlRecordChoice::Root {
                path: "/config".into(),
            })
        );
    }
}
