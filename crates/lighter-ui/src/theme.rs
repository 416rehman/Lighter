//! Shared design tokens for the desktop interface.
//!
//! Colors are sRGB-encoded. The renderer composites in sRGB-encoded space (as CSS and design
//! tools do), so an opaque token reaches the screen as its exact hex value and a token alpha
//! (0.30 dots, 0.35 dimming) means what the design files mean by it.

/// Straight (non-premultiplied) sRGB-encoded color.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rgba {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Rgba {
    pub const TRANSPARENT: Rgba = Rgba { r: 0.0, g: 0.0, b: 0.0, a: 0.0 };

    /// `0xRRGGBB`, fully opaque.
    pub const fn hex(rgb: u32) -> Rgba {
        Rgba {
            r: ((rgb >> 16) & 0xFF) as f32 / 255.0,
            g: ((rgb >> 8) & 0xFF) as f32 / 255.0,
            b: (rgb & 0xFF) as f32 / 255.0,
            a: 1.0,
        }
    }

    pub const fn rgb(r: f32, g: f32, b: f32) -> Rgba {
        Rgba { r, g, b, a: 1.0 }
    }

    pub const fn with_alpha(self, a: f32) -> Rgba {
        Rgba { a, ..self }
    }

    /// Multiplies the alpha (opacity of a whole element).
    pub fn fade(self, opacity: f32) -> Rgba {
        Rgba { a: self.a * opacity.clamp(0.0, 1.0), ..self }
    }

    pub fn lerp(self, other: Rgba, t: f32) -> Rgba {
        let t = t.clamp(0.0, 1.0);
        Rgba {
            r: self.r + (other.r - self.r) * t,
            g: self.g + (other.g - self.g) * t,
            b: self.b + (other.b - self.b) * t,
            a: self.a + (other.a - self.a) * t,
        }
    }

    pub fn to_array(self) -> [f32; 4] {
        [self.r, self.g, self.b, self.a]
    }

    /// 8-bit sRGB channels, rounded.
    pub fn to_u8(self) -> [u8; 4] {
        let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        [q(self.r), q(self.g), q(self.b), q(self.a)]
    }

    /// Windows `COLORREF` (`0x00BBGGRR`).
    pub fn to_colorref(self) -> u32 {
        let [r, g, b, _] = self.to_u8();
        u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16)
    }
}

/// The closed palette. Nothing else may appear on screen.
pub mod color {
    use super::Rgba;

    pub const CANVAS_BASE: Rgba = Rgba::hex(0x141415);
    pub const CONTROL_COMPARTMENT: Rgba = Rgba::hex(0x111112);
    pub const HAIRLINE_1: Rgba = Rgba::hex(0x262628);
    pub const HAIRLINE_2: Rgba = Rgba::hex(0x323235);
    pub const HAIRLINE_3: Rgba = Rgba::hex(0x3E3E42);
    pub const PRIMARY_INK: Rgba = Rgba::hex(0xF4F4F5);
    pub const MUTED_INK: Rgba = Rgba::hex(0x71717A);
    /// `muted_ink` for text: 4.58:1 on `canvas_base`, where `#71717A` measures 3.81:1.
    /// `MUTED_INK` stays for non-text marks (waveform peaks).
    pub const MUTED_TEXT: Rgba = Rgba::hex(0x7E7E87);
    pub const SAVINGS_ACCENT: Rgba = Rgba::hex(0x6B9B7B);
    pub const SAVINGS_ON_MEDIA: Rgba = Rgba::hex(0x94D4AB);
    pub const FAILED_CELL: [f32; 3] = [0.32, 0.205, 0.215];
    pub const ACTIVE_FRONTIER: Rgba = Rgba::hex(0xFAFAFA);
    pub const MATTE_FILL: Rgba = Rgba::hex(0x1C1C1E);
    pub const BLACK: Rgba = Rgba::hex(0x000000);
    pub const HOVER_FILL: Rgba = PRIMARY_INK.with_alpha(0.08);
    pub const PRESS_FILL: Rgba = PRIMARY_INK.with_alpha(0.14);
    pub const DANGER_INK: Rgba = Rgba::hex(0xFF6B6B);
    pub const DANGER_FILL: Rgba = Rgba::hex(0xEF4444).with_alpha(0.18);
    pub const DANGER_PRESS_FILL: Rgba = Rgba::hex(0xEF4444).with_alpha(0.28);
}

/// Opacity of non-selected groups/tiles while the compartment is open.
pub const DIMMED_CANVAS_OPACITY: f32 = 0.35;

/// A tight backing for captions over a veiled photo. Keep it within the tile.
pub const TEXT_HALO_SIGMA: f32 = 5.0;
pub const TEXT_HALO_ALPHA: f32 = 0.60;

/// Captions spanning multiple surfaces need a wider falloff. Extend past the corners of
/// the ink so the first and last characters remain readable over the bright moving front.
pub const MOSAIC_HALO_GROW: f32 = 15.0;
pub const MOSAIC_HALO_SIGMA: f32 = 10.0;
pub const MOSAIC_HALO_ALPHA: f32 = 0.84;

