//! The SVGO-style optimizer: structural cleanups on the parsed tree. Attribute rewriting lives in
//! `attrs`, geometry in `geometry`, ids in `ids`.

use std::collections::HashSet;
use std::str::FromStr;

use super::analyze::{Facts, text_content};
use super::dom::{self, Document, Element, Node, Ns};
use super::{attrs, css, geometry, ids, merge, props};

/// What one optimization run may do.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Settings {
    /// Decimal places relative to a 100-unit canvas; `None` keeps every number exact.
    pub precision: Option<u8>,
    /// Geometry simplification tolerance, in units of the local rounding step.
    pub simplify: Option<f64>,
    /// Remove comments, `<metadata>` and editor data.
    pub strip_metadata: bool,
    /// Remove `<title>` and `<desc>`.
    pub strip_title_desc: bool,
    /// Merge sibling paths that cannot touch. Exact, but where shapes come closer than a pixel
    /// their antialiased edges blend differently.
    pub merge_paths: bool,
}

impl Settings {
    pub(crate) const LOSSLESS: Settings =
        Settings { precision: None, simplify: None, strip_metadata: true, strip_title_desc: false, merge_paths: true };
}

/// Optimizes `doc` in place.
pub(crate) fn optimize(doc: &mut Document<'_>, settings: &Settings) {
    if settings.strip_metadata {
        doc.prolog.retain(|n| !is_removable_comment(n));
        doc.epilog.retain(|n| !is_removable_comment(n));
    }
    // Whitespace between top-level nodes never matters.
    doc.prolog.retain(|n| !matches!(n, Node::Text(_)));
    doc.epilog.retain(|n| !matches!(n, Node::Text(_)));

    let source_facts = Facts::collect(doc);
    strip(&mut doc.root, settings, &source_facts);
    remove_whitespace(&mut doc.root);
    styles(&mut doc.root);
    // What is left decides what the remaining passes may do (stripping drops editor-only
    // references and foreign objects).
    let facts = Facts::collect(doc);
    let sprite = is_sprite(&doc.root);

    attrs::run(&mut doc.root, &facts);
    if facts_allow_tree_edits(&facts) {
        remove_hidden(&mut doc.root, &facts);
    }
    if facts_allow_id_edits(&facts) {
        remove_unused_defs(&mut doc.root, &facts, sprite, true);
        ids::remove_unreferenced(&mut doc.root, &facts, sprite);
    }
    if facts_allow_tree_edits(&facts) && !facts.has_animation {
        collapse_groups(&mut doc.root, &facts, true);
    }
    geometry::run(&mut doc.root, &facts, settings);
    if facts_allow_tree_edits(&facts) {
        remove_empty_containers(&mut doc.root, &facts);
        if !facts.has_animation {
            collapse_groups(&mut doc.root, &facts, false);
        }
    }
    if settings.merge_paths {
        merge::run(&mut doc.root, &facts);
    }
    // Animation timing names elements (`begin="id.click"`); keep those names readable as written.
    if facts_allow_id_edits(&facts) && !facts.has_animation {
        ids::shorten(&mut doc.root, &facts, sprite);
    }
    remove_unused_namespaces(&mut doc.root);
}

/// Tree shape may change (elements removed or unwrapped) without changing what CSS matches or
/// what scripts find.
fn facts_allow_tree_edits(facts: &Facts) -> bool {
    !facts.has_script && !facts.css.structure_sensitive()
}

/// Ids may be removed or renamed: every reference is known and rewritable.
fn facts_allow_id_edits(facts: &Facts) -> bool {
    !facts.has_script
        && !facts.opaque_refs
        && !facts.css.opaque
        && !facts.css.dynamic
        // Renaming rewrites ids, hrefs and url() values, which attribute selectors may read.
        && facts.css.attr_selectors.is_empty()
        && !facts.css.escaped_ids
        && !facts.has_foreign_object
}

/// A sprite sheet: nothing is drawn at the top level, everything sits in `<defs>` or `<symbol>`
/// for other documents to reference by id.
pub(crate) fn is_sprite(root: &Element<'_>) -> bool {
    let mut any_template = false;
    for e in root.elements() {
        match e.name {
            "defs" | "symbol" if e.ns == Ns::Svg => any_template = true,
            "style" | "script" | "title" | "desc" | "metadata" if e.ns == Ns::Svg => {}
            _ if e.ns != Ns::Svg => {}
            _ => return false,
        }
    }
    any_template
}

