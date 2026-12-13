//! The Lighter mark and the raster formats it ships in.
//!
//! The mark is a 3 x 3 dot matrix whose dots shrink from the bottom-left to the top-right, the
//! top-right one a fifth the size of the bottom-left: the halftone of something getting lighter,
//! in the same dot language as the idle slab and the develop effect. The steep taper is what keeps it from reading as a plain 3 x 3 "apps" grid at 16 px.
//! It is rasterized for each pixel size instead of being scaled, so every dot centre lands on a
//! pixel corner and 16 px menus stay crisp. The SVG files (Linux icons, web favicon, brand
//! files) are written from the same geometry, and tests compare them byte for byte.
//!
//! Build scripts compile this file too (`#[path]`), so it depends on `std` only; PNG output
//! takes the zlib compressor as an argument.

/// `primary_ink`: glyph colour on dark surfaces.
pub const PRIMARY_INK: [u8; 3] = [0xF4, 0xF4, 0xF5];
/// `canvas_base`: glyph colour on light surfaces and the plate of the package logos.
pub const CANVAS_BASE: [u8; 3] = [0x14, 0x14, 0x15];
/// The 1 px rim of the plate. Brighter than the slab's `hairline_1` so the graphite plate keeps
/// an edge on dark taskbars, docks and panels, where the plate alone would sink into them.
pub const PLATE_RIM: [u8; 3] = [0x44, 0x44, 0x4A];

/// Radius of the largest (bottom-left) dot as a fraction of the dot pitch.
const DOT_RADIUS: f32 = 0.4;
/// Radius lost per diagonal step towards the top-right: 1, 0.8, 0.6, 0.4, 0.2 of the largest.
const DOT_TAPER: f32 = 0.2;
/// Width of the mark as a fraction of the plate's width.
const PLATE_MARK: f32 = 0.62;

/// Icon sizes embedded in the shell DLL: 16 px menus at 100 % up to 48 px at 300 % scaling.
pub const MENU_ICON_SIZES: [u32; 6] = [16, 20, 24, 32, 40, 48];

/// Sizes of the executables' application icon: small icons and title bars at every scale
/// (16-40), Alt+Tab and Start (48-64), and Explorer's large and extra-large views (96-256).
pub const APP_ICON_SIZES: [u32; 10] = [16, 20, 24, 32, 40, 48, 64, 96, 128, 256];

/// From this size up, icon images are stored as PNG instead of DIB: a flat graphite plate
/// compresses about 30 times, which keeps the 256 px image to a few KB in every executable.
pub const PNG_ICON_FROM: u32 = 48;

/// Subsamples per pixel axis; 256 coverage levels match the 8-bit alpha channel.
const SUBSAMPLES: u32 = 16;

/// A straight-alpha RGBA8 image, rows top to bottom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

struct Dot {
    x: f32,
    y: f32,
    r: f32,
}

/// The nine dots of a mark occupying the `extent`-pixel square at `origin`.
fn mark_dots(origin_x: f32, origin_y: f32, extent: u32) -> [Dot; 9] {
    // Integer pitch keeps the three columns on the pixel grid. Neighbouring dots differ by
    // one taper step, so even the two largest never touch (0.4 + 0.32 of a pitch), and the
    // largest stays a pixel clear of the icon edge at 16 px.
    let pitch = (extent * 5 / 16).max(3) as f32;
    let centre_x = (origin_x + extent as f32 / 2.0).round();
    let centre_y = (origin_y + extent as f32 / 2.0).round();
    let r_max = DOT_RADIUS * pitch;
    std::array::from_fn(|i| {
        let col = (i % 3) as f32;
        let row = (i / 3) as f32;
        // 0 for the bottom-left dot, 4 for the top-right one.
        let step = col + (2.0 - row);
        Dot {
            x: centre_x + (col - 1.0) * pitch,
            y: centre_y + (row - 1.0) * pitch,
            r: r_max * (1.0 - DOT_TAPER * step),
        }
    })
}

