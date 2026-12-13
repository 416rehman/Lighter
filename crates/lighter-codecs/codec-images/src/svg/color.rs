//! Shortest equivalent spelling of opaque sRGB colors (`#ff0000` → `red`, `white` → `#fff`).

/// CSS named colors (CSS Color 4) with their sRGB values.
const NAMED: &[(&str, [u8; 3])] = &[
    ("aliceblue", [240, 248, 255]),
    ("antiquewhite", [250, 235, 215]),
    ("aqua", [0, 255, 255]),
    ("aquamarine", [127, 255, 212]),
    ("azure", [240, 255, 255]),
    ("beige", [245, 245, 220]),
    ("bisque", [255, 228, 196]),
    ("black", [0, 0, 0]),
    ("blanchedalmond", [255, 235, 205]),
    ("blue", [0, 0, 255]),
    ("blueviolet", [138, 43, 226]),
    ("brown", [165, 42, 42]),
    ("burlywood", [222, 184, 135]),
    ("cadetblue", [95, 158, 160]),
    ("chartreuse", [127, 255, 0]),
    ("chocolate", [210, 105, 30]),
    ("coral", [255, 127, 80]),
    ("cornflowerblue", [100, 149, 237]),
    ("cornsilk", [255, 248, 220]),
    ("crimson", [220, 20, 60]),
    ("cyan", [0, 255, 255]),
    ("darkblue", [0, 0, 139]),
    ("darkcyan", [0, 139, 139]),
    ("darkgoldenrod", [184, 134, 11]),
    ("darkgray", [169, 169, 169]),
    ("darkgreen", [0, 100, 0]),
    ("darkgrey", [169, 169, 169]),
    ("darkkhaki", [189, 183, 107]),
    ("darkmagenta", [139, 0, 139]),
    ("darkolivegreen", [85, 107, 47]),
    ("darkorange", [255, 140, 0]),
    ("darkorchid", [153, 50, 204]),
    ("darkred", [139, 0, 0]),
    ("darksalmon", [233, 150, 122]),
    ("darkseagreen", [143, 188, 143]),
    ("darkslateblue", [72, 61, 139]),
    ("darkslategray", [47, 79, 79]),
    ("darkslategrey", [47, 79, 79]),
    ("darkturquoise", [0, 206, 209]),
    ("darkviolet", [148, 0, 211]),
    ("deeppink", [255, 20, 147]),
    ("deepskyblue", [0, 191, 255]),
    ("dimgray", [105, 105, 105]),
    ("dimgrey", [105, 105, 105]),
    ("dodgerblue", [30, 144, 255]),
    ("firebrick", [178, 34, 34]),
    ("floralwhite", [255, 250, 240]),
    ("forestgreen", [34, 139, 34]),
    ("fuchsia", [255, 0, 255]),
    ("gainsboro", [220, 220, 220]),
    ("ghostwhite", [248, 248, 255]),
    ("gold", [255, 215, 0]),
    ("goldenrod", [218, 165, 32]),
    ("gray", [128, 128, 128]),
    ("grey", [128, 128, 128]),
    ("green", [0, 128, 0]),
    ("greenyellow", [173, 255, 47]),
    ("honeydew", [240, 255, 240]),
    ("hotpink", [255, 105, 180]),
    ("indianred", [205, 92, 92]),
    ("indigo", [75, 0, 130]),
    ("ivory", [255, 255, 240]),
    ("khaki", [240, 230, 140]),
    ("lavender", [230, 230, 250]),
    ("lavenderblush", [255, 240, 245]),
    ("lawngreen", [124, 252, 0]),
    ("lemonchiffon", [255, 250, 205]),
    ("lightblue", [173, 216, 230]),
    ("lightcoral", [240, 128, 128]),
    ("lightcyan", [224, 255, 255]),
    ("lightgoldenrodyellow", [250, 250, 210]),
    ("lightgray", [211, 211, 211]),
    ("lightgreen", [144, 238, 144]),
    ("lightgrey", [211, 211, 211]),
    ("lightpink", [255, 182, 193]),
    ("lightsalmon", [255, 160, 122]),
    ("lightseagreen", [32, 178, 170]),
    ("lightskyblue", [135, 206, 250]),
    ("lightslategray", [119, 136, 153]),
    ("lightslategrey", [119, 136, 153]),
    ("lightsteelblue", [176, 196, 222]),
    ("lightyellow", [255, 255, 224]),
    ("lime", [0, 255, 0]),
    ("limegreen", [50, 205, 50]),
    ("linen", [250, 240, 230]),
    ("magenta", [255, 0, 255]),
    ("maroon", [128, 0, 0]),
    ("mediumaquamarine", [102, 205, 170]),
    ("mediumblue", [0, 0, 205]),
    ("mediumorchid", [186, 85, 211]),
    ("mediumpurple", [147, 112, 219]),
    ("mediumseagreen", [60, 179, 113]),
    ("mediumslateblue", [123, 104, 238]),
    ("mediumspringgreen", [0, 250, 154]),
    ("mediumturquoise", [72, 209, 204]),
    ("mediumvioletred", [199, 21, 133]),
    ("midnightblue", [25, 25, 112]),
    ("mintcream", [245, 255, 250]),
    ("mistyrose", [255, 228, 225]),
    ("moccasin", [255, 228, 181]),
    ("navajowhite", [255, 222, 173]),
    ("navy", [0, 0, 128]),
    ("oldlace", [253, 245, 230]),
    ("olive", [128, 128, 0]),
    ("olivedrab", [107, 142, 35]),
    ("orange", [255, 165, 0]),
    ("orangered", [255, 69, 0]),
    ("orchid", [218, 112, 214]),
    ("palegoldenrod", [238, 232, 170]),
    ("palegreen", [152, 251, 152]),
    ("paleturquoise", [175, 238, 238]),
    ("palevioletred", [219, 112, 147]),
    ("papayawhip", [255, 239, 213]),
    ("peachpuff", [255, 218, 185]),
    ("peru", [205, 133, 63]),
    ("pink", [255, 192, 203]),
    ("plum", [221, 160, 221]),
    ("powderblue", [176, 224, 230]),
    ("purple", [128, 0, 128]),
    ("rebeccapurple", [102, 51, 153]),
    ("red", [255, 0, 0]),
    ("rosybrown", [188, 143, 143]),
    ("royalblue", [65, 105, 225]),
    ("saddlebrown", [139, 69, 19]),
    ("salmon", [250, 128, 114]),
    ("sandybrown", [244, 164, 96]),
    ("seagreen", [46, 139, 87]),
    ("seashell", [255, 245, 238]),
    ("sienna", [160, 82, 45]),
    ("silver", [192, 192, 192]),
    ("skyblue", [135, 206, 235]),
    ("slateblue", [106, 90, 205]),
    ("slategray", [112, 128, 144]),
    ("slategrey", [112, 128, 144]),
    ("snow", [255, 250, 250]),
    ("springgreen", [0, 255, 127]),
    ("steelblue", [70, 130, 180]),
    ("tan", [210, 180, 140]),
    ("teal", [0, 128, 128]),
    ("thistle", [216, 191, 216]),
    ("tomato", [255, 99, 71]),
    ("turquoise", [64, 224, 208]),
    ("violet", [238, 130, 238]),
    ("wheat", [245, 222, 179]),
    ("white", [255, 255, 255]),
    ("whitesmoke", [245, 245, 245]),
    ("yellow", [255, 255, 0]),
    ("yellowgreen", [154, 205, 50]),
];

