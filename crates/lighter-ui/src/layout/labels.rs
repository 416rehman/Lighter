//! Idle title and dot field geometry, halftone, text scaling, label layouts and chrome exclusions.
//!
//! Label forms are pure functions of measured widths, so the desktop (cosmic-text) and the
//! mirror (canvas `measureText`) share one decision procedure and the fixtures can pin it.

use super::Rect;
use super::grid::aspect;

/// Ellipse radii as fractions of the long and short sides of the slab.
pub const FIELD_LONG_AXIS: f64 = 0.58;
pub const FIELD_SHORT_AXIS: f64 = 0.52;
/// Beyond this (logical px) an axis stops growing and the field becomes a halo.
pub const FIELD_RADIUS_CAP: f64 = 640.0;
/// The field primitive covers `centre ± 0.9·radii`: the mask is zero beyond (profile 0.45 → 0.9).
pub const FIELD_EXTENT: f64 = 0.9;

/// Title size at the reference slab (render 01: Inter 600, 44 px, no tracking).
pub const TITLE_REF: f64 = 44.0;
pub const TITLE_MIN: f64 = 32.0;
pub const TITLE_MAX: f64 = 56.0;
/// The window part of the title changes only when its unrounded value is this far away.
pub const TITLE_HYSTERESIS: f64 = 2.5;
/// Room the title keeps beside its widest word (45 per side).
pub const TITLE_WIDTH_MARGIN: f64 = 90.0;
/// The hint hides when its width plus this exceeds the slab.
pub const HINT_WIDTH_MARGIN: f64 = 40.0;

/// A roomier label form returns only when it fits with this much to spare.
pub const LABEL_HYSTERESIS: f64 = 8.0;
/// Text inset from the slab and tile edges.
pub const INSET: f64 = 20.0;
/// Below this slab height every label hides.
pub const LABELS_MIN_HEIGHT: f64 = 72.0;

/// Upper bound of the text scale `t`.
pub const TEXT_SCALE_MAX: f64 = 3.0;

/// Mask ellipse radii (logical) of the IDLE field for a `w × h` slab:
/// `o = clamp(0.5 + ln(a)/(2·ln 1.25), 0, 1)`, `rx = min(W·(0.52 + 0.06·o), 640)`,
/// `ry = min(H·(0.58 − 0.06·o), 640)`. 920 × 336 gives (533.6, 174.72); a square a circle.
pub fn field_radii(w: f64, h: f64) -> (f64, f64) {
    let a = aspect(w, h).max(1e-3);
    let o = (0.5 + a.ln() / (2.0 * 1.25f64.ln())).clamp(0.0, 1.0);
    let spread = FIELD_LONG_AXIS - FIELD_SHORT_AXIS;
    let rx = w.max(0.0) * (FIELD_SHORT_AXIS + spread * o);
    let ry = h.max(0.0) * (FIELD_LONG_AXIS - spread * o);
    (rx.min(FIELD_RADIUS_CAP), ry.min(FIELD_RADIUS_CAP))
}

/// Window part of the title size: `clamp(4·round(11·(S/336)^0.3), 32, 56)` with
/// `S = min(W, H)`, kept while `44·(S/336)^0.3` stays within 2.5 of `current`.
pub fn title_win(s_min: f64, current: Option<u32>) -> u32 {
    let v = TITLE_REF * (s_min.max(1.0) / 336.0).powf(0.3);
    if let Some(c) = current
        && (v - f64::from(c)).abs() < TITLE_HYSTERESIS
    {
        return c;
    }
    (4.0 * (v / 4.0).round()).clamp(TITLE_MIN, TITLE_MAX) as u32
}

/// The IDLE title for a `w × h` slab at text scale `t`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TitleSize {
    /// Window part (32, 36, …, 56), remembered for hysteresis.
    pub win: u32,
    /// Drawn size, `None` when even 32 px fails the width check.
    pub size: Option<f64>,
}

impl TitleSize {
    /// Scale of the title block, `k = T/44` (baselines, knockout).
    pub fn k(&self) -> f64 {
        self.size.unwrap_or(TITLE_MIN) / TITLE_REF
    }
}

