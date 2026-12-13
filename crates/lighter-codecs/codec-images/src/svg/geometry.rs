//! Geometry: numbers rounded to a precision that follows the local scale, basic shapes turned
//! into shorter paths, transforms simplified or applied to path data, path data optimized.

use std::str::FromStr;

use svgtypes::{Length, LengthListParser, LengthUnit, NumberListParser};

use super::analyze::Facts;
use super::css;
use super::dom::{Element, Ns};
use super::number::{self, Precision, Syntax};
use super::optimize::Settings;
use super::path::{self, Path, PathOptions, Pt, Seg};
use super::transform::{self, Transform, TransformPrecision};

/// How an element is painted, for deciding whether its coordinates can absorb a transform.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Paint {
    None,
    Solid,
    /// Gradients, patterns, context paint or anything not known statically.
    Other,
}

#[derive(Debug, Clone, Copy)]
struct Ctx {
    /// Decimal places needed at scale 1 (may be negative for huge canvases).
    base: i32,
    /// Magnification from this coordinate system to the root's.
    scale: f64,
    fill: Paint,
    stroke: Paint,
    template: bool,
}

impl Ctx {
    fn precision(&self, s: &Settings) -> Precision {
        if s.precision.is_none() {
            return Precision::Exact;
        }
        let extra = if self.scale > 0.0 && self.scale.is_finite() { self.scale.log10().ceil() as i32 } else { 0 };
        Precision::Decimals((self.base.saturating_add(extra)).clamp(0, 12) as u8)
    }
}

/// Decimals needed for `precision` decimals on a 100-unit canvas, on a canvas of size `extent`.
fn canvas_decimals(precision: u8, extent: f64) -> i32 {
    let adjust = if extent > 0.0 && extent.is_finite() { (100.0 / extent).log10().ceil() as i32 } else { 0 };
    i32::from(precision) + adjust.clamp(-12, 12)
}

fn view_box_extent(e: &Element<'_>) -> Option<f64> {
    let vb = svgtypes::ViewBox::from_str(e.attr("viewBox")?).ok()?;
    let extent = vb.w.max(vb.h);
    (extent > 0.0 && extent.is_finite()).then_some(extent)
}

pub(crate) fn run(root: &mut Element<'_>, facts: &Facts, s: &Settings) {
    let p = s.precision.unwrap_or(0);
    let extent = view_box_extent(root).or_else(|| {
        let len = |n: &str| root.attr(n).and_then(|v| Length::from_str(v).ok()).filter(|l| is_user_units(l.unit));
        match (len("width"), len("height")) {
            (Some(w), Some(h)) => Some(w.number.max(h.number)),
            (Some(l), None) | (None, Some(l)) => Some(l.number),
            (None, None) => None,
        }
    });
    let ctx = Ctx {
        base: canvas_decimals(p, extent.unwrap_or(100.0)),
        scale: 1.0,
        fill: Paint::Solid,
        stroke: Paint::None,
        template: false,
    };
    visit(root, facts, s, ctx, true);
}

fn is_user_units(u: LengthUnit) -> bool {
    matches!(u, LengthUnit::None | LengthUnit::Px)
}

/// The element's own value of a property: `style` wins over the attribute.
fn own_property(e: &Element<'_>, name: &str) -> Option<String> {
    if let Some(style) = e.attr("style")
        && let Some(decls) = css::parse_declarations(style)
        && let Some(d) = decls.into_iter().rev().find(|d| d.name == name)
    {
        return Some(d.value);
    }
    e.attr(name).map(str::to_owned)
}

fn paint(own: Option<String>, inherited: Paint, css_sets: bool) -> Paint {
    if css_sets {
        return Paint::Other;
    }
    match own.as_deref().map(str::trim) {
        None | Some("inherit") => inherited,
        Some("none") => Paint::None,
        Some(v) if v.starts_with("url(") || v.starts_with("context-") || v.contains("var(") => Paint::Other,
        Some(_) => Paint::Solid,
    }
}

