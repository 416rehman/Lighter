//! Facts about SVG attributes and properties the optimizer relies on.

/// Presentation attributes: attributes that are also CSS properties, so `style` declarations can
/// become attributes. `font` and `marker` shorthands are excluded because SVG 2 dropped them as
/// attributes.
pub(crate) const PRESENTATION: &[&str] = &[
    "alignment-baseline",
    "baseline-shift",
    "clip",
    "clip-path",
    "clip-rule",
    "color",
    "color-interpolation",
    "color-interpolation-filters",
    "color-profile",
    "color-rendering",
    "cursor",
    "direction",
    "display",
    "dominant-baseline",
    "enable-background",
    "fill",
    "fill-opacity",
    "fill-rule",
    "filter",
    "flood-color",
    "flood-opacity",
    "font-family",
    "font-size",
    "font-size-adjust",
    "font-stretch",
    "font-style",
    "font-variant",
    "font-weight",
    "glyph-orientation-horizontal",
    "glyph-orientation-vertical",
    "image-rendering",
    "kerning",
    "letter-spacing",
    "lighting-color",
    "marker-end",
    "marker-mid",
    "marker-start",
    "mask",
    "opacity",
    "overflow",
    "paint-order",
    "pointer-events",
    "shape-rendering",
    "stop-color",
    "stop-opacity",
    "stroke",
    "stroke-dasharray",
    "stroke-dashoffset",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-miterlimit",
    "stroke-opacity",
    "stroke-width",
    "text-anchor",
    "text-decoration",
    "text-rendering",
    "unicode-bidi",
    "vector-effect",
    "visibility",
    "word-spacing",
    "writing-mode",
];

pub(crate) fn is_presentation(name: &str) -> bool {
    PRESENTATION.contains(&name)
}

/// The static spelling of a presentation attribute name.
pub(crate) fn presentation_name(name: &str) -> Option<&'static str> {
    PRESENTATION.iter().copied().find(|p| *p == name)
}

/// Inherited properties: removing a value on a child makes it take its parent's.
const INHERITED: &[&str] = &[
    "clip-rule",
    "color",
    "color-interpolation",
    "color-interpolation-filters",
    "color-profile",
    "color-rendering",
    "cursor",
    "direction",
    "dominant-baseline",
    "fill",
    "fill-opacity",
    "fill-rule",
    "font-family",
    "font-size",
    "font-size-adjust",
    "font-stretch",
    "font-style",
    "font-variant",
    "font-weight",
    "glyph-orientation-horizontal",
    "glyph-orientation-vertical",
    "image-rendering",
    "kerning",
    "letter-spacing",
    "marker-end",
    "marker-mid",
    "marker-start",
    "paint-order",
    "pointer-events",
    "shape-rendering",
    "stroke",
    "stroke-dasharray",
    "stroke-dashoffset",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-miterlimit",
    "stroke-opacity",
    "stroke-width",
    "text-anchor",
    "text-rendering",
    "visibility",
    "word-spacing",
    "writing-mode",
];

pub(crate) fn is_inherited(name: &str) -> bool {
    INHERITED.contains(&name)
}

/// Initial values of properties, compared after normalization by [`same_value`].
const PROPERTY_DEFAULTS: &[(&str, &str)] = &[
    ("clip-path", "none"),
    ("clip-rule", "nonzero"),
    ("color-interpolation", "srgb"),
    ("color-interpolation-filters", "linearrgb"),
    ("display", "inline"),
    ("fill", "#000"),
    ("fill-opacity", "1"),
    ("fill-rule", "nonzero"),
    ("filter", "none"),
    ("flood-color", "#000"),
    ("flood-opacity", "1"),
    ("font-stretch", "normal"),
    ("font-style", "normal"),
    ("font-variant", "normal"),
    ("font-weight", "normal"),
    ("image-rendering", "auto"),
    ("isolation", "auto"),
    ("letter-spacing", "normal"),
    ("lighting-color", "#fff"),
    ("marker-end", "none"),
    ("marker-mid", "none"),
    ("marker-start", "none"),
    ("mask", "none"),
    ("mix-blend-mode", "normal"),
    ("opacity", "1"),
    ("paint-order", "normal"),
    ("shape-rendering", "auto"),
    ("stop-color", "#000"),
    ("stop-opacity", "1"),
    ("stroke", "none"),
    ("stroke-dasharray", "none"),
    ("stroke-dashoffset", "0"),
    ("stroke-linecap", "butt"),
    ("stroke-linejoin", "miter"),
    ("stroke-miterlimit", "4"),
    ("stroke-opacity", "1"),
    ("stroke-width", "1"),
    ("text-anchor", "start"),
    ("text-rendering", "auto"),
    ("vector-effect", "none"),
    ("visibility", "visible"),
    ("word-spacing", "normal"),
];