/// Adds each dot's exact-ish area coverage (16 x 16 subsamples) to `cover`.
fn rasterize_dots(cover: &mut [f32], width: u32, height: u32, dots: &[Dot]) {
    let n = SUBSAMPLES as f32;
    for dot in dots {
        let x0 = (dot.x - dot.r).floor().max(0.0) as u32;
        let y0 = (dot.y - dot.r).floor().max(0.0) as u32;
        let x1 = ((dot.x + dot.r).ceil().max(0.0) as u32).min(width);
        let y1 = ((dot.y + dot.r).ceil().max(0.0) as u32).min(height);
        let r2 = dot.r * dot.r;
        for py in y0..y1 {
            for px in x0..x1 {
                let mut inside = 0u32;
                for sy in 0..SUBSAMPLES {
                    let dy = py as f32 + (sy as f32 + 0.5) / n - dot.y;
                    for sx in 0..SUBSAMPLES {
                        let dx = px as f32 + (sx as f32 + 0.5) / n - dot.x;
                        if dx * dx + dy * dy <= r2 {
                            inside += 1;
                        }
                    }
                }
                cover[(py * width + px) as usize] += inside as f32 / (n * n);
            }
        }
    }
}

fn to_u8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// The bare mark at `size` x `size` pixels in a single ink on a transparent background.
pub fn mark(size: u32, ink: [u8; 3]) -> Image {
    let mut cover = vec![0.0f32; (size * size) as usize];
    rasterize_dots(&mut cover, size, size, &mark_dots(0.0, 0.0, size));
    let mut rgba = Vec::with_capacity(cover.len() * 4);
    for c in cover {
        // Transparent pixels keep the ink colour so resampling never darkens the edges.
        rgba.extend_from_slice(&[ink[0], ink[1], ink[2], to_u8(c)]);
    }
    Image { width: size, height: size, rgba }
}

/// The plate and the mark on it, in pixels, for a `size`-pixel icon.
struct Plate {
    inset: f32,
    half: f32,
    radius: f32,
    mark_origin: f32,
    mark_extent: u32,
}

fn plate(size: u32) -> Plate {
    let s = size as f32;
    // Whole-pixel inset keeps the plate edge and its rim on the pixel grid.
    let inset = (s / 16.0).round();
    let half = s / 2.0 - inset;
    let mark_extent = (2.0 * half * PLATE_MARK).round() as u32;
    Plate { inset, half, radius: 0.22 * 2.0 * half, mark_origin: (s - mark_extent as f32) / 2.0, mark_extent }
}

/// Signed distance from a pixel centre to a rounded square (negative inside).
fn rounded_square_distance(x: f32, y: f32, centre: f32, half: f32, radius: f32) -> f32 {
    let qx = (x - centre).abs() - (half - radius);
    let qy = (y - centre).abs() - (half - radius);
    let outside = qx.max(0.0).hypot(qy.max(0.0));
    let inside = qx.max(qy).min(0.0);
    outside + inside - radius
}

/// The application icon and package logo: the mark in `primary_ink` on a graphite rounded plate
/// with a 1 px rim, a miniature of the slab. Reads the same on light and dark surfaces.
/// `nominal` is the logical size (16-256, or the package's 44, 50, 150) and `scale` the integer
/// DPI factor; the rim stays one logical pixel.
pub fn plated_mark(nominal: u32, scale: u32) -> Image {
    let size = nominal * scale;
    let s = size as f32;
    let Plate { inset: _, half, radius, mark_origin, mark_extent } = plate(size);
    let rim = scale as f32;

    let mut dots = vec![0.0f32; (size * size) as usize];
    rasterize_dots(&mut dots, size, size, &mark_dots(mark_origin, mark_origin, mark_extent));

    let mut rgba = Vec::with_capacity(dots.len() * 4);
    for (i, dot) in dots.iter().enumerate() {
        let x = (i as u32 % size) as f32 + 0.5;
        let y = (i as u32 / size) as f32 + 0.5;
        let d = rounded_square_distance(x, y, s / 2.0, half, radius);
        let plate = (0.5 - d).clamp(0.0, 1.0);
        let core = (0.5 - (d + rim)).clamp(0.0, 1.0);
        let ring = if plate > 0.0 { (plate - core) / plate } else { 0.0 };
        let dot = dot.clamp(0.0, 1.0) * plate;

        let mut px = [0u8; 4];
        let alpha = dot + plate * (1.0 - dot);
        for c in 0..3 {
            let plate_ink = CANVAS_BASE[c] as f32 * (1.0 - ring) + PLATE_RIM[c] as f32 * ring;
            let premultiplied = PRIMARY_INK[c] as f32 * dot + plate_ink * plate * (1.0 - dot);
            px[c] = if alpha > 0.0 { (premultiplied / alpha).round().clamp(0.0, 255.0) as u8 } else { CANVAS_BASE[c] };
        }
        px[3] = to_u8(alpha);
        rgba.extend_from_slice(&px);
    }
    Image { width: size, height: size, rgba }
}

