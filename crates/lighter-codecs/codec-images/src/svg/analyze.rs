//! Document-wide facts the optimizer's safety rules depend on.

use std::collections::{HashMap, HashSet};

use super::css::{self, CssInfo};
use super::dom::{Document, Element, Node, Ns};
use super::props;
use super::transform::Transform;

#[derive(Debug, Default)]
pub(crate) struct Facts {
    pub css: CssInfo,
    /// `<script>` or event handler attributes: anything may be looked up or changed at run time.
    pub has_script: bool,
    /// SMIL animation elements or CSS animations/transitions.
    pub has_animation: bool,
    /// Attribute names targeted by SMIL animations.
    pub animated_attrs: HashSet<String>,
    /// A `<marker>` exists: vertices of paths may carry markers.
    pub has_markers: bool,
    pub has_foreign_object: bool,
    pub has_switch: bool,
    pub has_text: bool,
    pub has_links: bool,
    pub has_conditional: bool,
    pub has_aria: bool,
    pub has_symbol_or_view: bool,
    /// Some `style` attribute could not be parsed; its effect on inheritance is unknown.
    pub unparsed_style: bool,
    /// References to ids, with counts.
    pub refs: HashMap<String, usize>,
    /// Some reference to an id cannot be rewritten or fully understood (XPointer, scripts).
    pub opaque_refs: bool,
    /// Ids that `<use>` elements instantiate: their content inherits from each `<use>`.
    pub use_targets: HashSet<String>,
    /// Largest scale a `<use>` applies to its referenced content.
    pub max_use_scale: f64,
    /// Every id defined in the document.
    pub ids: HashSet<String>,
    /// A filter reads `BackgroundImage`/`BackgroundAlpha` (so `enable-background` matters).
    pub background_image: bool,
}

impl Facts {
    pub(crate) fn collect(doc: &Document<'_>) -> Facts {
        let mut facts = Facts { max_use_scale: 1.0, ..Facts::default() };
        for node in doc.prolog.iter().chain(&doc.epilog) {
            if let Node::Pi { target, .. } = node
                && target.eq_ignore_ascii_case("xml-stylesheet")
            {
                facts.css.opaque = true;
            }
        }
        facts.visit(&doc.root, false);
        if facts.css.animations {
            facts.has_animation = true;
        }
        for id in facts.css.url_refs.clone().into_iter().chain(facts.css.id_selectors.clone()) {
            *facts.refs.entry(id).or_default() += 1;
        }
        facts
    }