/// Element-specific attribute defaults: (attribute, default, elements).
const ATTRIBUTE_DEFAULTS: &[(&str, &str, &[&str])] = &[
    ("x", "0", &["rect", "image", "use", "foreignObject", "pattern", "text"]),
    ("y", "0", &["rect", "image", "use", "foreignObject", "pattern", "text"]),
    ("cx", "0", &["circle", "ellipse"]),
    ("cy", "0", &["circle", "ellipse"]),
    ("x1", "0", &["line"]),
    ("y1", "0", &["line"]),
    ("x2", "0", &["line"]),
    ("y2", "0", &["line"]),
    ("x1", "0", &["linearGradient"]),
    ("y1", "0", &["linearGradient"]),
    ("y2", "0", &["linearGradient"]),
    ("x2", "100%", &["linearGradient"]),
    ("cx", "50%", &["radialGradient"]),
    ("cy", "50%", &["radialGradient"]),
    ("r", "50%", &["radialGradient"]),
    ("offset", "0", &["stop"]),
    ("gradientUnits", "objectBoundingBox", &["linearGradient", "radialGradient"]),
    ("spreadMethod", "pad", &["linearGradient", "radialGradient"]),
    ("patternUnits", "objectBoundingBox", &["pattern"]),
    ("patternContentUnits", "userSpaceOnUse", &["pattern"]),
    ("clipPathUnits", "userSpaceOnUse", &["clipPath"]),
    ("maskUnits", "objectBoundingBox", &["mask"]),
    ("maskContentUnits", "userSpaceOnUse", &["mask"]),
    ("filterUnits", "objectBoundingBox", &["filter"]),
    ("primitiveUnits", "userSpaceOnUse", &["filter"]),
    ("markerUnits", "strokeWidth", &["marker"]),
    ("refX", "0", &["marker"]),
    ("refY", "0", &["marker"]),
    ("orient", "0", &["marker"]),
    ("preserveAspectRatio", "xMidYMid meet", &["svg", "image", "symbol", "marker", "pattern", "view", "feImage"]),
    ("lengthAdjust", "spacing", &["text", "tspan", "textPath"]),
    ("startOffset", "0", &["textPath"]),
    ("method", "align", &["textPath"]),
    ("spacing", "exact", &["textPath"]),
    ("target", "_self", &["a"]),
    ("operator", "over", &["feComposite"]),
    ("mode", "normal", &["feBlend"]),
    ("type", "matrix", &["feColorMatrix"]),
    ("stitchTiles", "noStitch", &["feTurbulence"]),
    ("type", "turbulence", &["feTurbulence"]),
    ("numOctaves", "1", &["feTurbulence"]),
    ("seed", "0", &["feTurbulence"]),
    ("dx", "2", &["feDropShadow"]),
    ("dy", "2", &["feDropShadow"]),
    ("stdDeviation", "2", &["feDropShadow"]),
    ("k1", "0", &["feComposite"]),
    ("k2", "0", &["feComposite"]),
    ("k3", "0", &["feComposite"]),
    ("k4", "0", &["feComposite"]),
    ("scale", "0", &["feDisplacementMap"]),
    ("xChannelSelector", "A", &["feDisplacementMap"]),
    ("yChannelSelector", "A", &["feDisplacementMap"]),
    ("edgeMode", "duplicate", &["feConvolveMatrix"]),
    ("bias", "0", &["feConvolveMatrix"]),
    ("preserveAlpha", "false", &["feConvolveMatrix"]),
    ("surfaceScale", "1", &["feDiffuseLighting", "feSpecularLighting"]),
    ("diffuseConstant", "1", &["feDiffuseLighting"]),
    ("specularConstant", "1", &["feSpecularLighting"]),
    ("specularExponent", "1", &["feSpecularLighting"]),
    ("azimuth", "0", &["feDistantLight"]),
    ("elevation", "0", &["feDistantLight"]),
    ("x", "0", &["fePointLight", "feSpotLight"]),
    ("y", "0", &["fePointLight", "feSpotLight"]),
    ("z", "0", &["fePointLight", "feSpotLight"]),
    ("pointsAtX", "0", &["feSpotLight"]),
    ("pointsAtY", "0", &["feSpotLight"]),
    ("pointsAtZ", "0", &["feSpotLight"]),
    ("specularExponent", "1", &["feSpotLight"]),
    ("radius", "0", &["feMorphology"]),
    ("operator", "erode", &["feMorphology"]),
];