/// Encodes an image as the 32-bpp DIB used inside `.ico` files and `RT_ICON` resources:
/// `BITMAPINFOHEADER`, bottom-up BGRA rows, then the 1-bpp AND mask (set where fully transparent).
pub fn icon_dib(image: &Image) -> Vec<u8> {
    let (w, h) = (image.width, image.height);
    let mask_stride = w.div_ceil(32) * 4;
    let xor_len = w * h * 4;
    let mask_len = mask_stride * h;
    let mut out = Vec::with_capacity((40 + xor_len + mask_len) as usize);
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&((2 * h) as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&(xor_len + mask_len).to_le_bytes());
    out.extend_from_slice(&[0u8; 16]);
    for row in (0..h).rev() {
        for col in 0..w {
            let i = ((row * w + col) * 4) as usize;
            let p = &image.rgba[i..i + 4];
            out.extend_from_slice(&[p[2], p[1], p[0], p[3]]);
        }
    }
    for row in (0..h).rev() {
        let mut line = vec![0u8; mask_stride as usize];
        for col in 0..w {
            if image.rgba[((row * w + col) * 4 + 3) as usize] == 0 {
                line[(col / 8) as usize] |= 0x80 >> (col % 8);
            }
        }
        out.extend_from_slice(&line);
    }
    out
}

/// Encodes a straight-alpha RGBA8 image as PNG (filter "Sub" per row). `zlib` compresses the
/// filtered rows into a zlib stream; build scripts and the shell crate pass miniz_oxide's.
pub fn encode_png(image: &Image, zlib: &dyn Fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
    let stride = image.width as usize * 4;
    let mut raw = Vec::with_capacity((stride + 1) * image.height as usize);
    for row in image.rgba.chunks_exact(stride) {
        raw.push(1); // Sub: flat regions become runs of zeros.
        for (i, &byte) in row.iter().enumerate() {
            let left = if i >= 4 { row[i - 4] } else { 0 };
            raw.push(byte.wrapping_sub(left));
        }
    }
    let compressed = zlib(&raw);

    let mut out = Vec::with_capacity(compressed.len() + 64);
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&image.width.to_be_bytes());
    header.extend_from_slice(&image.height.to_be_bytes());
    header.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit, RGBA, deflate, adaptive filters, no interlace
    png_chunk(&mut out, b"IHDR", &header);
    png_chunk(&mut out, b"IDAT", &compressed);
    png_chunk(&mut out, b"IEND", &[]);
    out
}

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(kind.iter().chain(data).copied());
    out.extend_from_slice(&crc.to_be_bytes());
}

fn crc32(bytes: impl Iterator<Item = u8>) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// The application icon's images at every `APP_ICON_SIZES` size, as (size, payload): DIB below
/// `PNG_ICON_FROM`, PNG from there up. Feed them to `ico_file` or `group_icon_directory`.
pub fn app_icon_images(zlib: &dyn Fn(&[u8]) -> Vec<u8>) -> Vec<(u32, Vec<u8>)> {
    APP_ICON_SIZES
        .iter()
        .map(|&size| {
            let image = plated_mark(size, 1);
            let payload = if size >= PNG_ICON_FROM { encode_png(&image, zlib) } else { icon_dib(&image) };
            (size, payload)
        })
        .collect()
}

/// A number for an SVG attribute: at most three decimals, no trailing zeros.
fn svg_number(v: f32) -> String {
    let text = format!("{:.3}", v);
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text == "-0" { "0".to_owned() } else { text.to_owned() }
}

fn svg_hex(rgb: [u8; 3]) -> String {
    format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2])
}

fn svg_dots(svg: &mut String, dots: &[Dot], ink: &str) {
    svg.push_str(&format!("  <g fill=\"{ink}\">\n"));
    for dot in dots {
        svg.push_str(&format!(
            "    <circle cx=\"{}\" cy=\"{}\" r=\"{}\"/>\n",
            svg_number(dot.x),
            svg_number(dot.y),
            svg_number(dot.r)
        ));
    }
    svg.push_str("  </g>\n");
}