fn is_removable_comment(n: &Node<'_>) -> bool {
    // `<!--! ... -->` marks comments to keep (licenses), as in CSS `/*! */`.
    matches!(n, Node::Comment(c) if !c.starts_with('!'))
}

/// Removes comments, metadata, editor data and, if asked, titles and descriptions.
fn strip(e: &mut Element<'_>, s: &Settings, facts: &Facts) {
    if e.is("foreignObject") {
        return;
    }
    let referenced = |c: &Element<'_>| c.attr("id").is_some_and(|id| facts.is_referenced(id));
    e.children.retain(|n| match n {
        Node::Comment(_) => !(s.strip_metadata && is_removable_comment(n)),
        Node::Element(c) => {
            if s.strip_metadata && c.ns == Ns::Editor {
                return false;
            }
            if referenced(c) {
                return true;
            }
            if s.strip_metadata && c.is("metadata") {
                return false;
            }
            if c.is("title") || c.is("desc") {
                if s.strip_title_desc {
                    return false;
                }
                let text = text_content(c);
                let text = text.trim();
                let generated = c.is("desc") && (text.starts_with("Created with") || text.starts_with("Created using"));
                if s.strip_metadata && (text.is_empty() || generated) {
                    return false;
                }
            }
            // Illustrator stores its private copy of the document in a foreignObject that only
            // Illustrator selects inside a <switch>.
            if s.strip_metadata
                && c.is("foreignObject")
                && c.attr("requiredExtensions").is_some_and(|v| v.contains("ns.adobe.com"))
            {
                return false;
            }
            true
        }
        _ => true,
    });
    if s.strip_metadata {
        // Their namespace declarations go with the last use (content of foreign objects may
        // still use them).
        e.attrs.retain(|a| a.ns != Ns::Editor);
        // A <switch> left with one unconditional child renders exactly that child, like a <g>.
        if e.is("switch") && !facts.css.matches_type("switch") && !facts.css.matches_type("g") {
            let conditional =
                |x: &Element<'_>| x.attrs.iter().any(|a| a.ns == Ns::None && props::CONDITIONAL.contains(&a.name));
            let single = {
                let mut candidates = e.elements().filter(|c| !c.is_any(&["title", "desc"]));
                match (candidates.next(), candidates.next()) {
                    (Some(only), None) => !conditional(only),
                    _ => false,
                }
            };
            if single && !conditional(e) {
                e.name = "g";
            }
        }
    }
    for child in e.elements_mut() {
        strip(child, s, facts);
    }
}

/// Drops whitespace between elements outside text, where it never renders.
fn remove_whitespace(e: &mut Element<'_>) {
    if e.ns != Ns::Svg || e.is_any(props::TEXT_CONTENT) || e.is_any(&["foreignObject", "style", "script"]) {
        return;
    }
    e.children.retain(|n| !matches!(n, Node::Text(t) if dom::is_xml_whitespace(t)));
    for child in e.elements_mut() {
        remove_whitespace(child);
    }
}

/// Minifies `<style>` sheets and drops empty ones.
fn styles(e: &mut Element<'_>) {
    if e.is("foreignObject") {
        return;
    }
    e.children.retain_mut(|n| {
        let Node::Element(c) = n else { return true };
        if !c.is("style") {
            return true;
        }
        let ty = c.attr("type").map(str::trim);
        if !ty.is_none_or(|t| t.is_empty() || t.eq_ignore_ascii_case("text/css")) {
            return true;
        }
        if ty.is_some() {
            c.remove_attr("type");
        }
        let text = text_content(c);
        let minified = css::minify_stylesheet(&text);
        if minified.is_empty() && !c.has_attr("id") {
            return false;
        }
        c.children = vec![Node::Text(minified.into())];
        true
    });
    for child in e.elements_mut() {
        styles(child);
    }
}