/// Shortest spelling of an opaque color, or `None` when `value` is not a plain opaque color this
/// module can rewrite exactly (keywords such as `none`, `currentColor`, `url(...)`, translucent
/// colors, percentages and `hsl()` are left to the caller as they are).
pub(crate) fn shorten(value: &str) -> Option<String> {
    let v = value.trim();
    let rgb = parse_exact(v)?;
    let shortest = shortest_spelling(rgb);
    (shortest.len() <= v.len() && shortest != v).then_some(shortest)
}

/// The shortest of `#rgb`/`#rrggbb` and an equivalent name.
pub(crate) fn shortest_spelling(rgb: [u8; 3]) -> String {
    let hex = hex(rgb);
    match NAMED.iter().filter(|(_, c)| *c == rgb).map(|(n, _)| *n).min_by_key(|n| n.len()) {
        Some(name) if name.len() < hex.len() => name.to_owned(),
        _ => hex,
    }
}

fn hex(rgb: [u8; 3]) -> String {
    let [r, g, b] = rgb;
    if r >> 4 == r & 15 && g >> 4 == g & 15 && b >> 4 == b & 15 {
        format!("#{:x}{:x}{:x}", r & 15, g & 15, b & 15)
    } else {
        format!("#{r:02x}{g:02x}{b:02x}")
    }
}