/// `T = T_win + 16·(t − 1)`, stepped down by 4 while `widest(T)` (the wider of
/// "Lighter"/"Release" at that size) plus 90 exceeds `w`; hidden when even 32 px fails.
pub fn title_size(w: f64, h: f64, t: f64, current_win: Option<u32>, mut widest: impl FnMut(f64) -> f64) -> TitleSize {
    let win = title_win(w.min(h), current_win);
    let mut size = f64::from(win) + 16.0 * (t.clamp(1.0, TEXT_SCALE_MAX) - 1.0);
    while size >= TITLE_MIN {
        if widest(size) + TITLE_WIDTH_MARGIN <= w {
            return TitleSize { win, size: Some(size) };
        }
        size -= 4.0;
    }
    TitleSize { win, size: None }
}

/// Title and hint baselines below the slab's vertical centre: `6k` and `34k`, `k = T/44`.
pub fn title_baselines(size: f64) -> (f64, f64) {
    let k = size / TITLE_REF;
    (6.0 * k, 34.0 * k)
}

/// Develop halftone pitch, logical px: `clamp(round(6·sqrt(min(w, h)/300)), 6, 12)`; drawn at
/// `round(p·s)` device px (6 at 920 × 336, 11 on a full-HD single tile).
pub fn halftone_pitch(w: f64, h: f64) -> f64 {
    (6.0 * (w.min(h).max(0.0) / 300.0).sqrt()).round().clamp(6.0, 12.0)
}

/// Text size under text scale `t`: `s′ = s + (t − 1)·min(s, 16)`, rounded to 0.5 px, so small
/// text grows fully and display text by the body increment.
pub fn text_size(base: f64, t: f64) -> f64 {
    let t = t.clamp(1.0, TEXT_SCALE_MAX);
    (2.0 * (base + (t - 1.0) * base.min(16.0))).round() / 2.0
}

/// Line box of a text size: `round(1.25·s)`.
pub fn line_box(size: f64) -> f64 {
    (1.25 * size).round()
}

/// Width of a hairline in device pixels: `max(1, floor(s + 0.25))`; 1 px up to 150 %, 2 px at
/// 175-250 %, 3 px at 300 %.
pub fn hairline_px(s: f64) -> f64 {
    (s + 0.25).floor().max(1.0)
}

/// Bottom label baseline above the edge: `20 + 2t` (22 at t = 1).
pub fn label_baseline(t: f64) -> f64 {
    20.0 + 2.0 * t.clamp(1.0, TEXT_SCALE_MAX)
}

/// Distance between the two baselines of a two-line label: `round(1.2 × body)` (18 at t = 1).
pub fn second_line_gap(t: f64) -> f64 {
    (1.2 * text_size(15.0, t)).round()
}

/// Tile heights the one- and two-line label blocks need: baseline, cap and 10 px above
/// (`(43, 61)` at t = 1 with Inter's 0.727 cap height).
pub fn label_block_heights(t: f64, body_cap: f64) -> (f64, f64) {
    let one = (label_baseline(t) + body_cap + 10.0).round();
    (one, one + second_line_gap(t))
}

/// Corner exclusions shared with the browser layout fixtures. The desktop also
/// reserves the full title strip for the live session status.
pub fn chrome_zones(slab_w: f32, touch: bool) -> [Rect; 2] {
    let dots_w = if touch { 102.0 } else { 86.0 };
    [Rect::new(0.0, 0.0, dots_w, 45.0), Rect::new(slab_w - 48.0, 0.0, 48.0, 45.0)]
}

pub fn meets_chrome(ink: Rect, slab_w: f32, touch: bool) -> bool {
    Rect::new(0.0, 0.0, slab_w, crate::theme::geometry::titlebar_height(touch)).intersects(ink)
}

/// Full label of a SINGLE or DUAL tile, roomiest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FullLabelForm {
    /// `name  before → after  −pct` on one line (render 03).
    OneLine = 0,
    /// Name (body) over `before → after  −pct` (meta).
    TwoLines = 1,
    /// Name over `after  −pct`.
    After = 2,
    /// As `After`, the name middle-truncated (≥ 10 characters kept).
    Truncated = 3,
    /// `−pct` only.
    Status = 4,
    Hidden = 5,
}

impl FullLabelForm {
    pub const ALL: [FullLabelForm; 6] = [
        FullLabelForm::OneLine,
        FullLabelForm::TwoLines,
        FullLabelForm::After,
        FullLabelForm::Truncated,
        FullLabelForm::Status,
        FullLabelForm::Hidden,
    ];

    pub fn index(self) -> u8 {
        self as u8
    }