fn visit(e: &mut Element<'_>, facts: &Facts, s: &Settings, ctx: Ctx, is_root: bool) {
    if e.ns != Ns::Svg || e.is_any(&["foreignObject", "script", "style"]) {
        return;
    }
    let mut ctx = ctx;
    let template_root =
        !ctx.template && (e.is("symbol") || e.attr("id").is_some_and(|id| facts.use_targets.contains(id)));
    if template_root {
        ctx.template = true;
        ctx.scale *= facts.max_use_scale;
        ctx.fill = Paint::Other;
        ctx.stroke = Paint::Other;
    }
    ctx.fill = paint(own_property(e, "fill"), ctx.fill, facts.css.sets("fill"));
    ctx.stroke = paint(own_property(e, "stroke"), ctx.stroke, facts.css.sets("stroke"));
    let parent_p = ctx.precision(s);

    let transform_fixed = facts.animated_attrs.contains("transform") || facts.css.matches_attribute("transform");
    let transform = if transform_fixed { None } else { e.attr("transform").and_then(Transform::parse) };
    let mut local = ctx;
    if let Some(t) = &transform {
        let k = t.matrix().max_scale();
        if k > 0.0 && k.is_finite() {
            local.scale *= k;
        }
    }
    if s.precision.is_some() {
        let p = s.precision.unwrap_or(0);
        if !is_root
            && e.is_any(&["svg", "symbol", "marker", "pattern"])
            && let Some(extent) = view_box_extent(e)
        {
            local.base = canvas_decimals(p, extent);
            local.scale = if local.template { facts.max_use_scale } else { 1.0 };
        }
        let obb = |attr: &str| e.attr(attr).is_some_and(|v| v.trim() == "objectBoundingBox");
        if (e.is("clipPath") && obb("clipPathUnits"))
            || (e.is("mask") && obb("maskContentUnits"))
            || (e.is("pattern") && obb("patternContentUnits") && !e.has_attr("viewBox"))
        {
            local.base = i32::from(p) + 2;
            local.scale = 1.0;
        }
    }
    let local_p = local.precision(s);

    if e.is_any(&["rect", "line", "polyline", "polygon"]) {
        convert_shape(e, facts, local_p);
    }
    let mut transform_done = false;
    if e.is("path") {
        transform_done = optimize_path(e, facts, s, parent_p, local_p, transform.as_ref(), &local);
    }
    if !transform_done && let Some(t) = &transform {
        let text = transform::write(t, &transform_precision(s, parent_p));
        let old = e.attr("transform").unwrap_or_default();
        if text.is_empty() {
            e.remove_attr("transform");
        } else if text.len() < old.len() {
            e.set_attr("transform", text);
        }
    }
    // Paint server transforms are rewritten only exactly: what they scale is not tracked.
    for name in ["gradientTransform", "patternTransform"] {
        if facts.animated_attrs.contains(name) || facts.css.matches_attribute(name) {
            continue;
        }
        let Some(old) = e.attr(name) else { continue };
        let Some(text) = Transform::parse(old).map(|t| transform::write(&t, &TransformPrecision::EXACT)) else {
            continue;
        };
        if text.is_empty() {
            e.remove_attr(name);
        } else if text.len() < old.len() {
            e.set_attr(name, text);
        }
    }
    numbers(e, facts, local_p, is_root);

    for child in e.elements_mut() {
        visit(child, facts, s, local, false);
    }
}

fn transform_precision(s: &Settings, parent: Precision) -> TransformPrecision {
    match (s.precision, parent) {
        (None, _) | (_, Precision::Exact) => TransformPrecision::EXACT,
        (Some(p), Precision::Decimals(d)) => TransformPrecision {
            translate: parent,
            linear_digits: Some((p + 4).clamp(5, 12)),
            angle: Precision::Decimals((d + 2).min(12)),
        },
    }
}

/// Plain numbers (user units), or `None`.
fn user_number(e: &Element<'_>, name: &str, default: Option<f64>) -> Option<f64> {
    match e.attr(name) {
        Some(v) => {
            Length::from_str(v).ok().filter(|l| is_user_units(l.unit)).map(|l| l.number).filter(|n| n.is_finite())
        }
        None => default,
    }
}

