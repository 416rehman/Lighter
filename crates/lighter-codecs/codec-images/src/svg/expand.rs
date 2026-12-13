//! How large a document becomes when usvg instantiates it: every `<use>` clones its target, every
//! vertex of a shape with markers gets a copy of the marker's content, and every character of text
//! becomes a glyph outline. A file of a few kilobytes can describe billions of nodes, which usvg
//! would build in memory before anything is rendered.

use std::collections::HashMap;

use super::css;
use super::dom::{Element, Node};

/// Most elements rendered after instantiation.
pub(crate) const MAX_ELEMENTS: u64 = 2_000_000;
/// Most attribute and text bytes after instantiation (usvg copies path data for every instance).
/// Above the largest accepted input, so only amplification is refused.
pub(crate) const MAX_BYTES: u64 = 192 * 1024 * 1024;
/// Bytes charged per character of text: each becomes a glyph outline of a few hundred bytes.
const TEXT_WEIGHT: u64 = 256;
/// Vertices of a rect, circle or ellipse once usvg has turned it into a path.
const BASIC_SHAPE_VERTICES: u64 = 10;
/// usvg refuses documents nested deeper than this, `<use>` chains included.
const MAX_NESTING: usize = super::dom::MAX_DEPTH * 2;

const SHAPES: &[&str] = &["path", "line", "polyline", "polygon", "rect", "circle", "ellipse"];
const MARKER_PROPERTIES: [&str; 3] = ["marker-start", "marker-mid", "marker-end"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Expansion {
    pub elements: u64,
    pub bytes: u64,
}

impl Expansion {
    const UNBOUNDED: Expansion = Expansion { elements: u64::MAX, bytes: u64::MAX };

    fn add(self, other: Expansion) -> Expansion {
        Expansion {
            elements: self.elements.saturating_add(other.elements),
            bytes: self.bytes.saturating_add(other.bytes),
        }
    }

    fn times(self, n: u64) -> Expansion {
        Expansion { elements: self.elements.saturating_mul(n), bytes: self.bytes.saturating_mul(n) }
    }

    /// The instantiated size of the document rooted at `root`.
    pub(crate) fn of(root: &Element<'_>) -> Expansion {
        let mut by_id = HashMap::new();
        let mut style_sheets = String::new();
        root.walk(&mut |e| {
            if let Some(id) = e.attr("id") {
                by_id.entry(id).or_insert(e);
            }
            if e.is("style") {
                for child in &e.children {
                    if let Node::Text(t) = child {
                        style_sheets.push_str(t);
                    }
                }
            }
        });
        let mut counter = Counter {
            by_id,
            names: Vec::new(),
            css_markers: Vec::new(),
            memo: HashMap::new(),
            active: Vec::new(),
            marker_memo: HashMap::new(),
            marker_active: Vec::new(),
        };
        // Rules may attach markers to any shape; which ones is not worked out here.
        if style_sheets.to_ascii_lowercase().contains("marker") {
            counter.css_markers = css::value_url_ids(&style_sheets).iter().map(|id| counter.intern(id)).collect();
        }
        counter.count(root, Inherited::default(), 0)
    }

    /// Why a document this large is not rendered, if it is too large.
    pub(crate) fn excess(&self) -> Option<String> {
        if self.elements > MAX_ELEMENTS {
            Some(format!("more than {MAX_ELEMENTS} elements once <use> references and markers are expanded"))
        } else if self.bytes > MAX_BYTES {
            Some(format!("more than {} MiB once <use> references and markers are expanded", MAX_BYTES >> 20))
        } else {
            None
        }
    }
}

/// What an element takes from its ancestors (and from the `<use>` that instantiates it).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
struct Inherited {
    /// Interned ids of the markers in effect for start, mid and end vertices.
    markers: [Option<u32>; 3],
    in_text: bool,
}

struct Counter<'d, 'a> {
    by_id: HashMap<&'d str, &'d Element<'a>>,
    /// Marker ids, interned so that [`Inherited`] stays small and hashable.
    names: Vec<String>,
    css_markers: Vec<u32>,
    memo: HashMap<(*const Element<'a>, Inherited), Expansion>,
    active: Vec<*const Element<'a>>,
    marker_memo: HashMap<u32, Expansion>,
    marker_active: Vec<u32>,
}

impl<'d, 'a> Counter<'d, 'a> {
    fn intern(&mut self, id: &str) -> u32 {
        match self.names.iter().position(|n| n == id) {
            Some(i) => i as u32,
            None => {
                self.names.push(id.to_owned());
                (self.names.len() - 1) as u32
            }
        }
    }

    fn count(&mut self, e: &'d Element<'a>, inherited: Inherited, depth: usize) -> Expansion {
        if depth > MAX_NESTING {
            return Expansion::UNBOUNDED;
        }
        // Only elements with an id can be instantiated more than once (or take part in a cycle),
        // so only those are remembered.
        let key: *const Element<'a> = e;
        let has_id = e.has_attr("id");
        if has_id {
            if let Some(n) = self.memo.get(&(key, inherited)) {
                return *n;
            }
            if self.active.contains(&key) {
                // A reference cycle; renderers skip it.
                return Expansion::default();
            }
            self.active.push(key);
        }
        let own = self.inherit(e, inherited);
        let attr_bytes: usize = e.attrs.iter().map(|a| a.name.len() + a.value.len()).sum();
        let mut n = Expansion { elements: 1, bytes: (e.name.len() + attr_bytes) as u64 };
        for child in &e.children {
            match child {
                Node::Element(c) => n = n.add(self.count(c, own, depth + 1)),
                Node::Text(t) => {
                    let weight = if own.in_text { TEXT_WEIGHT } else { 1 };
                    n.bytes = n.bytes.saturating_add((t.len() as u64).saturating_mul(weight));
                }
                _ => {}
            }
        }
        if e.is("use")
            && let Some(target) = e.href().and_then(|h| h.strip_prefix('#')).and_then(|id| self.by_id.get(id).copied())
        {
            n = n.add(self.count(target, own, depth + 1));
        }
        if e.is_any(SHAPES) && (own.markers.iter().any(Option::is_some) || !self.css_markers.is_empty()) {
            let vertices = vertices(e);
            for (slot, id) in own.markers.iter().enumerate() {
                if let Some(id) = *id {
                    let instances = if slot == 1 { vertices } else { 1 };
                    n = n.add(self.marker(id, depth).times(instances));
                }
            }
            let css = self.css_markers.clone();
            let widest = css.into_iter().map(|id| self.marker(id, depth)).fold(Expansion::default(), |a, b| {
                Expansion { elements: a.elements.max(b.elements), bytes: a.bytes.max(b.bytes) }
            });
            n = n.add(widest.times(vertices.saturating_add(2)));
        }
        if has_id {
            self.active.pop();
            self.memo.insert((key, inherited), n);
        }
        n
    }

    /// One instance of a marker's content.
    fn marker(&mut self, id: u32, depth: usize) -> Expansion {
        if let Some(n) = self.marker_memo.get(&id) {
            return *n;
        }
        let Some(marker) = self.by_id.get(self.names[id as usize].as_str()).copied().filter(|m| m.is("marker")) else {
            return Expansion::default();
        };
        let key: *const Element<'a> = marker;
        if self.marker_active.contains(&id) || self.active.contains(&key) {
            // usvg drops references that lead back to a marker being drawn.
            return Expansion::default();
        }
        self.marker_active.push(id);
        // Marker content inherits from the marker's ancestors, not from the shape it decorates.
        let n = self.count(marker, Inherited::default(), depth + 1);
        self.marker_active.pop();
        self.marker_memo.insert(id, n);
        n
    }

    fn inherit(&mut self, e: &Element<'_>, mut inherited: Inherited) -> Inherited {
        if e.is("text") {
            inherited.in_text = true;
        }
        for (slot, name) in MARKER_PROPERTIES.iter().enumerate() {
            if let Some(v) = e.attr(name) {
                inherited.markers[slot] = self.marker_ref(v);
            }
        }
        if let Some(style) = e.attr("style").filter(|s| s.to_ascii_lowercase().contains("marker"))
            && let Some(declarations) = css::parse_declarations(style)
        {
            for d in declarations {
                let slots = match d.name.as_str() {
                    "marker" => 0..3,
                    "marker-start" => 0..1,
                    "marker-mid" => 1..2,
                    "marker-end" => 2..3,
                    _ => continue,
                };
                let id = self.marker_ref(&d.value);
                for slot in slots {
                    inherited.markers[slot] = id;
                }
            }
        }
        inherited
    }

    fn marker_ref(&mut self, value: &str) -> Option<u32> {
        css::value_url_ids(value).first().map(|id| self.intern(id))
    }
}

/// Vertices of a shape, each of which may get a marker.
fn vertices(e: &Element<'_>) -> u64 {
    match e.name {
        "path" => e.attr("d").map_or(0, |d| {
            svgtypes::PathParser::from(d)
                .map_while(Result::ok)
                // usvg splits an arc into up to four curves.
                .map(|s| if matches!(s, svgtypes::PathSegment::EllipticalArc { .. }) { 4 } else { 1 })
                .sum()
        }),
        "line" => 2,
        "polyline" | "polygon" => e.attr("points").map_or(0, |p| svgtypes::PointsParser::from(p).count() as u64),
        _ => BASIC_SHAPE_VERTICES,
    }
}

#[cfg(test)]
mod tests {
    use super::super::dom;
    use super::*;

    fn of(svg: &str) -> Expansion {
        Expansion::of(&dom::parse(svg).unwrap().root)
    }

    #[test]
    fn use_bombs_are_counted() {
        let mut s = String::from(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink"><g id="a0"><rect width="1" height="1"/></g>"#,
        );
        for i in 1..30 {
            s.push_str(&format!(r##"<g id="a{i}">"##));
            for _ in 0..10 {
                s.push_str(&format!(r##"<use xlink:href="#a{}"/>"##, i - 1));
            }
            s.push_str("</g>");
        }
        s.push_str("</svg>");
        assert!(of(&s).excess().is_some());
        let cyclic = of(r##"<svg xmlns="http://www.w3.org/2000/svg"><g id="a"><use href="#a"/></g></svg>"##);
        assert_eq!(cyclic.elements, 3);
        assert!(cyclic.excess().is_none());
    }

    #[test]
    fn long_use_chains_stop_at_the_nesting_limit() {
        let mut s = String::from(r#"<svg xmlns="http://www.w3.org/2000/svg"><rect id="a0" width="1" height="1"/>"#);
        for i in 1..5000 {
            s.push_str(&format!(r##"<use id="a{i}" href="#a{}"/>"##, i - 1));
        }
        s.push_str("</svg>");
        assert!(of(&s).excess().is_some());
    }

    #[test]
    fn markers_multiply_by_vertices() {
        let points: String = (0..20_000).map(|i| format!("{i} {} ", i % 7)).collect();
        let big_marker: String = (0..200).map(|_| r#"<rect width="1" height="1"/>"#).collect();
        let doc = |use_marker: &str| {
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg"><marker id="m">{big_marker}</marker><polyline points="{points}" {use_marker}/></svg>"#
            )
        };
        assert!(of(&doc(r#"marker-mid="url(#m)""#)).excess().is_some());
        assert!(of(&doc(r#"style="marker: url(#m)""#)).excess().is_some());
        assert!(of(&doc("")).excess().is_none());
        // Inherited from a group.
        let grouped = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg"><marker id="m">{big_marker}</marker><g marker-mid="url(#m)"><polyline points="{points}"/></g></svg>"#
        );
        assert!(of(&grouped).excess().is_some());
        // Set by a style sheet.
        let styled = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg"><style>polyline{{marker-mid:url(#m)}}</style><marker id="m">{big_marker}</marker><polyline points="{points}"/></svg>"#
        );
        assert!(of(&styled).excess().is_some());
    }

    #[test]
    fn self_referencing_markers_are_not_runaway() {
        let doc = of(
            r#"<svg xmlns="http://www.w3.org/2000/svg"><style>path{marker-end:url(#arrow)}</style><marker id="arrow"><path d="M0 0L10 5L0 10z"/></marker><path d="M0 0L100 100"/></svg>"#,
        );
        assert!(doc.elements < 20, "{doc:?}");
    }

    #[test]
    fn text_is_weighted_by_glyphs() {
        let text = "x".repeat(1_000_000);
        let doc = format!(r#"<svg xmlns="http://www.w3.org/2000/svg"><text>{text}</text></svg>"#);
        assert!(of(&doc).excess().is_some());
        let styled = format!(r#"<svg xmlns="http://www.w3.org/2000/svg"><style>/*{text}*/</style></svg>"#);
        assert!(of(&styled).excess().is_none());
    }
}