    pub fn next(self) -> FullLabelForm {
        FullLabelForm::ALL.get(self as usize + 1).copied().unwrap_or(FullLabelForm::Hidden)
    }

    pub fn lines(self) -> u32 {
        match self {
            FullLabelForm::TwoLines | FullLabelForm::After | FullLabelForm::Truncated => 2,
            FullLabelForm::OneLine | FullLabelForm::Status => 1,
            FullLabelForm::Hidden => 0,
        }
    }
}

/// Measured inputs of a full label (logical px at the active sizes), the `m` of
/// `fullLabelForm` in `js/layout.js`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FullLabelMetrics {
    /// Tile size.
    pub w: f64,
    pub h: f64,
    /// The whole file name (body).
    pub name: f64,
    /// The name cut to 10 characters plus `…` (equal to `name` when it is that short).
    pub name10: f64,
    /// `18.4 MB → 2.1 MB` (meta).
    pub sizes: f64,
    /// `2.1 MB` (meta).
    pub after: f64,
    /// `−88%`, `42%`, `···`, `0%` or `Error` (meta).
    pub pct: f64,
    /// Gap between runs (two mono spaces).
    pub gap: f64,
    /// Tile height a one-line label needs: `20 + 2t + cap + 10` (43 at t = 1).
    pub line: f64,
    /// Tile height the two-line block needs (61 at t = 1).
    pub block: f64,
}

/// The roomiest full-label form from `from` on that fits; `current` is the shown form (a
/// roomier one needs 8 px to spare). Priority: status > name > sizes. Hidden when
/// `w < 40 + width(status)` or `h < line`.
pub fn full_label_form(m: &FullLabelMetrics, current: Option<FullLabelForm>, from: FullLabelForm) -> FullLabelForm {
    if m.w < 2.0 * INSET + m.pct || m.h < m.line {
        return FullLabelForm::Hidden;
    }
    for form in FullLabelForm::ALL.into_iter().filter(|&f| f >= from) {
        let spare = if current.is_some_and(|c| form < c) { LABEL_HYSTERESIS } else { 0.0 };
        let room = m.w - 2.0 * INSET - spare;
        let fits = match form {
            FullLabelForm::OneLine => m.name + m.gap + m.sizes + m.gap + m.pct <= room && m.h - spare >= m.line,
            FullLabelForm::TwoLines => m.name.max(m.sizes + m.gap + m.pct) <= room && m.h - spare >= m.block,
            FullLabelForm::After => m.name.max(m.after + m.gap + m.pct) <= room && m.h - spare >= m.block,
            FullLabelForm::Truncated => m.name10.max(m.after + m.gap + m.pct) <= room && m.h - spare >= m.block,
            FullLabelForm::Status => m.pct <= room,
            FullLabelForm::Hidden => true,
        };
        if fits {
            return form;
        }
    }
    FullLabelForm::Hidden
}

/// [`full_label_form`] that keeps clear of the chrome: a form whose ink `meets` a chrome zone
/// hands over to the next form that fits, then hides.
pub fn full_label_form_clear(
    m: &FullLabelMetrics,
    current: Option<FullLabelForm>,
    mut meets: impl FnMut(FullLabelForm) -> bool,
) -> FullLabelForm {
    let mut from = FullLabelForm::OneLine;
    loop {
        let form = full_label_form(m, current, from);
        if form == FullLabelForm::Hidden || !meets(form) {
            return form;
        }
        from = form.next();
    }
}

/// Percent labels of tiers 3-100: one decision per layout from the smallest
/// tile, shown when `w ≥ width("Error") + 12` and `h ≥ 22 + cap + 9`. `prev` is the current
/// decision (showing again needs 8 px to spare).
pub fn percent_labels_fit(min_w: f64, min_h: f64, error_w: f64, baseline: f64, cap: f64, prev: Option<bool>) -> bool {
    let pad = if prev == Some(false) { LABEL_HYSTERESIS } else { 0.0 };
    min_w >= error_w + 12.0 + pad && min_h >= baseline + cap + 9.0 + pad
}

/// GROUPED band label.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BandLabelForm {
    /// `{count} {Group}` over `−pct`, bottom-left (render 08).
    TwoLines = 0,
    /// `{count} {Group}  −pct` on one line, centred vertically.
    OneLine = 1,
    Hidden = 2,
}