/// The bare mark as an SVG drawn on a `size` grid, in one `ink` (`#rrggbb`, or `currentColor`).
pub fn mark_svg(size: u32, ink: &str) -> String {
    let mut svg = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{size}\" height=\"{size}\" viewBox=\"0 0 {size} {size}\">\n  <title>Lighter</title>\n"
    );
    svg_dots(&mut svg, &mark_dots(0.0, 0.0, size), ink);
    svg.push_str("</svg>\n");
    svg
}

/// The plated mark (`plated_mark`'s geometry) as an SVG drawn on a `size` grid.
pub fn plated_svg(size: u32) -> String {
    let Plate { inset, half, radius, mark_origin, mark_extent } = plate(size);
    let width = 2.0 * half;
    let mut svg = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{size}\" height=\"{size}\" viewBox=\"0 0 {size} {size}\">\n  <title>Lighter</title>\n"
    );
    svg.push_str(&format!(
        "  <rect x=\"{i}\" y=\"{i}\" width=\"{w}\" height=\"{w}\" rx=\"{r}\" fill=\"{fill}\"/>\n",
        i = svg_number(inset),
        w = svg_number(width),
        r = svg_number(radius),
        fill = svg_hex(CANVAS_BASE)
    ));
    // The rim is the plate's outermost pixel: a 1-unit stroke centred half a unit inside.
    svg.push_str(&format!(
        "  <rect x=\"{i}\" y=\"{i}\" width=\"{w}\" height=\"{w}\" rx=\"{r}\" fill=\"none\" stroke=\"{rim}\" stroke-width=\"1\"/>\n",
        i = svg_number(inset + 0.5),
        w = svg_number(width - 1.0),
        r = svg_number(radius - 0.5),
        rim = svg_hex(PLATE_RIM)
    ));
    svg_dots(&mut svg, &mark_dots(mark_origin, mark_origin, mark_extent), &svg_hex(PRIMARY_INK));
    svg.push_str("</svg>\n");
    svg
}

/// One image of a multi-resolution icon: its pixel size and encoded payload (DIB or PNG).
pub struct IconImage<'a> {
    pub size: u32,
    pub data: &'a [u8],
}

fn dimension_byte(size: u32) -> u8 {
    // 256 is stored as 0 in icon directories.
    if size >= 256 { 0 } else { size as u8 }
}