/// Replaces `rect`, `line`, `polyline` and `polygon` with an equivalent shorter `path`.
fn convert_shape(e: &mut Element<'_>, facts: &Facts, p: Precision) {
    let geometry: &[&str] = match e.name {
        "rect" => &["x", "y", "width", "height", "rx", "ry"],
        "line" => &["x1", "y1", "x2", "y2"],
        _ => &["points"],
    };
    if facts.has_animation
        || facts.has_script
        || facts.has_markers
        || facts.css.matches_type(e.name)
        || facts.css.matches_type("path")
        || e.has_attr("pathLength")
        || facts.css.matches_attribute("d")
        || geometry.iter().any(|g| facts.css.sets(g) || facts.css.matches_attribute(g))
    {
        return;
    }
    let decimals = |names: &[&str]| names.iter().filter_map(|n| e.attr(n)).map(number::max_decimals).max().unwrap_or(0);
    let path = match e.name {
        "rect" => {
            let rounded =
                ["rx", "ry"].iter().any(|n| e.attr(n).is_some_and(|v| v.trim().parse::<f64>().ok() != Some(0.0)));
            let (Some(x), Some(y), Some(w), Some(h)) = (
                user_number(e, "x", Some(0.0)),
                user_number(e, "y", Some(0.0)),
                user_number(e, "width", None),
                user_number(e, "height", None),
            ) else {
                return;
            };
            if rounded || !(w > 0.0 && h > 0.0) {
                return;
            }
            let segs = vec![
                Seg::Move(Pt::new(x, y)),
                Seg::Line(Pt::new(x + w, y)),
                Seg::Line(Pt::new(x + w, y + h)),
                Seg::Line(Pt::new(x, y + h)),
                Seg::Close,
            ];
            Path { segs, source_decimals: decimals(&["x", "y", "width", "height"]) }
        }
        "line" => {
            let n = |name| user_number(e, name, Some(0.0));
            let (Some(x1), Some(y1), Some(x2), Some(y2)) = (n("x1"), n("y1"), n("x2"), n("y2")) else { return };
            let segs = vec![Seg::Move(Pt::new(x1, y1)), Seg::Line(Pt::new(x2, y2))];
            Path { segs, source_decimals: decimals(&["x1", "y1", "x2", "y2"]) }
        }
        _ => {
            let Some(points) = e.attr("points") else { return };
            let mut nums = Vec::new();
            for n in NumberListParser::from(points) {
                match n {
                    Ok(v) if v.is_finite() => nums.push(v),
                    _ => return,
                }
            }
            if nums.len() % 2 != 0 || nums.len() < 4 {
                return;
            }
            let pts: Vec<(f64, f64)> = nums.chunks_exact(2).map(|c| (c[0], c[1])).collect();
            let mut path = Path::from_points(&pts, e.name == "polygon");
            path.source_decimals = number::max_decimals(points);
            path
        }
    };
    let d = path.write(&PathOptions { precision: p, simplify: None, keep_vertices: true });
    let attr_len = |n: &str, v: &str| n.len() + v.len() + 4;
    let tags = if e.children.is_empty() { 1 } else { 2 };
    let old_len: usize =
        e.name.len() * tags + geometry.iter().filter_map(|n| e.attr(n).map(|v| attr_len(n, v))).sum::<usize>();
    let new_len = "path".len() * tags + attr_len("d", &d);
    if new_len >= old_len {
        return;
    }
    e.attrs.retain(|a| !(a.ns == Ns::None && geometry.contains(&a.name)));
    e.name = "path";
    e.set_attr("d", d);
}