/// Widths behind a band label.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BandLabelWidths {
    /// `{count} {Group}` (body).
    pub title: f64,
    /// `−pct` (meta).
    pub pct: f64,
    /// The second line of `L2`: `−pct` on a band, `before → after  −pct` on the slot.
    pub second: f64,
    pub gap: f64,
}

impl BandLabelWidths {
    /// `title  pct` on one line (the gap only before a percentage).
    pub fn one_line(&self) -> f64 {
        self.title + if self.pct > 0.0 { self.gap + self.pct } else { 0.0 }
    }
}

/// `L2` when `w ≥ max(90, widest line + 40)` and `h ≥ 22 + 18 + cap + 14`; `L1` when
/// `h ≥ 30` and the one-line label fits `w − 40`; else hidden.
#[allow(clippy::too_many_arguments)]
pub fn band_label_form(
    w: f64,
    h: f64,
    m: &BandLabelWidths,
    baseline: f64,
    second_gap: f64,
    cap: f64,
    prev: Option<BandLabelForm>,
    from: BandLabelForm,
) -> BandLabelForm {
    for form in [BandLabelForm::TwoLines, BandLabelForm::OneLine].into_iter().filter(|&f| f >= from) {
        let pad = if prev.is_some_and(|p| form < p) { LABEL_HYSTERESIS } else { 0.0 };
        let fits = match form {
            BandLabelForm::TwoLines => {
                w - pad >= 90.0f64.max(m.title.max(m.second) + 2.0 * INSET)
                    && h - pad >= baseline + second_gap + cap + 14.0
            }
            _ => h - pad >= 30.0 && m.one_line() <= w - 2.0 * INSET - pad,
        };
        if fits {
            return form;
        }
    }
    BandLabelForm::Hidden
}

/// [`band_label_form`] that keeps clear of the chrome: a form whose ink `meets` a chrome zone
/// hands over to the next form that fits, then hides.
#[allow(clippy::too_many_arguments)]
pub fn band_label_form_clear(
    w: f64,
    h: f64,
    m: &BandLabelWidths,
    baseline: f64,
    second_gap: f64,
    cap: f64,
    prev: Option<BandLabelForm>,
    mut meets: impl FnMut(BandLabelForm) -> bool,
) -> BandLabelForm {
    let mut from = BandLabelForm::TwoLines;
    loop {
        let form = band_label_form(w, h, m, baseline, second_gap, cap, prev, from);
        match form {
            BandLabelForm::Hidden => return form,
            f if meets(f) => {
                from = if f == BandLabelForm::TwoLines { BandLabelForm::OneLine } else { BandLabelForm::Hidden };
            }
            f => return f,
        }
    }
}

/// Measured widths of a slot occupant: `title` (body) over `sizes  pct` (meta).
/// Zero widths are absent runs; a message is a title alone.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SlotWidths {
    pub title: f64,
    /// `before → after`.
    pub sizes: f64,
    /// `−pct` (or a status).
    pub pct: f64,
    /// Two mono spaces.
    pub gap: f64,
}

impl SlotWidths {
    /// The second line, `sizes  pct` (either may be absent).
    pub fn second(&self) -> f64 {
        let gap = if self.sizes > 0.0 && self.pct > 0.0 { self.gap } else { 0.0 };
        self.sizes + gap + self.pct
    }

    /// The widths as a band label, with or without the sizes run.
    pub fn as_band(&self, short: bool) -> BandLabelWidths {
        let lines = if short { SlotWidths { sizes: 0.0, ..*self } } else { *self };
        BandLabelWidths { title: lines.title, pct: lines.pct, second: lines.second(), gap: lines.gap }
    }
}