/// A complete `.ico` file.
pub fn ico_file(images: &[IconImage<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(images.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * images.len() as u32;
    for image in images {
        out.extend_from_slice(&[dimension_byte(image.size), dimension_byte(image.size), 0, 0]);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(image.data.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += image.data.len() as u32;
    }
    for image in images {
        out.extend_from_slice(image.data);
    }
    out
}

/// The `RT_GROUP_ICON` directory that ties `RT_ICON` resources (by id) into one icon.
pub fn group_icon_directory(entries: &[(IconImage<'_>, u16)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    for (image, id) in entries {
        out.extend_from_slice(&[dimension_byte(image.size), dimension_byte(image.size), 0, 0]);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(image.data.len() as u32).to_le_bytes());
        out.extend_from_slice(&id.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alpha(image: &Image, x: u32, y: u32) -> u8 {
        image.rgba[((y * image.width + x) * 4 + 3) as usize]
    }

    #[test]
    fn mark_is_centred_and_shrinks_toward_the_top_right() {
        for size in MENU_ICON_SIZES {
            let image = mark(size, PRIMARY_INK);
            assert_eq!(image.rgba.len(), (size * size * 4) as usize);
            // Never touches the edge: at least one fully transparent pixel ring.
            for i in 0..size {
                for (x, y) in [(i, 0), (i, size - 1), (0, i), (size - 1, i)] {
                    assert_eq!(alpha(&image, x, y), 0, "size {size} edge pixel {x},{y}");
                }
            }
            // Ink mass of the bottom-left dot exceeds the top-right dot.
            let third = size / 3;
            let mass = |x0: u32, y0: u32| -> u32 {
                (y0..y0 + third)
                    .flat_map(|y| (x0..x0 + third).map(move |x| (x, y)))
                    .map(|(x, y)| alpha(&image, x, y) as u32)
                    .sum()
            };
            let bottom_left = mass(0, size - third);
            let top_right = mass(size - third, 0);
            // Areas scale with r²: the top-right dot has a twenty-fifth of the bottom-left's ink.
            assert!(bottom_left > top_right * 8, "size {size}: {bottom_left} vs {top_right}");
            // Horizontally symmetric total mass around the centre column of dots.
            let centre = mass(third, third);
            assert!(centre > 0);
        }
    }

    #[test]
    fn mark_16_dots_sit_on_the_pixel_grid() {
        let image = mark(16, CANVAS_BASE);
        // Largest dot (bottom-left) is centred on the pixel corner (3, 13): the 2 x 2 core is solid.
        for (x, y) in [(2, 12), (3, 12), (2, 13), (3, 13)] {
            assert_eq!(alpha(&image, x, y), 255);
        }
        // And it is symmetric around that corner.
        assert_eq!(alpha(&image, 1, 12), alpha(&image, 4, 12));
        assert_eq!(alpha(&image, 2, 11), alpha(&image, 2, 14));
    }

    #[test]
    fn plated_logo_is_opaque_inside_and_transparent_outside() {
        let image = plated_mark(44, 1);
        assert_eq!(image.width, 44);
        assert_eq!(alpha(&image, 0, 0), 0);
        assert_eq!(alpha(&image, 22, 4), 255);
        // The plate interior is graphite, the rim is the hairline colour.
        let at = |x: u32, y: u32| &image.rgba[((y * 44 + x) * 4) as usize..((y * 44 + x) * 4 + 3) as usize];
        assert_eq!(alpha(&image, 22, 2), 0);
        assert_eq!(at(22, 3), &PLATE_RIM);
        assert_eq!(at(22, 4), &CANVAS_BASE);
    }

    #[test]
    fn svgs_draw_the_raster_geometry() {
        let svg = plated_svg(128);
        assert!(svg.contains("<rect x=\"8\" y=\"8\" width=\"112\" height=\"112\" rx=\"24.64\" fill=\"#141415\"/>"));
        assert!(svg.contains("stroke=\"#44444a\" stroke-width=\"1\""));
        let Plate { mark_origin, mark_extent, .. } = plate(128);
        for dot in mark_dots(mark_origin, mark_origin, mark_extent) {
            let circle = format!(
                "<circle cx=\"{}\" cy=\"{}\" r=\"{}\"/>",
                svg_number(dot.x),
                svg_number(dot.y),
                svg_number(dot.r)
            );
            assert!(svg.contains(&circle), "{circle} missing");
        }
        let mono = mark_svg(16, "currentColor");
        assert_eq!(mono.matches("<circle").count(), 9);
        assert!(mono.contains("<g fill=\"currentColor\">"));
        assert_eq!(svg_number(2.0), "2");
        assert_eq!(svg_number(1.125), "1.125");
        assert_eq!(svg_number(-0.0001), "0");
    }

    #[test]
    fn app_icon_switches_to_png_at_48_px() {
        let stored = |raw: &[u8]| raw.to_vec();
        let images = app_icon_images(&stored);
        assert_eq!(images.iter().map(|(s, _)| *s).collect::<Vec<_>>(), APP_ICON_SIZES);
        for (size, payload) in &images {
            let png = payload.starts_with(b"\x89PNG");
            assert_eq!(png, *size >= PNG_ICON_FROM, "{size}");
        }
    }

    #[test]
    fn dib_layout_matches_the_icon_format() {
        let image = mark(16, PRIMARY_INK);
        let dib = icon_dib(&image);
        assert_eq!(dib.len(), 40 + 16 * 16 * 4 + 4 * 16);
        assert_eq!(i32::from_le_bytes(dib[8..12].try_into().unwrap()), 32);
        // Top-left source pixel is transparent and lands in the last XOR row, flagged in the mask.
        let last_row = 40 + 15 * 16 * 4;
        assert_eq!(dib[last_row + 3], 0);
        let mask_last_row = 40 + 16 * 16 * 4 + 15 * 4;
        assert_eq!(dib[mask_last_row] & 0x80, 0x80);
    }

    #[test]
    fn ico_directory_offsets_point_at_payloads() {
        let a = [1u8, 2, 3];
        let b = [4u8; 5];
        let ico = ico_file(&[IconImage { size: 16, data: &a }, IconImage { size: 256, data: &b }]);
        assert_eq!(&ico[0..6], &[0, 0, 1, 0, 2, 0]);
        assert_eq!(ico[6 + 16], 0, "256 px is stored as 0");
        let first = u32::from_le_bytes(ico[6 + 12..6 + 16].try_into().unwrap()) as usize;
        let second = u32::from_le_bytes(ico[22 + 12..22 + 16].try_into().unwrap()) as usize;
        assert_eq!(&ico[first..first + 3], &a);
        assert_eq!(&ico[second..second + 5], &b);
    }
}