/// Parses `#rgb`, `#rrggbb`, a CSS color name, or `rgb(r, g, b)` with integer components in
/// 0-255. These forms map to one exact sRGB triple in every renderer.
pub(crate) fn parse_exact(v: &str) -> Option<[u8; 3]> {
    if let Some(h) = v.strip_prefix('#') {
        let digit = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
        let b = h.as_bytes();
        return match b.len() {
            3 => Some([digit(b[0])? * 17, digit(b[1])? * 17, digit(b[2])? * 17]),
            6 => Some([
                digit(b[0])? << 4 | digit(b[1])?,
                digit(b[2])? << 4 | digit(b[3])?,
                digit(b[4])? << 4 | digit(b[5])?,
            ]),
            _ => None,
        };
    }
    let lower = v.to_ascii_lowercase();
    if let Some(args) = lower.strip_prefix("rgb(").and_then(|r| r.strip_suffix(')')) {
        let parts: Vec<&str> = if args.contains(',') {
            args.split(',').map(str::trim).collect()
        } else {
            args.split_ascii_whitespace().collect()
        };
        if parts.len() != 3 {
            return None;
        }
        let mut out = [0u8; 3];
        for (slot, part) in out.iter_mut().zip(parts) {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            *slot = part.parse::<u16>().ok().filter(|&n| n <= 255)? as u8;
        }
        return Some(out);
    }
    NAMED.iter().find(|(n, _)| *n == lower).map(|(_, c)| *c)
}

/// Normalised spelling used to compare a value against a default (`#000`, `black`, `#000000`).
pub(crate) fn same_color(a: &str, rgb: [u8; 3]) -> bool {
    parse_exact(a.trim()) == Some(rgb)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortest() {
        assert_eq!(shorten("#ff0000").as_deref(), Some("red"));
        assert_eq!(shorten("#FFFFFF").as_deref(), Some("#fff"));
        assert_eq!(shorten("white").as_deref(), Some("#fff"));
        assert_eq!(shorten("rgb(255, 255, 0)").as_deref(), Some("#ff0"));
        assert_eq!(shorten("rgb(0 128 0)").as_deref(), Some("green"));
        assert_eq!(shorten("#d2b48c").as_deref(), Some("tan"));
        assert_eq!(shorten("#123456"), None);
        assert_eq!(shorten("#abc"), None);
        assert_eq!(shorten("#ABC").as_deref(), Some("#abc"));
        assert_eq!(shorten("none"), None);
        assert_eq!(shorten("currentColor"), None);
        assert_eq!(shorten("rgb(50%,0%,0%)"), None);
        assert_eq!(shorten("rgb(300,0,0)"), None);
        assert_eq!(shorten("rgba(0,0,0,.5)"), None);
        assert_eq!(shorten("url(#a)"), None);
        assert!(same_color("#000000", [0, 0, 0]));
        assert!(same_color("Black", [0, 0, 0]));
    }
}