/// Optimizes path data, applying the element's transform to it when that is exact and shorter.
/// Returns true when the transform attribute was handled.
fn optimize_path(
    e: &mut Element<'_>,
    facts: &Facts,
    s: &Settings,
    parent_p: Precision,
    local_p: Precision,
    transform: Option<&Transform>,
    local: &Ctx,
) -> bool {
    if facts.animated_attrs.contains("d") || facts.css.matches_attribute("d") {
        return false;
    }
    let Some(d) = e.attr("d") else { return false };
    let Some(path) = Path::parse(d) else { return false };
    let options = |p: Precision| PathOptions {
        precision: p,
        simplify: s.simplify.map(|k| k * p.unit()).filter(|t| *t > 0.0),
        keep_vertices: facts.has_markers,
    };
    let mut best = path.write(&options(local_p));
    if d.len() < best.len() {
        best = d.to_owned();
    }

    let Some(t) = transform else {
        e.set_attr("d", best);
        return false;
    };
    let m = t.matrix();
    let effects = ["clip-path", "mask", "filter", "vector-effect", "pathLength", "style"];
    let bakeable = !facts.has_animation
        && !facts.has_script
        && !facts.has_markers
        && !facts.css.sets("transform")
        && !effects.iter().any(|n| e.has_attr(n))
        && !e.attr("id").is_some_and(|id| facts.is_referenced(id))
        && local.fill != Paint::Other
        && local.stroke != Paint::Other
        && (local.stroke == Paint::None || m.is_translate())
        && m.is_finite()
        && m.det() != 0.0
        && (s.precision.is_some() || m.is_translate());
    if bakeable {
        let decimals = m.is_translate().then(|| number::max_decimals(e.attr("transform").unwrap_or_default()));
        let mut baked = path.clone();
        baked.transform(&m, decimals);
        let baked_d = baked.write(&options(parent_p));
        let kept_transform = transform::write(t, &transform_precision(s, parent_p));
        let kept_len = best.len() + if kept_transform.is_empty() { 0 } else { kept_transform.len() + 13 };
        if baked_d.len() <= kept_len {
            e.set_attr("d", baked_d);
            e.remove_attr("transform");
            return true;
        }
    }
    e.set_attr("d", best);
    false
}

const OPACITIES: &[&str] = &["opacity", "fill-opacity", "stroke-opacity", "stop-opacity", "flood-opacity"];
const LENGTH_PROPS: &[&str] = &["stroke-width", "stroke-dashoffset", "font-size", "letter-spacing", "word-spacing"];

/// Rounds numeric attributes: geometry and lengths at the local precision, opacities to three
/// decimals, and resources (gradients, filters, images, view boxes) only reformatted exactly.
fn numbers(e: &mut Element<'_>, facts: &Facts, p: Precision, is_root: bool) {
    let geometry: &[&str] = match e.name {
        "rect" => &["x", "y", "width", "height", "rx", "ry"],
        "circle" => &["cx", "cy", "r"],
        "ellipse" => &["cx", "cy", "rx", "ry"],
        "line" => &["x1", "y1", "x2", "y2"],
        "use" => &["x", "y", "width", "height"],
        "svg" if !is_root => &["x", "y", "width", "height"],
        "textPath" => &["startOffset"],
        _ => &[],
    };
    let exact: &[&str] = match e.name {
        "svg" if is_root => &["width", "height"],
        "image" | "foreignObject" | "pattern" | "mask" | "filter" => &["x", "y", "width", "height"],
        "linearGradient" => &["x1", "y1", "x2", "y2"],
        "radialGradient" => &["cx", "cy", "r", "fx", "fy", "fr"],
        "marker" => &["refX", "refY", "markerWidth", "markerHeight"],
        _ => &[],
    };
    let lists: &[&str] = if e.is_any(&["text", "tspan"]) { &["x", "y", "dx", "dy"] } else { &[] };
    let element_is_stop = e.is("stop");
    let opacity_p = match p {
        Precision::Exact => Precision::Exact,
        Precision::Decimals(_) => Precision::Decimals(3),
    };
    for a in &mut e.attrs {
        if a.ns != Ns::None || facts.animated_attrs.contains(a.name) || facts.css.matches_attribute(a.name) {
            continue;
        }
        let name = a.name;
        let value = a.value.as_ref();
        let new = if geometry.contains(&name) {
            length(value, p)
        } else if LENGTH_PROPS.contains(&name) {
            // Stroke widths and font sizes keep three significant digits: their error is
            // relative to themselves, not to the canvas.
            length(value, significant(value, p, 3))
        } else if exact.contains(&name) {
            length(value, Precision::Exact)
        } else if OPACITIES.contains(&name) {
            length(value, opacity_p)
        } else if lists.contains(&name) || name == "stroke-dasharray" {
            length_list(value, p)
        } else if name == "points" && e.ns == Ns::Svg {
            points(value, p)
        } else if name == "viewBox" {
            view_box(value)
        } else if name == "offset" && e.ns == Ns::Svg && element_is_stop {
            offset(value)
        } else {
            None
        };
        if let Some(new) = new
            && new.len() < value.len()
        {
            a.value = new.into();
        }
    }
}