    fn visit(&mut self, e: &Element<'_>, in_foreign: bool) {
        if e.ns == Ns::Svg {
            match e.name {
                "script" => self.has_script = true,
                "style" => {
                    let is_css =
                        e.attr("type").is_none_or(|t| t.trim().eq_ignore_ascii_case("text/css") || t.is_empty());
                    if is_css {
                        let text = text_content(e);
                        self.css.add(&text);
                        if text.contains("@import") {
                            self.css.opaque = true;
                        }
                    }
                }
                "marker" => self.has_markers = true,
                "foreignObject" => self.has_foreign_object = true,
                "switch" => self.has_switch = true,
                "text" => self.has_text = true,
                "a" => self.has_links = true,
                "symbol" | "view" => self.has_symbol_or_view = true,
                name if props::ANIMATIONS.contains(&name) => {
                    self.has_animation = true;
                    if let Some(a) = e.attr("attributeName") {
                        let local = a.rsplit(':').next().unwrap_or(a);
                        self.animated_attrs.insert(local.to_owned());
                    }
                    if e.name == "animateTransform" {
                        self.animated_attrs.insert("transform".into());
                    }
                    if e.name == "animateMotion" {
                        self.animated_attrs.insert("transform".into());
                    }
                    for name in ["begin", "end"] {
                        if let Some(v) = e.attr(name) {
                            self.timing_refs(v);
                        }
                    }
                    for name in ["values", "from", "to", "by"] {
                        if let Some(v) = e.attr(name) {
                            for part in v.split(';') {
                                let part = part.trim();
                                if let Some(id) = part.strip_prefix('#') {
                                    self.add_ref(id);
                                }
                                for id in css::value_url_ids(part) {
                                    self.add_ref(&id);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if in_foreign {
            // Markup inside foreign objects (HTML) may point at ids in ways not understood here.
            self.opaque_refs |= e.attrs.iter().any(|a| a.value.contains('#'));
        }
        for attr in &e.attrs {
            let is_href = attr.ns == Ns::XLink && attr.name == "href";
            if attr.ns != Ns::None && !is_href {
                continue;
            }
            let name = attr.name;
            let value = attr.value.as_ref();
            if name == "id" {
                self.ids.insert(value.to_owned());
                continue;
            }
            if props::is_event_attribute(name) && attr.ns == Ns::None {
                self.has_script = true;
            }
            if name == "href" {
                // `#` alone addresses the document itself, not an element.
                if let Some(frag) = value.strip_prefix('#').filter(|f| !f.is_empty()) {
                    if is_plain_id(frag) {
                        self.add_ref(frag);
                        if e.is("use") {
                            self.use_targets.insert(frag.to_owned());
                            let scale =
                                e.attr("transform").and_then(Transform::parse).map_or(1.0, |t| t.matrix().max_scale());
                            if scale.is_finite() {
                                self.max_use_scale = self.max_use_scale.max(scale);
                            }
                        }
                    } else {
                        self.opaque_refs = true;
                    }
                }
                continue;
            }
            if props::ID_LIST_ATTRIBUTES.contains(&name) {
                for id in value.split_ascii_whitespace() {
                    self.add_ref(id);
                }
            }
            if name.starts_with("aria-") || name == "role" {
                self.has_aria = true;
            }
            if props::CONDITIONAL.contains(&name) {
                self.has_conditional = true;
            }
            if (name == "in" || name == "in2") && (value == "BackgroundImage" || value == "BackgroundAlpha") {
                self.background_image = true;
            }
            if name == "style" {
                match css::parse_declarations(value) {
                    Some(decls) => {
                        for d in decls {
                            if d.name.starts_with("animation") || d.name.starts_with("transition") {
                                self.has_animation = true;
                            }
                        }
                    }
                    None => self.unparsed_style = true,
                }
            }
            for id in css::value_url_ids(value) {
                self.add_ref(&id);
            }
        }
        let foreign = in_foreign || e.is("foreignObject");
        for child in e.elements() {
            self.visit(child, foreign);
        }
    }

    fn add_ref(&mut self, id: &str) {
        *self.refs.entry(id.to_owned()).or_default() += 1;
    }

    /// `begin`/`end` values reference other elements as `id.event`, `id.begin`, `id.end` or
    /// `id.repeat(n)`.
    fn timing_refs(&mut self, value: &str) {
        for part in value.split(';') {
            let part = part.trim();
            if let Some((head, _)) = part.split_once('.')
                && !head.is_empty()
                && !head.contains('(')
                && !head.starts_with(|c: char| c.is_ascii_digit() || c == '+' || c == '-')
            {
                // Ids may contain escaped dots (`a\.b`); those cannot be rewritten reliably.
                if head.ends_with('\\') {
                    self.opaque_refs = true;
                } else {
                    self.add_ref(head);
                }
            }
        }
    }

    pub(crate) fn is_referenced(&self, id: &str) -> bool {
        self.refs.contains_key(id)
    }
}

/// True when `s` is a plain id usable as a fragment (no XPointer or escapes).
pub(crate) fn is_plain_id(s: &str) -> bool {
    !s.is_empty() && !s.contains(['(', ')', ' ', '\'', '"', '\\'])
}

/// Concatenated character data of an element (text and CDATA).
pub(crate) fn text_content(e: &Element<'_>) -> String {
    let mut out = String::new();
    for c in &e.children {
        if let Node::Text(t) = c {
            out.push_str(t);
        }
    }
    out
}
