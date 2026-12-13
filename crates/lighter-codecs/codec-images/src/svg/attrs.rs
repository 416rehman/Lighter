//! Attribute cleanups that depend on inherited context: `style` to attributes, default and
//! redundant values, colors, empty attributes, stroke/fill settings with nothing to apply to,
//! and `xml:space`.

use super::analyze::Facts;
use super::css::{self, Declaration};
use super::dom::{Element, Ns};
use super::{color, props};

enum Entry {
    Prop(&'static str, String),
    /// Inheritance from above this point is unknown (a `<use>` instantiates the subtree).
    Barrier,
}

enum Inherited<'s> {
    /// Nothing above sets the property: the initial value applies.
    Initial,
    Known(&'s str),
    Unknown,
}

#[derive(Default)]
struct Stack(Vec<Entry>);

impl Stack {
    fn lookup(&self, name: &str, facts: &Facts) -> Inherited<'_> {
        if facts.css.sets(name) || facts.unparsed_style {
            return Inherited::Unknown;
        }
        for entry in self.0.iter().rev() {
            match entry {
                Entry::Barrier => return Inherited::Unknown,
                Entry::Prop(n, v) if *n == name && v.trim() != "inherit" => return Inherited::Known(v),
                Entry::Prop(..) => {}
            }
        }
        Inherited::Initial
    }
}

#[derive(Clone, Copy)]
struct Ctx {
    root: bool,
    template: bool,
    preserve: bool,
}

pub(crate) fn run(root: &mut Element<'_>, facts: &Facts) {
    let mut stack = Stack::default();
    visit(root, facts, &mut stack, Ctx { root: true, template: false, preserve: false });
}

const PAINT_PROPS: &[&str] = &["fill", "stroke", "stop-color", "flood-color", "lighting-color", "color"];
const STROKE_DETAILS: &[&str] = &[
    "stroke-width",
    "stroke-opacity",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-miterlimit",
    "stroke-dasharray",
    "stroke-dashoffset",
];