/// Group material tints by cell `group_id`. Plugin groups use the misc tint.
pub fn group_tint(group_id: u8) -> [f32; 3] {
    match group_id {
        0 => [0.16, 0.17, 0.19],
        1 => [0.19, 0.17, 0.15],
        2 => [0.15, 0.16, 0.16],
        3 => [0.17, 0.17, 0.16],
        _ => [0.14, 0.14, 0.15],
    }
}

/// Display names of the built-in groups in band order.
pub fn group_display_name(group_id: u8) -> &'static str {
    match group_id {
        0 => "Images",
        1 => "Docs",
        2 => "Video",
        3 => "Audio",
        4 => "Misc",
        _ => "Other",
    }
}

/// Exponential spacing scale, base 4 × 1.5ⁿ.
pub mod space {
    pub const S4: f32 = 4.0;
    pub const S6: f32 = 6.0;
    pub const S9: f32 = 9.0;
    pub const S14: f32 = 14.0;
    pub const S20: f32 = 20.0;
    pub const S30: f32 = 30.0;
    pub const S45: f32 = 45.0;
}

/// Window and chrome geometry in logical pixels.
pub mod geometry {
    pub const WINDOW_DEFAULT: (f32, f32) = (920.0, 336.0);
    /// Every common snap zone fits, and every N ≤ 100 keeps tiles ≥ 24 on both sides.
    pub const WINDOW_MIN: (f32, f32) = (360.0, 200.0);
    /// Below this the dots and gear hide (their actions stay on the keyboard).
    pub const CHROME_MIN: (f32, f32) = (160.0, 64.0);
    /// Below this slab height every label hides.
    pub const LABELS_MIN_HEIGHT: f32 = 72.0;
    pub const CORNER_RADIUS: f32 = 10.0;
    /// Top strip that moves the window.
    pub const DRAG_STRIP: f32 = 32.0;

    pub fn titlebar_height(touch: bool) -> f32 {
        if !cfg!(windows) {
            48.0
        } else if touch {
            TOUCH_TARGET
        } else {
            36.0
        }
    }
    /// Pointer travel that turns an IDLE press into a window drag.
    pub const DRAG_SLOP: f32 = 4.0;
    /// Resize hit zone along the window edges (touch posture: 12).
    pub const RESIZE_EDGE: f32 = 6.0;
    pub const RESIZE_EDGE_TOUCH: f32 = 12.0;
    /// Smallest touch target.
    pub const TOUCH_TARGET: f32 = 44.0;
    /// Window control dots: 12 px, top-left of the first dot at (20, 20), 8 apart (pitch 20,
    /// centres 26/46/66 on the chrome line y = 26). Touch posture widens the gap to 16.
    pub const CONTROL_DOT_DIAMETER: f32 = 12.0;
    pub const CONTROL_DOT_ORIGIN: (f32, f32) = (20.0, 20.0);
    pub const CONTROL_DOT_GAP: f32 = 8.0;
    pub const CONTROL_DOT_GAP_TOUCH: f32 = 16.0;
    /// The chrome's centre line: dots and gear centre on it.
    pub const CHROME_LINE_Y: f32 = 26.0;
    pub const GEAR_SIZE: f32 = 14.0;
    /// The gear's centre sits 27 from the right edge, on the chrome line.
    pub const GEAR_CENTER_FROM_RIGHT: f32 = 27.0;
    pub const GEAR_INSET_RIGHT: f32 = 20.0;
    pub const GEAR_INNER_RADIUS: f32 = 2.5;
    pub const GEAR_OPEN_ROTATION_DEG: f32 = 60.0;
    /// Text inset from the left and bottom edges of the slab and of each tile.
    pub const CONTENT_INSET: f32 = 20.0;
    /// Baseline of the bottom label line above the tile's bottom edge at t = 1 (`20 + 2t`).
    pub const LABEL_BASELINE_FROM_BOTTOM: f32 = 22.0;
    /// Distance between the two baselines of a two-line label at t = 1 (`round(1.2 × body)`).
    pub const LABEL_LINE_GAP: f32 = 18.0;
    /// Bands never get shorter than this along the long axis (`round(4·s)` px).
    pub const BAND_MIN_LENGTH: f32 = 4.0;
    /// Smallest tile side the solver accepts, and the side that leaves the compact mosaic.
    pub const TILE_MIN: f32 = 24.0;
    pub const TILE_MIN_EXIT: f32 = 28.0;
    /// Override pip: 3 px, centred at (right − 11, top + 12).
    pub const OVERRIDE_PIP: f32 = 3.0;
    pub const OVERRIDE_PIP_CENTER: (f32, f32) = (11.0, 12.0);
    /// Inset slab floor at t ≤ 1.5 (`max(120, 52 + 2·lb_body)`).
    pub const SLAB_FLOOR: f32 = 120.0;
    /// IDLE field mask radius cap per axis.
    pub const FIELD_R_CAP: f32 = 640.0;
    /// Compartment heights at t = 1: session/file 84 (+34 header line,
    /// +63 per row), filter row 45 over the 39 one-line row, global 145 (+29 tabs line).
    pub const COMPARTMENT_SCOPE_HEIGHT: f32 = 84.0;
    pub const COMPARTMENT_FILTER_HEIGHT: f32 = 45.0;
    pub const COMPARTMENT_GLOBAL_HEIGHT: f32 = 145.0;
}