/// Elements that draw when not hidden.
const RENDERABLE: &[&str] = &[
    "a",
    "circle",
    "ellipse",
    "foreignObject",
    "g",
    "image",
    "line",
    "path",
    "polygon",
    "polyline",
    "rect",
    "svg",
    "switch",
    "text",
    "use",
];

/// Removes elements that cannot draw anything: `display="none"`, zero-size shapes, shapes
/// without geometry.
fn remove_hidden(e: &mut Element<'_>, facts: &Facts) {
    if facts.has_animation || facts.css.present || e.is("foreignObject") || e.is("switch") {
        return;
    }
    e.children.retain(|n| {
        let Node::Element(c) = n else { return true };
        !(c.ns == Ns::Svg && is_hidden(c) && !has_referenced_id(c, facts))
    });
    for child in e.elements_mut() {
        remove_hidden(child, facts);
    }
}

fn is_hidden(c: &Element<'_>) -> bool {
    let display_none = c.attr("display").is_some_and(|v| v.trim() == "none")
        || c.attr("style")
            .and_then(css::parse_declarations)
            .is_some_and(|d| d.iter().any(|d| d.name == "display" && d.value == "none"));
    if display_none && c.is_any(RENDERABLE) {
        return true;
    }
    let zero =
        |name: &str| c.attr(name).and_then(|v| svgtypes::Length::from_str(v).ok()).is_some_and(|l| l.number == 0.0);
    let blank = |name: &str| c.attr(name).is_none_or(dom::is_xml_whitespace);
    match c.name {
        "rect" => zero("width") || zero("height"),
        "circle" => zero("r"),
        "ellipse" => zero("rx") || zero("ry"),
        "path" => blank("d"),
        "polyline" | "polygon" => blank("points"),
        _ => false,
    }
}

pub(crate) fn has_referenced_id(e: &Element<'_>, facts: &Facts) -> bool {
    e.any(&|x| x.attr("id").is_some_and(|id| facts.is_referenced(id)))
}

/// Removes never-rendered resources (gradients, clip paths, symbols, ...) and `<defs>` content
/// that nothing references.
fn remove_unused_defs(e: &mut Element<'_>, facts: &Facts, sprite: bool, top: bool) {
    if e.is("foreignObject") {
        return;
    }
    let in_defs = e.is("defs");
    let keep_ids = sprite && (top || in_defs);
    e.children.retain(|n| {
        let Node::Element(c) = n else { return true };
        if c.ns != Ns::Svg || c.is_any(&["style", "script"]) || c.any(&|x| x.is_any(&["style", "script"])) {
            return true;
        }
        if keep_ids && c.has_attr("id") {
            return true;
        }
        if c.is_any(&["symbol", "view"]) && c.has_attr("id") {
            return true;
        }
        // Fonts and color profiles are referenced by name, animations act on other elements.
        if c.any(&|x| x.is_any(&["font", "font-face", "color-profile"]) || x.is_any(props::ANIMATIONS)) {
            return true;
        }
        let unrendered = in_defs || c.is_any(props::NEVER_RENDERED);
        !unrendered || has_referenced_id(c, facts)
    });
    for child in e.elements_mut() {
        remove_unused_defs(child, facts, sprite, false);
    }
}

/// Containers that draw nothing without children.
fn remove_empty_containers(e: &mut Element<'_>, facts: &Facts) {
    if e.is("foreignObject") || e.is("switch") {
        return;
    }
    for child in e.elements_mut() {
        remove_empty_containers(child, facts);
    }
    e.children.retain(|n| {
        let Node::Element(c) = n else { return true };
        let empty = c.ns == Ns::Svg
            && c.is_any(&["g", "defs", "a"])
            && !c.children.iter().any(|n| matches!(n, Node::Element(_)))
            && !c.has_significant_text()
            && !c.has_attr("filter")
            && !c.attr("id").is_some_and(|id| facts.is_referenced(id));
        !empty
    });
}

/// Attributes of a group that can move onto its only child.
fn movable_group_attr(a: &dom::Attr<'_>) -> bool {
    a.ns == Ns::None && (a.name == "transform" || props::is_presentation(a.name))
}

const GROUP_EFFECTS: &[&str] = &["opacity", "clip-path", "mask", "filter"];

