//! Merges runs of sibling paths that differ only in their path data, and cannot touch, into one
//! path: drawing disjoint shapes one after another or as one path paints the same pixels.

use std::str::FromStr;

use svgtypes::{Length, LengthUnit};

use super::analyze::Facts;
use super::css::{self, CssInfo};
use super::dom::{Element, Node, Ns};
use super::number::Precision;
use super::path::{Path, PathOptions};

/// Most paths merged into one: keeps the pairwise overlap test cheap.
const MAX_GROUP: usize = 256;
/// Attributes whose effect depends on the element's own bounding box or that draw per path.
const BOX_DEPENDENT: &[&str] =
    &["clip-path", "mask", "filter", "marker", "marker-start", "marker-mid", "marker-end", "pathLength", "id"];

pub(crate) fn run(root: &mut Element<'_>, facts: &Facts) {
    let css = &facts.css;
    if facts.has_animation
        || facts.has_script
        || facts.has_markers
        || css.opaque
        || css.structure_sensitive()
        || css.sets("d")
        || css.matches_attribute("d")
        || BOX_DEPENDENT.iter().chain(&["vector-effect"]).any(|p| css.sets(p))
        || ["fill", "stroke"].iter().any(|p| css.values.get(*p).is_some_and(|v| v.iter().any(|v| !plain_paint(v))))
    {
        return;
    }
    let Some(stroke) = widest_stroke(root, css) else { return };
    visit(root, stroke, false);
}

/// The widest stroke in the document, as half its width and the largest miter limit; a zero
/// width when nothing is stroked. `None` when a width is not a plain user length.
#[derive(Debug, Clone, Copy)]
struct Stroke {
    half_width: f64,
    miter_limit: f64,
}

impl Stroke {
    /// How far the stroke may reach past `path`'s geometry.
    fn reach(&self, path: &Path) -> f64 {
        if self.half_width == 0.0 { 0.0 } else { self.half_width * path.stroke_factor(self.miter_limit) }
    }
}

fn widest_stroke(root: &Element<'_>, css: &CssInfo) -> Option<Stroke> {
    let mut stroked = false;
    let mut width = 1.0f64;
    let mut miter = 4.0f64;
    let mut ok = true;
    let mut note = |name: &str, value: &str| match name {
        "stroke" => stroked |= value.trim() != "none",
        "stroke-width" => match Length::from_str(value.trim()) {
            Ok(l) if matches!(l.unit, LengthUnit::None | LengthUnit::Px) && l.number.is_finite() => {
                width = width.max(l.number.abs());
            }
            _ => ok = false,
        },
        "stroke-miterlimit" => match value.trim().parse::<f64>() {
            Ok(v) if v.is_finite() => miter = miter.max(v),
            _ => ok = false,
        },
        "vector-effect" if value.trim() != "none" => ok = false,
        _ => {}
    };
    for name in ["stroke", "stroke-width", "stroke-miterlimit", "vector-effect"] {
        for v in css.values.get(name).into_iter().flatten() {
            note(name, v);
        }
    }
    let mut stack = vec![root];
    while let Some(e) = stack.pop() {
        for a in e.attrs.iter().filter(|a| a.ns == Ns::None) {
            if a.name == "style" {
                for d in css::parse_declarations(&a.value).unwrap_or_default() {
                    note(&d.name, &d.value);
                }
            } else {
                note(a.name, &a.value);
            }
        }
        stack.extend(e.elements());
    }
    ok.then_some(Stroke { half_width: if stroked { width / 2.0 } else { 0.0 }, miter_limit: miter })
}

/// A paint that is the same whatever the shape's bounding box: no paint server, no variables.
fn plain_paint(value: &str) -> bool {
    let v = value.to_ascii_lowercase();
    !(v.contains("url(") || v.contains("var(") || v.contains("context-"))
}

/// Whether the element sets a paint that depends on its shape.
fn sets_box_paint(e: &Element<'_>) -> bool {
    e.attrs.iter().any(|a| {
        a.ns == Ns::None
            && match a.name {
                "fill" | "stroke" => !plain_paint(&a.value),
                "style" => !plain_paint(&a.value),
                _ => false,
            }
    })
}

fn visit(e: &mut Element<'_>, stroke: Stroke, box_paint: bool) {
    if e.ns != Ns::Svg || e.is_any(&["foreignObject", "text", "switch", "script", "style"]) {
        return;
    }
    let box_paint = box_paint || sets_box_paint(e);
    if !box_paint {
        merge_children(e, stroke);
    }
    for child in e.elements_mut() {
        visit(child, stroke, box_paint);
    }
}

/// What must be equal for two paths to merge: every attribute but `d`. `None` when the path
/// cannot merge at all.
fn merge_key(n: &Node<'_>) -> Option<Vec<(String, String)>> {
    let Node::Element(e) = n else { return None };
    if !e.is("path") || !e.children.is_empty() || !e.has_attr("d") || sets_box_paint(e) {
        return None;
    }
    let mut key = Vec::with_capacity(e.attrs.len());
    for a in &e.attrs {
        if a.ns != Ns::None || BOX_DEPENDENT.contains(&a.name) {
            return None;
        }
        if a.name == "style" {
            let decls = css::parse_declarations(&a.value)?;
            if decls.iter().any(|d| BOX_DEPENDENT.contains(&d.name.as_str()) || d.name == "vector-effect") {
                return None;
            }
        }
        if a.name != "d" {
            key.push((a.name.to_owned(), a.value.to_string()));
        }
    }
    key.sort();
    Some(key)
}