/// `p`, refined so a value keeps at least `digits` significant digits.
fn significant(value: &str, p: Precision, digits: i32) -> Precision {
    let Precision::Decimals(d) = p else { return p };
    let Some(v) = Length::from_str(value.trim()).ok().map(|l| l.number.abs()).filter(|v| *v > 0.0 && v.is_finite())
    else {
        return p;
    };
    let needed = digits - 1 - v.log10().floor() as i32;
    Precision::Decimals(needed.clamp(i32::from(d), 12) as u8)
}

fn format_length(l: Length, p: Precision) -> Option<String> {
    if !l.number.is_finite() {
        return None;
    }
    let mut v = p.round(l.number);
    // Rounding a non-zero size to zero would make it disappear.
    if v == 0.0 && l.number != 0.0 {
        v = l.number;
    }
    let unit = match l.unit {
        LengthUnit::None | LengthUnit::Px => "",
        LengthUnit::Percent => "%",
        other => {
            v = l.number;
            match other {
                LengthUnit::Em => "em",
                LengthUnit::Ex => "ex",
                LengthUnit::In => "in",
                LengthUnit::Cm => "cm",
                LengthUnit::Mm => "mm",
                LengthUnit::Pt => "pt",
                LengthUnit::Pc => "pc",
                _ => return None,
            }
        }
    };
    let mut s = number::format(v, Syntax::Plain);
    s.push_str(unit);
    Some(s)
}

fn length(value: &str, p: Precision) -> Option<String> {
    format_length(Length::from_str(value.trim()).ok()?, p)
}

fn length_list(value: &str, p: Precision) -> Option<String> {
    let trimmed = value.trim();
    if trimmed == "none" {
        return None;
    }
    let mut out = String::new();
    for l in LengthListParser::from(trimmed) {
        let s = format_length(l.ok()?, p)?;
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&s);
    }
    (!out.is_empty()).then_some(out)
}

fn points(value: &str, p: Precision) -> Option<String> {
    let mut nums = Vec::new();
    for n in NumberListParser::from(value) {
        let n = n.ok()?;
        if !n.is_finite() {
            return None;
        }
        nums.push(n);
    }
    Some(path::write_numbers(&nums, p))
}

/// A gradient stop offset, as a fraction when that is shorter than the percentage.
fn offset(value: &str) -> Option<String> {
    let l = Length::from_str(value.trim()).ok()?;
    let exact = format_length(l, Precision::Exact)?;
    if l.unit != LengthUnit::Percent {
        return Some(exact);
    }
    let fraction = number::format(l.number / 100.0, Syntax::Plain);
    // Only when the division is exact in decimal (it is for whole percentages).
    let back = fraction.parse::<f64>().ok()? * 100.0;
    Some(if fraction.len() < exact.len() && back == l.number { fraction } else { exact })
}

fn view_box(value: &str) -> Option<String> {
    let vb = svgtypes::ViewBox::from_str(value).ok()?;
    let mut out = String::new();
    for (i, v) in [vb.x, vb.y, vb.w, vb.h].into_iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(&number::format(v, Syntax::Plain));
    }
    Some(out)
}