fn visit(e: &mut Element<'_>, facts: &Facts, stack: &mut Stack, ctx: Ctx) {
    if e.ns != Ns::Svg || e.is_any(&["foreignObject", "script"]) {
        return;
    }
    let template = ctx.template || e.is("symbol") || e.attr("id").is_some_and(|id| facts.use_targets.contains(id));
    let mark = stack.0.len();
    if template && !ctx.template {
        stack.0.push(Entry::Barrier);
    }

    remove_empty(e, facts);
    if !facts.background_image && !facts.css.matches_attribute("enable-background") {
        e.remove_attr("enable-background");
    }
    // Attribute selectors read `style` as written.
    let original_style = e.attr("style").filter(|_| !facts.css.matches_attribute("style")).map(str::to_owned);
    let parsed_style = original_style.as_deref().and_then(css::parse_declarations);

    // The element's own values, style winning over attributes.
    let mut own: Vec<(&'static str, String)> = Vec::new();
    for a in &e.attrs {
        if a.ns == Ns::None
            && let Some(name) = props::presentation_name(a.name)
        {
            own.push((name, a.value.to_string()));
        }
    }
    for d in parsed_style.iter().flatten() {
        if let Some(name) = props::presentation_name(&d.name) {
            own.retain(|(n, _)| *n != name);
            own.push((name, d.value.clone()));
        }
    }
    let own_value = |name: &str| own.iter().find(|(n, _)| *n == name).map(|(_, v)| v.as_str());
    let sets_color = own_value("color").is_some();

    // Stroke and fill detail settings on shapes that draw no stroke or fill.
    let mut useless: Vec<&str> = Vec::new();
    if e.is_any(props::SHAPES) && !facts.has_markers && !template && !facts.has_animation {
        let none = |name: &str| match own_value(name) {
            Some(v) => v.trim() == "none",
            None => match stack.lookup(name, facts) {
                Inherited::Initial => props::property_default(name) == Some("none"),
                Inherited::Known(v) => v.trim() == "none",
                Inherited::Unknown => false,
            },
        };
        if none("stroke") && !facts.css.sets("stroke") {
            useless.extend_from_slice(STROKE_DETAILS);
        }
        if none("fill") && !facts.css.sets("fill") {
            useless.extend_from_slice(&["fill-opacity", "fill-rule"]);
        }
    }

    // A value is redundant when the element would get it anyway: inherited from its parent or
    // the initial value.
    let redundant = |name: &str, value: &str| -> bool {
        if facts.animated_attrs.contains(name) {
            return false;
        }
        if !props::is_inherited(name) {
            return props::property_default(name).is_some_and(|d| props::same_value(name, value, d));
        }
        if sets_color && value.to_ascii_lowercase().contains("currentcolor") {
            return false;
        }
        match stack.lookup(name, facts) {
            Inherited::Initial => props::property_default(name).is_some_and(|d| props::same_value(name, value, d)),
            Inherited::Known(v) => v.trim() == value.trim() || props::same_value(name, value, v.trim()),
            Inherited::Unknown => false,
        }
    };

    let mut style: Option<Vec<Declaration>> = None;
    if let (Some(original), Some(decls)) = (original_style.as_deref(), parsed_style) {
        // Declarations that change nothing go, with any attribute they were overriding.
        let mut dropped: Vec<&'static str> = Vec::new();
        let mut kept = Vec::with_capacity(decls.len());
        for d in decls {
            if d.name == "enable-background" && !facts.background_image {
                continue;
            }
            if let Some(name) = props::presentation_name(&d.name)
                && !facts.css.sets(name)
                && (useless.contains(&name) || redundant(name, &d.value))
            {
                dropped.push(name);
                continue;
            }
            kept.push(d);
        }
        e.attrs.retain(|a| !(a.ns == Ns::None && dropped.contains(&a.name) && !facts.css.matches_attribute(a.name)));
        style = Some(convert_style(e, facts, original, kept));
    }

    let gradient_with_href = e.is_any(&["linearGradient", "radialGradient", "pattern", "filter"]) && e.href().is_some();
    let element_name = e.name;
    e.attrs.retain(|a| {
        if a.ns != Ns::None || facts.animated_attrs.contains(a.name) || facts.css.matches_attribute(a.name) {
            return true;
        }
        let name = a.name;
        let value = a.value.as_ref();
        if useless.contains(&name) {
            return false;
        }
        if props::is_presentation(name) {
            // A declaration in `style` overrides the attribute.
            let overridden = style.as_ref().is_some_and(|d| d.iter().any(|d| d.name == name));
            return !(overridden || redundant(name, value));
        }
        // Attributes a gradient restates override what it inherits through `href`.
        gradient_with_href
            || !props::attribute_default(element_name, name).is_some_and(|d| props::same_value(name, value, d))
    });

    for a in &mut e.attrs {
        if a.ns == Ns::None
            && PAINT_PROPS.contains(&a.name)
            && !facts.css.matches_attribute(a.name)
            && let Some(short) = color::shorten(&a.value)
        {
            a.value = short.into();
        }
    }

    if ctx.root {
        // No renderer reads these on the outermost <svg>.
        for name in ["version", "baseProfile", "x", "y"] {
            if !facts.css.matches_attribute(name) {
                e.remove_attr(name);
            }
        }
    }

    let mut preserve = ctx.preserve;
    if let Some(i) = e.attrs.iter().position(|a| a.ns == Ns::Xml && a.name == "space") {
        let remove = match e.attrs[i].value.trim() {
            "preserve" => {
                preserve = true;
                ctx.preserve || !e.any(&|x| x.is_any(props::TEXT_CONTENT))
            }
            "default" => {
                preserve = false;
                !ctx.preserve
            }
            _ => false,
        };
        if remove {
            e.attrs.remove(i);
        }
    }

    for (name, value) in own {
        if props::is_inherited(name) {
            stack.0.push(Entry::Prop(name, value));
        }
    }
    let child_ctx = Ctx { root: false, template, preserve };
    for child in e.elements_mut() {
        visit(child, facts, stack, child_ctx);
    }
    stack.0.truncate(mark);
}

/// Empty values of presentation attributes, `class`, `style`, `id` and `transform` mean nothing.
fn remove_empty(e: &mut Element<'_>, facts: &Facts) {
    e.attrs.retain(|a| {
        !(a.ns == Ns::None
            && a.value.trim().is_empty()
            && !facts.css.matches_attribute(a.name)
            && (props::is_presentation(a.name) || matches!(a.name, "class" | "style" | "id" | "transform")))
    });
}

/// Values that mean the same as a presentation attribute and as a declaration.
fn attribute_safe(value: &str) -> bool {
    !value.is_empty() && !["\\", "/*", "var(", "env(", "calc(", "attr("].iter().any(|s| value.contains(s))
}

/// Moves `style` declarations into presentation attributes when that is shorter and the cascade
/// stays the same (no stylesheet sets the property, no `!important`), and rewrites what stays
/// minified. Returns the declarations left in `style`.
fn convert_style(e: &mut Element<'_>, facts: &Facts, original: &str, decls: Vec<Declaration>) -> Vec<Declaration> {
    let allow = !facts.has_animation && !facts.css.opaque;
    let mut keep = Vec::new();
    let mut moved: Vec<(&'static str, String)> = Vec::new();
    for d in &decls {
        match props::presentation_name(&d.name) {
            Some(name)
                if allow
                    && !d.important
                    && !facts.css.sets(name)
                    && !facts.css.matches_attribute(name)
                    && attribute_safe(&d.value) =>
            {
                moved.push((name, d.value.clone()));
            }
            _ => keep.push(d.clone()),
        }
    }
    let attr_len = |n: &str, v: &str| n.len() + v.len() + 4;
    let kept_style = css::write_declarations(&keep);
    let all_style = css::write_declarations(&decls);
    let new_len: usize = moved.iter().map(|(n, v)| attr_len(n, v)).sum::<usize>()
        + if keep.is_empty() { 0 } else { attr_len("style", &kept_style) };
    let replaced: usize = moved.iter().filter_map(|(n, _)| e.attr(n).map(|v| attr_len(n, v))).sum();
    let style_len = if decls.is_empty() { 0 } else { attr_len("style", &all_style) };
    if !moved.is_empty() && new_len <= style_len + replaced {
        for (name, value) in moved {
            e.set_attr(name, value);
        }
        if keep.is_empty() {
            e.remove_attr("style");
        } else {
            e.set_attr("style", kept_style);
        }
        return keep;
    }
    if decls.is_empty() {
        e.remove_attr("style");
    } else if all_style.len() < original.len() {
        e.set_attr("style", all_style);
    }
    decls
}