/// Text scale: `t = clamp(t_os × z, 1, 3)`; `z` steps through the in-app sizes.
pub const TEXT_ZOOM_STEPS: [f32; 6] = [1.0, 1.15, 1.3, 1.5, 1.75, 2.0];
pub const TEXT_SCALE_MAX: f32 = 3.0;

/// Opacities of the chrome.
pub mod opacity {
    pub const CONTROL_REST: f32 = 0.30;
    pub const CONTROL_HOVER: f32 = 0.80;
    pub const GEAR_REST: f32 = 0.72;
    pub const GEAR_HOVER: f32 = 1.0;
    pub const GEAR_OPEN: f32 = 1.00;
}

/// Font families bundled with the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Family {
    /// Inter (variable: wght 400-600, opsz 14-32).
    Sans,
    /// JetBrains Mono (variable: wght 400-500), tabular figures.
    Mono,
}

/// One text style of the type scale. Sizes are logical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextStyle {
    pub family: Family,
    pub size: f32,
    pub weight: u16,
    /// Tracking in em (`-0.02` for the title, `+0.08` for labels).
    pub tracking: f32,
    pub uppercase: bool,
}

impl TextStyle {
    pub const fn new(family: Family, size: f32, weight: u16) -> TextStyle {
        TextStyle { family, size, weight, tracking: 0.0, uppercase: false }
    }

    /// The style at text scale `t`: `s + (t − 1)·min(s, 16)`, rounded to 0.5 px.
    pub fn scaled(self, t: f32) -> TextStyle {
        let size = crate::layout::labels::text_size(f64::from(self.size), f64::from(t)) as f32;
        TextStyle { size, ..self }
    }

    pub fn with_size(self, size: f32) -> TextStyle {
        TextStyle { size, ..self }
    }
}

pub mod typo {
    use super::{Family, TextStyle};

    /// "Lighter", "Release": Inter 44/600, no tracking at 920 × 336 (render 01); the IDLE
    /// title is the one size that follows the window.
    pub const TITLE: TextStyle =
        TextStyle { family: Family::Sans, size: 44.0, weight: 600, tracking: 0.0, uppercase: false };
    /// Filenames, group names: 15/400.
    pub const BODY: TextStyle = TextStyle::new(Family::Sans, 15.0, 400);
    /// Compartment values (words): 16/400.
    pub const VALUE: TextStyle = TextStyle::new(Family::Sans, 16.0, 400);
    /// Compartment values (numbers): mono 16.
    pub const VALUE_MONO: TextStyle = TextStyle::new(Family::Mono, 16.0, 400);
    /// Sizes and percentages: mono 14.
    pub const META: TextStyle = TextStyle::new(Family::Mono, 14.0, 400);
    /// INTENSITY, MAX SIZE, SESSION · DOCS (100): 11/500/+0.08em uppercase.
    pub const LABEL: TextStyle =
        TextStyle { family: Family::Sans, size: 11.0, weight: 500, tracking: 0.08, uppercase: true };
    /// "Drop files", "12 files · 184 MB": mono 14 muted.
    pub const HINT: TextStyle = TextStyle::new(Family::Mono, 14.0, 400);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_tokens_round_trip_exactly() {
        assert_eq!(color::CANVAS_BASE.to_u8(), [0x14, 0x14, 0x15, 0xFF]);
        assert_eq!(color::HAIRLINE_1.to_u8(), [0x26, 0x26, 0x28, 0xFF]);
        assert_eq!(color::SAVINGS_ACCENT.to_u8(), [0x6B, 0x9B, 0x7B, 0xFF]);
        assert_eq!(color::PRIMARY_INK.to_colorref(), 0x00F5_F4F4);
    }

    #[test]
    fn text_scaling_rounds_to_half_pixels() {
        assert_eq!(typo::LABEL.scaled(1.0).size, 11.0);
        assert_eq!(typo::LABEL.scaled(1.5).size, 16.5);
        assert_eq!(typo::BODY.scaled(2.25).size, 34.0);
        assert_eq!(typo::TITLE.scaled(1.5).size, 52.0, "display text grows by the body increment");
    }

    #[test]
    fn spacing_scale_is_exponential() {
        let scale = [space::S4, space::S6, space::S9, space::S14, space::S20, space::S30, space::S45];
        for (n, v) in scale.iter().enumerate() {
            assert!((*v - 4.0 * 1.5f32.powi(n as i32)).abs() <= 1.0, "step {n} = {v}");
        }
    }
}