/// Default of a property, if it has one the optimizer knows.
pub(crate) fn property_default(name: &str) -> Option<&'static str> {
    PROPERTY_DEFAULTS.iter().find(|(n, _)| *n == name).map(|(_, v)| *v)
}

/// Default of a non-property attribute on `element`.
pub(crate) fn attribute_default(element: &str, name: &str) -> Option<&'static str> {
    ATTRIBUTE_DEFAULTS.iter().find(|(n, _, els)| *n == name && els.contains(&element)).map(|(_, v, _)| *v)
}

/// True when `value` equals the default `default`, comparing numbers numerically, colors by
/// their RGB value, and keywords case-insensitively (only where CSS treats them so).
pub(crate) fn same_value(name: &str, value: &str, default: &str) -> bool {
    let value = value.trim();
    if value == default {
        return true;
    }
    if matches!(name, "fill" | "stroke" | "stop-color" | "flood-color" | "lighting-color") {
        return super::color::parse_exact(default).is_some_and(|rgb| super::color::same_color(value, rgb));
    }
    if let (Ok(a), Ok(b)) = (value.parse::<f64>(), default.parse::<f64>()) {
        return a == b;
    }
    if let (Some(a), Some(b)) = (value.strip_suffix('%'), default.strip_suffix('%'))
        && let (Ok(a), Ok(b)) = (a.parse::<f64>(), b.parse::<f64>())
    {
        return a == b;
    }
    if name == "font-weight" && value == "400" {
        return default == "normal";
    }
    if matches!(name, "preserveAspectRatio") {
        return value.split_ascii_whitespace().eq(default.split_ascii_whitespace());
    }
    // Keyword properties are ASCII case-insensitive in CSS; attributes like `gradientUnits` are not.
    is_presentation(name) && value.eq_ignore_ascii_case(default)
}

/// Shape elements: drawable leaves that take fill and stroke.
pub(crate) const SHAPES: &[&str] = &["path", "rect", "circle", "ellipse", "line", "polyline", "polygon"];

/// Elements whose content is never rendered directly, only through references.
pub(crate) const NEVER_RENDERED: &[&str] =
    &["clipPath", "filter", "linearGradient", "marker", "mask", "pattern", "radialGradient", "symbol"];

/// SMIL animation elements.
pub(crate) const ANIMATIONS: &[&str] =
    &["animate", "animateColor", "animateMotion", "animateTransform", "set", "discard"];

/// Text content elements, where whitespace in character data is significant.
pub(crate) const TEXT_CONTENT: &[&str] = &["text", "tspan", "textPath", "tref", "altGlyph", "title", "desc"];

/// Conditional processing attributes; an element with them may not render.
pub(crate) const CONDITIONAL: &[&str] = &["requiredFeatures", "requiredExtensions", "systemLanguage"];

/// Attributes holding lists of element ids.
pub(crate) const ID_LIST_ATTRIBUTES: &[&str] = &[
    "aria-activedescendant",
    "aria-controls",
    "aria-describedby",
    "aria-details",
    "aria-errormessage",
    "aria-flowto",
    "aria-labelledby",
    "aria-owns",
];

/// Event handler attributes (`onclick`, `onload`, ...): scripts.
pub(crate) fn is_event_attribute(name: &str) -> bool {
    name.len() > 3 && name.starts_with("on") && name[2..].bytes().all(|b| b.is_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults() {
        assert!(same_value("fill", "black", property_default("fill").unwrap()));
        assert!(same_value("fill", "#000000", "#000"));
        assert!(!same_value("fill", "#000001", "#000"));
        assert!(same_value("stroke-width", "1.0", "1"));
        assert!(same_value("x2", "100.0%", "100%"));
        assert!(same_value("stroke-linecap", "BUTT", "butt"));
        assert!(!same_value("gradientUnits", "objectboundingbox", "objectBoundingBox"));
        assert_eq!(attribute_default("rect", "x"), Some("0"));
        assert_eq!(attribute_default("tspan", "x"), None);
        assert!(is_event_attribute("onclick"));
        assert!(!is_event_attribute("on"));
        assert!(!is_event_attribute("offset"));
    }
}