fn merge_children(e: &mut Element<'_>, stroke: Stroke) {
    let mut i = 0;
    while i < e.children.len() {
        let Some(key) = merge_key(&e.children[i]) else {
            i += 1;
            continue;
        };
        let mut end = i + 1;
        while end < e.children.len() && merge_key(&e.children[end]).as_ref() == Some(&key) {
            end += 1;
        }
        if !merge_run(&mut e.children[i..end], stroke) {
            i = end;
            continue;
        }
        // Paths merged into an earlier one were left without `d`.
        let tail = e.children.split_off(end);
        let mut run = e.children.split_off(i);
        run.retain(|n| matches!(n, Node::Element(p) if p.attr("d").is_some()));
        i += run.len();
        e.children.extend(run);
        e.children.extend(tail);
    }
}

/// Merges groups of consecutive, mutually distant paths of `run` into the first of each group,
/// removing `d` from the others. Returns whether anything merged.
fn merge_run(run: &mut [Node<'_>], stroke: Stroke) -> bool {
    // Each path with the box its paint can cover.
    let parsed: Vec<Option<(Path, [f64; 4])>> = run
        .iter()
        .map(|n| match n {
            Node::Element(p) => p.attr("d").and_then(Path::parse).and_then(|path| {
                let r = stroke.reach(&path);
                path.bounds().map(|b| (path, [b[0] - r, b[1] - r, b[2] + r, b[3] + r]))
            }),
            _ => None,
        })
        .collect();
    let mut merged_any = false;
    let mut start = 0;
    while start < run.len() {
        let mut end = start + 1;
        if parsed[start].is_some() {
            let mut boxes: Vec<[f64; 4]> = parsed[start].iter().map(|(_, b)| *b).collect();
            while end < run.len() && end - start < MAX_GROUP {
                let Some((_, b)) = &parsed[end] else { break };
                if boxes.iter().any(|o| touch(o, b)) {
                    break;
                }
                boxes.push(*b);
                end += 1;
            }
        }
        if end - start > 1 && merge_group(&mut run[start..end], &parsed[start..end]) {
            merged_any = true;
        }
        start = end;
    }
    merged_any
}

fn touch(a: &[f64; 4], b: &[f64; 4]) -> bool {
    a[0] <= b[2] && b[0] <= a[2] && a[1] <= b[3] && b[1] <= a[3]
}

fn merge_group(group: &mut [Node<'_>], parsed: &[Option<(Path, [f64; 4])>]) -> bool {
    let mut path = Path { segs: Vec::new(), source_decimals: 0 };
    let mut old_len = 0;
    for (n, p) in group.iter().zip(parsed) {
        let (Node::Element(e), Some((p, _))) = (n, p) else { return false };
        old_len += e.attr("d").map_or(0, str::len);
        path.segs.extend_from_slice(&p.segs);
        path.source_decimals = path.source_decimals.max(p.source_decimals);
    }
    let d = path.write(&PathOptions { precision: Precision::Exact, simplify: None, keep_vertices: true });
    // Each element saved is at least `<path d=""/>` plus the shared attributes.
    if d.len() >= old_len + (group.len() - 1) * 12 {
        return false;
    }
    for (k, n) in group.iter_mut().enumerate() {
        if let Node::Element(e) = n {
            if k == 0 {
                e.set_attr("d", d.clone());
            } else {
                e.remove_attr("d");
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::super::{analyze::Facts, dom, write};
    use super::*;

    fn merged(src: &str) -> String {
        let mut doc = dom::parse(src).unwrap();
        let facts = Facts::collect(&doc);
        run(&mut doc.root, &facts);
        write::write(&doc, &write::WriteOptions { inject_svg_ns: false })
    }

    #[test]
    fn merges_distant_paths_with_equal_attributes() {
        let out = merged(
            r#"<svg xmlns="http://www.w3.org/2000/svg"><path fill="red" d="M0 0h10v10H0z"/><path fill="red" d="M50 0h10v10H50z"/><path fill="blue" d="M90 0h10v10H90z"/></svg>"#,
        );
        assert_eq!(out.matches("<path").count(), 2, "{out}");
        assert!(out.contains(r#"<path fill="red" d="M0 0H10V10H0zM50 0H60V10H50z"/>"#), "{out}");
    }

    #[test]
    fn keeps_paths_that_may_touch_or_depend_on_their_box() {
        // Overlapping, and within reach of a wide stroke.
        for src in [
            r#"<svg xmlns="http://www.w3.org/2000/svg"><path d="M0 0h10v10H0z"/><path d="M5 5h10v10H5z"/></svg>"#,
            r##"<svg xmlns="http://www.w3.org/2000/svg" stroke="#000" stroke-width="8"><path d="M0 0h10v10H0z"/><path d="M20 0h10v10H20z"/></svg>"##,
            r##"<svg xmlns="http://www.w3.org/2000/svg"><path fill="url(#g)" d="M0 0h10v10H0z"/><path fill="url(#g)" d="M50 0h10v10H50z"/></svg>"##,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><path id="a" d="M0 0h10v10H0z"/><path id="b" d="M50 0h10v10H50z"/></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><switch><path d="M0 0h10v10H0z"/><path d="M50 0h10v10H50z"/></switch></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><style>path:first-child{fill:red}</style><path d="M0 0h1v1H0z"/><path d="M50 0h1v1H50z"/></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><path d="M0 0h1v1H0z" stroke-width="5%"/><path d="M50 0h1v1H50z" stroke-width="5%"/></svg>"#,
        ] {
            let out = merged(src);
            assert_eq!(out.matches("<path").count(), 2, "{out}");
        }
    }
}