/// Unwraps attribute-free groups and pushes a group's attributes into its only child.
fn collapse_groups(e: &mut Element<'_>, facts: &Facts, move_attrs: bool) {
    if e.is("foreignObject") || e.is_any(props::TEXT_CONTENT) {
        return;
    }
    for child in e.elements_mut() {
        collapse_groups(child, facts, move_attrs);
    }
    if e.is("switch") || facts.css.matches_type("g") {
        return;
    }
    let in_clip = e.is("clipPath");
    let mut i = 0;
    while i < e.children.len() {
        let unwrap = match &mut e.children[i] {
            // Renderers ignore groups inside clip paths; unwrapping would activate their content.
            Node::Element(g) if g.is("g") && !in_clip => {
                let blocked = g.elements().any(|c| c.is_any(props::ANIMATIONS)) || g.has_significant_text();
                if !blocked && move_attrs && !g.attrs.is_empty() {
                    push_into_only_child(g, facts);
                }
                !blocked && g.attrs.is_empty() && g.ns_decls.is_empty()
            }
            _ => false,
        };
        if unwrap && let Node::Element(g) = e.children.remove(i) {
            let n = g.children.len();
            e.children.splice(i..i, g.children);
            i += n;
            continue;
        }
        i += 1;
    }
}

fn push_into_only_child(g: &mut Element<'_>, facts: &Facts) {
    if !g.attrs.iter().all(movable_group_attr) || !can_push_into_child(g, facts) {
        return;
    }
    let attrs = std::mem::take(&mut g.attrs);
    let Some(child) = g.elements_mut().next() else {
        g.attrs = attrs;
        return;
    };
    for a in attrs {
        if a.name == "transform" {
            let combined = match child.attr("transform") {
                Some(own) => format!("{} {}", a.value, own),
                None => a.value.to_string(),
            };
            child.set_attr("transform", combined);
            continue;
        }
        if !child.has_attr(a.name) {
            child.attrs.push(a);
        }
    }
}

fn can_push_into_child(g: &Element<'_>, facts: &Facts) -> bool {
    let mut kids = g.elements();
    let (Some(child), None) = (kids.next(), kids.next()) else { return false };
    let graphics = ["g", "path", "rect", "circle", "ellipse", "line", "polyline", "polygon", "text", "use", "image"];
    if !child.is_any(&graphics)
        || child.has_attr("style")
        || child.attrs.iter().any(|a| a.ns == Ns::None && a.name == "id")
        || g.attrs.iter().any(|a| facts.css.matches_attribute(a.name))
    {
        return false;
    }
    let effects = g.attrs.iter().any(|a| GROUP_EFFECTS.contains(&a.name));
    if effects && GROUP_EFFECTS.iter().any(|n| child.has_attr(n)) {
        return false;
    }
    // Clip paths, masks and filters are laid out in the user space of the element they are on.
    let spatial = g.attrs.iter().any(|a| matches!(a.name, "clip-path" | "mask" | "filter"));
    if spatial && child.has_attr("transform") {
        return false;
    }
    g.attrs.iter().filter(|a| a.name != "transform").all(|a| {
        let compatible = match child.attr(a.name) {
            Some(v) => v.trim() != "inherit" && props::is_inherited(a.name),
            None => true,
        };
        compatible && !(a.name == "color" && facts.css.sets("color"))
    })
}

/// Drops namespace declarations no element or attribute uses.
fn remove_unused_namespaces(root: &mut Element<'_>) {
    let mut used: HashSet<String> = HashSet::new();
    root.walk(&mut |e| {
        if let Some(p) = e.prefix {
            used.insert(p.to_owned());
        }
        for a in &e.attrs {
            if let Some(p) = a.prefix {
                used.insert(p.to_owned());
            }
            // Animations name attributes by qualified name (`attributeName="xlink:href"`).
            if a.is("attributeName")
                && let Some((p, _)) = a.value.split_once(':')
            {
                used.insert(p.to_owned());
            }
        }
    });
    fn prune(e: &mut Element<'_>, used: &HashSet<String>) {
        e.ns_decls.retain(|d| d.prefix.is_none_or(|p| used.contains(p)));
        for c in e.elements_mut() {
            prune(c, used);
        }
    }
    prune(root, &used);
}