/// Form of the bottom-left slot's occupant in a `w × h` area: the band forms with
/// the occupant's own second line as the widest line; when the two-line form does not fit, the
/// `before → after` run drops (title over `−pct`, counted as tighter than the full two lines, so
/// the run returns only with 8 px to spare), then L1, then hidden. A title alone (a message) is
/// one body line at the bottom baseline while the area is `line` tall. `meets(form, short)` says
/// whether that form's ink meets a chrome zone. Returns the form and whether the run dropped.
#[allow(clippy::too_many_arguments)]
pub fn slot_form(
    w: f64,
    h: f64,
    m: &SlotWidths,
    baseline: f64,
    second_gap: f64,
    cap: f64,
    line: f64,
    current: Option<(BandLabelForm, bool)>,
    mut meets: impl FnMut(BandLabelForm, bool) -> bool,
) -> (BandLabelForm, bool) {
    if m.sizes <= 0.0 && m.pct <= 0.0 {
        let fits = h >= line && m.title > 0.0 && !meets(BandLabelForm::TwoLines, false);
        return (if fits { BandLabelForm::TwoLines } else { BandLabelForm::Hidden }, false);
    }
    let prev = current.map(|(f, short)| if short { BandLabelForm::OneLine.max(f) } else { f });
    let full = band_label_form_clear(w, h, &m.as_band(false), baseline, second_gap, cap, prev, |f| meets(f, false));
    if full == BandLabelForm::TwoLines || m.sizes <= 0.0 {
        return (full, false);
    }
    let prev = current.map(|(f, _)| f);
    let form = band_label_form_clear(w, h, &m.as_band(true), baseline, second_gap, cap, prev, |f| meets(f, true));
    (form, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_radii_follow_orientation() {
        let (rx, ry) = field_radii(920.0, 336.0);
        assert!((rx - 533.6).abs() < 1e-9 && (ry - 174.72).abs() < 1e-9);
        let (px, py) = field_radii(336.0, 920.0);
        assert!((px - 174.72).abs() < 1e-9 && (py - 533.6).abs() < 1e-9, "portrait is render 01 turned");
        let (sx, sy) = field_radii(600.0, 600.0);
        assert!((sx - 330.0).abs() < 1e-9 && (sy - 330.0).abs() < 1e-9);
        assert_eq!(field_radii(3840.0, 2160.0), (640.0, 640.0));
    }

    #[test]
    fn title_steps_and_hysteresis() {
        assert_eq!(title_win(336.0, None), 44, "render 01, exactly");
        assert_eq!(title_win(200.0, None), 36);
        assert_eq!(title_win(420.0, None), 48);
        assert_eq!(title_win(600.0, None), 52);
        assert_eq!(title_win(665.0, None), 56);
        assert_eq!(title_win(2000.0, None), 56);
        for (s, from, to) in [(207.0, 36, 40), (288.0, 40, 44), (390.0, 44, 48), (515.0, 48, 52), (665.0, 52, 56)] {
            assert_eq!(title_win(s - 3.0, None), from, "below {s}");
            assert_eq!(title_win(s + 1.0, None), to, "above {s}");
        }
        // Hysteresis: 44 survives a little past the 46 boundary, 48 a little below it.
        let v = |s: f64| 44.0 * (s / 336.0f64).powf(0.3);
        let s_up = (1..2000).map(f64::from).find(|&s| v(s) > 46.0).unwrap();
        assert_eq!(title_win(s_up, Some(44)), 44);
        assert_eq!(title_win(s_up, None), 48);
        assert_eq!(title_win(s_up, Some(48)), 48);
    }

    #[test]
    fn title_width_guard_steps_down() {
        // "Release" is ≈ 156 wide at 44 and scales with the size.
        let release = |size: f64| 156.0 * size / 44.0;
        let t = title_size(920.0, 336.0, 1.0, None, release);
        assert_eq!(t.size, Some(44.0));
        assert!((t.k() - 1.0).abs() < 1e-12);
        let narrow = title_size(240.0, 336.0, 1.0, None, release);
        assert_eq!(narrow.size, Some(40.0), "240 − 90 = 150 holds Release at 40");
        assert_eq!(title_size(150.0, 336.0, 1.0, None, release).size, None);
        assert_eq!(title_size(920.0, 336.0, 1.5, None, release).size, Some(52.0));
        assert_eq!(title_baselines(44.0), (6.0, 34.0));
    }

    #[test]
    fn halftone_and_text_scaling() {
        assert_eq!(halftone_pitch(920.0, 336.0), 6.0);
        assert_eq!(halftone_pitch(1920.0, 1080.0), 11.0);
        assert_eq!(halftone_pitch(3840.0, 2160.0), 12.0);
        assert_eq!(halftone_pitch(10.0, 10.0), 6.0);
        for (base, a, b) in [(11.0, 16.5, 25.0), (14.0, 21.0, 31.5), (15.0, 22.5, 34.0), (16.0, 24.0, 36.0)] {
            assert_eq!(text_size(base, 1.0), base);
            assert_eq!(text_size(base, 1.5), a);
            assert_eq!(text_size(base, 2.25), b);
        }
        assert_eq!(line_box(11.0), 14.0);
        assert_eq!(line_box(16.0), 20.0);
        assert_eq!(label_baseline(1.0), 22.0);
        assert_eq!(second_line_gap(1.0), 18.0);
        for (s, px) in [(1.0, 1.0), (1.25, 1.0), (1.5, 1.0), (1.75, 2.0), (2.0, 2.0), (2.5, 2.0), (3.0, 3.0)] {
            assert_eq!(hairline_px(s), px, "scale {s}");
        }
    }

    fn metrics(w: f64, h: f64) -> FullLabelMetrics {
        FullLabelMetrics {
            w,
            h,
            name: 110.0,
            name10: 80.0,
            sizes: 135.0,
            after: 51.0,
            pct: 34.0,
            gap: 17.0,
            line: 43.0,
            block: 61.0,
        }
    }

    #[test]
    fn full_label_takes_tighter_forms_as_the_tile_narrows() {
        use FullLabelForm::*;
        let f = |w: f64, h: f64, cur: Option<FullLabelForm>| full_label_form(&metrics(w, h), cur, OneLine);
        let one = 110.0 + 135.0 + 34.0 + 34.0 + 40.0;
        assert_eq!(f(one, 336.0, None), OneLine);
        assert_eq!(f(one - 1.0, 336.0, None), TwoLines);
        assert_eq!(f(200.0, 336.0, None), After);
        assert_eq!(f(145.0, 336.0, None), Truncated, "after + status need 102 of 105");
        assert_eq!(f(141.0, 336.0, None), Status);
        assert_eq!(f(100.0, 336.0, None), Status);
        assert_eq!(f(73.0, 336.0, None), Hidden);
        assert_eq!(f(one, 50.0, None), OneLine);
        assert_eq!(f(200.0, 50.0, None), Status);
        assert_eq!(f(one, 42.0, None), Hidden);
        // Hysteresis: back to one line only with 8 px to spare.
        assert_eq!(f(one + 4.0, 336.0, Some(TwoLines)), TwoLines);
        assert_eq!(f(one + 8.0, 336.0, Some(TwoLines)), OneLine);
        // A form meeting the chrome hands over to the next one.
        assert_eq!(full_label_form(&metrics(one, 336.0), None, TwoLines), TwoLines);
        assert_eq!(OneLine.next(), TwoLines);
        assert_eq!(Hidden.next(), Hidden);
    }

    #[test]
    fn percent_and_band_forms() {
        assert!(percent_labels_fit(54.0, 41.0, 42.0, 22.0, 10.0, None));
        assert!(!percent_labels_fit(53.0, 41.0, 42.0, 22.0, 10.0, None));
        assert!(!percent_labels_fit(60.0, 41.0, 42.0, 22.0, 10.0, Some(false)));
        assert!(percent_labels_fit(62.0, 49.0, 42.0, 22.0, 10.0, Some(false)));
        let m = BandLabelWidths { title: 90.0, pct: 34.0, second: 34.0, gap: 17.0 };
        let f = |w, h, prev| band_label_form(w, h, &m, 22.0, 18.0, 11.0, prev, BandLabelForm::TwoLines);
        assert_eq!(f(130.0, 336.0, None), BandLabelForm::TwoLines);
        assert_eq!(f(129.0, 336.0, None), BandLabelForm::Hidden);
        assert_eq!(f(181.0, 50.0, None), BandLabelForm::OneLine);
        assert_eq!(f(181.0, 29.0, None), BandLabelForm::Hidden);
        assert_eq!(f(134.0, 336.0, Some(BandLabelForm::Hidden)), BandLabelForm::Hidden);
        assert_eq!(f(138.0, 336.0, Some(BandLabelForm::Hidden)), BandLabelForm::TwoLines);
    }

    #[test]
    fn chrome_zones_cover_the_entire_status_bar() {
        for touch in [false, true] {
            let h = crate::ui::chrome::HitParams { touch, ..crate::ui::chrome::HitParams::MOUSE }.strip_height();
            for x in [5.0, 460.0, 890.0] {
                assert!(meets_chrome(Rect::new(x, h - 1.0, 8.0, 3.0), 920.0, touch));
                assert!(!meets_chrome(Rect::new(x, h, 8.0, 3.0), 920.0, touch));
            }
        }
    }
}
