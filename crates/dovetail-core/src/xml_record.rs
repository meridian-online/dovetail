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
    /// One repeating element with fields whose ancestors each appear once
    /// (e.g. `/rss/channel/item`, `/PubmedArticleSet/PubmedArticle`,
    /// `/labels/label`).
    Repeating { path: String, seen: u64 },
    /// The document holds more than one repeating list of records with at
    /// least [`ENVELOPE_MIN_RATIO`] elements (e.g. a Maven `pom.xml` with
    /// dependencies and plugins), so it lands as one row at the root element
    /// rather than picking one list and dropping the rest.
    Crowded { root: String, lists: Vec<String> },
    /// No repeating element with fields was found, so the document lands as
    /// one row at its root element.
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
    let mut stack: Vec<Frame> = Vec::new();
    let mut buf = Vec::with_capacity(4096);

    loop {
        buf.clear();
        if xml.buffer_position() >= soft_bytes && has_repeating_candidate(&nodes) {
            break;
        }
        match xml.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if !open(&mut nodes, &mut stack, &e) {
                    return None;
                }
            }
            Ok(Event::Empty(e)) => {
                if !open(&mut nodes, &mut stack, &e) {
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
            Ok(Event::Eof) => break,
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

    choose(&nodes)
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

fn open(nodes: &mut Vec<Node>, stack: &mut Vec<Frame>, e: &BytesStart<'_>) -> bool {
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
    if let Some(frame) = stack.last_mut() {
        frame.saw_child = true;
    }
    if !nodes[id].has_attr {
        for attr in e.attributes() {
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

fn has_repeating_candidate(nodes: &[Node]) -> bool {
    (1..nodes.len()).any(|i| is_candidate(nodes, i))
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

fn choose(nodes: &[Node]) -> Option<XmlRecordChoice> {
    let root = *nodes[0].order.first()?;
    let root_path = node_path(nodes, root);

    let mut candidates: Vec<usize> = (1..nodes.len())
        .filter(|&i| is_candidate(nodes, i))
        .collect();
    // Most repeated first; ties break by document order (lower node id).
    candidates.sort_by_key(|&i| (std::cmp::Reverse(nodes[i].count), i));

    let crowded_bar = ENVELOPE_MIN_RATIO as u64;
    if candidates.len() > 1 && nodes[candidates[1]].count >= crowded_bar {
        let lists = candidates
            .into_iter()
            .filter(|&i| nodes[i].count >= crowded_bar)
            .map(|i| node_path(nodes, i))
            .collect();
        return Some(XmlRecordChoice::Crowded {
            root: root_path,
            lists,
        });
    }
    if let Some(&best) = candidates.first() {
        return Some(XmlRecordChoice::Repeating {
            path: node_path(nodes, best),
            seen: nodes[best].count,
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
            })
        );
    }

    #[test]
    fn config_with_multiple_long_lists_stays_one_root_row() {
        let mut xml = String::from("<project><name>spark</name><dependencies>");
        for i in 0..25 {
            xml.push_str(&format!("<dependency><id>d{i}</id></dependency>"));
        }
        xml.push_str("</dependencies><plugins>");
        for i in 0..22 {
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
                Some(XmlRecordChoice::Repeating { path, seen })
                    if path == "/labels/label" && *seen >= 10
            ),
            "{choice:?}"
        );

        // A genuinely malformed tag well before the hard cap (even inside
        // BufReader's 64 KiB prefetch window) returns None so webbed reports it.
        let mut broken = String::from("<labels><label id=\"1\"><name>A</wrong></label>");
        for i in 2..40 {
            broken.push_str(&format!("<label id=\"{i}\"><name>Label {i}</name></label>"));
        }
        broken.push_str("</labels>");
        assert_eq!(pick_from_reader(broken.as_bytes(), 700, 600), None);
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
