//! Window placement and compartment layout. Text scaling and measured row widths
//! determine the height, inset and row arrangement (R0-R6).

use super::Rect;
use super::labels::{line_box, text_size};

/// Smallest window (logical) the OS is asked to allow.
pub const WINDOW_MIN: (f64, f64) = (360.0, 200.0);
/// First-run window at the reference size.
pub const WINDOW_REF: (f64, f64) = (920.0, 336.0);
/// Room kept between a first-run window and the work-area edges.
pub const WORK_MARGIN: f64 = 48.0;
/// The drag strip; an inset slab never yields below it.
pub const STRIP: f64 = 32.0;
/// Smallest inset slab while the compartment can still show its header and first row.
pub const SLAB_FLOOR_MIN: f64 = 120.0;
/// Measure the rows keep on wide windows (the render composition).
pub const MEASURE_MIN: f64 = 880.0;
/// Compartment side padding.
pub const PAD_X: f64 = 20.0;
/// Column gap of R0 and of the one-line filter row.
pub const GAP_WIDE: f64 = 45.0;
/// Column gap from R1 on.
pub const GAP_TIGHT: f64 = 30.0;
/// Gap between strip options and between tabs.
pub const STRIP_GAP: f64 = 20.0;
/// A less compressed rung returns only with this much to spare.
pub const RUNG_HYSTERESIS: f64 = 8.0;

/// How the OS currently holds the window, re-derived on every resize.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WindowMode {
    #[default]
    Normal,
    /// Snapped or tiled.
    Arranged,
    Maximized,
    FullScreen,
}

impl WindowMode {
    /// The frame is fixed: the compartment insets instead of growing the window.
    pub fn fixed_frame(self) -> bool {
        !matches!(self, WindowMode::Normal)
    }

    /// Edges can be dragged to resize.
    pub fn resizable(self) -> bool {
        matches!(self, WindowMode::Normal | WindowMode::Arranged)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            WindowMode::Normal => "normal",
            WindowMode::Arranged => "arranged",
            WindowMode::Maximized => "maximized",
            WindowMode::FullScreen => "fullscreen",
        }
    }
}

/// First-run window in `work` (logical): `w = min(920, work.w − 48)`,
/// `h = clamp(round(w·336/920), 200, work.h − 48)`, centred horizontally, 40 % down.
pub fn default_window_rect(work: Rect) -> Rect {
    let (ww, wh) = (f64::from(work.w), f64::from(work.h));
    let w = WINDOW_REF.0.min(ww - WORK_MARGIN).max(WINDOW_MIN.0);
    let h = (w * WINDOW_REF.1 / WINDOW_REF.0).round().min(wh - WORK_MARGIN).max(WINDOW_MIN.1);
    let x = f64::from(work.x) + ((ww - w) / 2.0).round();
    let y = f64::from(work.y) + (0.4 * (wh - h)).round();
    Rect::new(x as f32, y as f32, w as f32, h as f32)
}

/// A remembered window rect restored into `work`: kept when at least half of it lies inside the
/// work area (then moved fully inside), else centred as [`default_window_rect`] places it; the
/// size is clamped to the work area and never below the minimum.
pub fn restore_rect(saved: Rect, work: Rect) -> Rect {
    let w = saved.w.min(work.w).max(WINDOW_MIN.0 as f32);
    let h = saved.h.min(work.h).max(WINDOW_MIN.1 as f32);
    let inside = saved.intersection(work);
    let area = f64::from(saved.w.max(1.0)) * f64::from(saved.h.max(1.0));
    let (x, y) = if f64::from(inside.w) * f64::from(inside.h) >= 0.5 * area {
        (saved.x, saved.y)
    } else {
        let d = default_window_rect(work);
        (work.x + ((work.w - w) / 2.0).round(), d.y)
    };
    let x = x.min(work.right() - w).max(work.x);
    let y = y.min(work.bottom() - h).max(work.y);
    Rect::new(x, y, w, h)
}

/// Slab floor an inset keeps: `F = max(120, 52 + 2·lb_body)` (strip 32 + the two-line label
/// block + 20): 120 up to t = 1.5, 138 at t = 2.25.
pub fn slab_floor(t: f64) -> f64 {
    SLAB_FLOOR_MIN.max(52.0 + 2.0 * line_box(text_size(15.0, t)))
}

/// How the compartment is presented.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PlanKind {
    /// The window grows down by `H_c`.
    Grow,
    /// The window grows by `H_c` and moves up by the overflow.
    GrowUp,
    /// The window fills the work area's height; the rest is inset.
    FillThenInset,
    /// The window keeps its frame; the slab yields.
    Inset,
}

/// Target window frame and the split of its height between slab and compartment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompartmentPlan {
    pub kind: PlanKind,
    /// Window frame to reach (logical, work-area coordinates).
    pub frame: Rect,
    pub slab_h: f32,
    /// Compartment height shown below the slab (`frame.h − slab_h`).
    pub shown_h: f32,
    /// Fewer than all rows fit: the compartment pages them with `+N`.
    pub paging: bool,
}

/// Presentation of a compartment `h_c` tall for a window whose current frame is `window` (its
/// height is the slab height `slab_h` in Grow; the whole window in a fixed frame).
///
/// - `mode.fixed_frame()` → Inset: slab `H − H_c`, never below `min(H, F)`, except that it
///   yields down to 32 when the compartment could not otherwise show `h_min` (its header and
///   first row); whatever still does not fit pages.
/// - Otherwise Grow with overflow `o = bottom + H_c − work.bottom`: `o ≤ 0` grows down; else
///   grows and moves up while the top stays inside the work area; else fills the work area's
///   height and insets the rest. `work = None` (Wayland) requests Grow.
pub fn compartment_plan(
    window: Rect,
    work: Option<Rect>,
    mode: WindowMode,
    h_c: f32,
    h_min: f32,
    floor: f32,
) -> CompartmentPlan {
    let h_c = h_c.max(0.0);
    let h_min = h_min.clamp(0.0, h_c);
    let inset = |frame: Rect, kind: PlanKind| {
        let hh = frame.h.max(0.0);
        let keep = hh.min(floor);
        let mut slab = (hh - h_c).max(keep);
        if hh - slab < h_min {
            slab = (hh - h_min).max(STRIP as f32).min(slab).min(hh);
        }
        let shown = hh - slab;
        CompartmentPlan { kind, frame, slab_h: slab, shown_h: shown, paging: shown < h_c }
    };
    if mode.fixed_frame() {
        return inset(window, PlanKind::Inset);
    }
    let grown = Rect::new(window.x, window.y, window.w, window.h + h_c);
    let grow =
        |frame: Rect, kind: PlanKind| CompartmentPlan { kind, frame, slab_h: window.h, shown_h: h_c, paging: false };
    let Some(work) = work else {
        return grow(grown, PlanKind::Grow);
    };
    let o = window.bottom() + h_c - work.bottom();
    if o <= 0.0 {
        return grow(grown, PlanKind::Grow);
    }
    if window.y - o >= work.y {
        return grow(Rect::new(window.x, window.y - o, window.w, grown.h), PlanKind::GrowUp);
    }
    let filled = Rect::new(window.x, work.y, window.w, work.h);
    let mut plan = inset(filled, PlanKind::FillThenInset);
    // Filling the height never shrinks the slab below what it had.
    if plan.slab_h < window.h.min(work.h) && work.h - window.h.min(work.h) >= h_min {
        plan.slab_h = window.h.min(work.h);
        plan.shown_h = work.h - plan.slab_h;
        plan.paging = plan.shown_h < h_c;
    }
    plan
}

/// Window frame after the compartment closes: back to `slab_h` tall, at the top captured on
/// open unless the user moved the window meanwhile (> 1 px).
pub fn close_frame(frame: Rect, slab_h: f32, open_top: f32, opened_at: f32) -> Rect {
    let moved = (frame.y - opened_at).abs() > 1.0;
    Rect::new(frame.x, if moved { frame.y } else { open_top }, frame.w, slab_h)
}

/// Which compartment is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Scope {
    Session,
    File,
    Filter,
    Global,
}

/// Line-box growth at text scale `t` over t = 1: (label 11 → 14, value 16 → 20).
fn growth(t: f64) -> (f64, f64) {
    (line_box(text_size(11.0, t)) - 14.0, line_box(text_size(16.0, t)) - 20.0)
}

/// Height of a session or file compartment: `84 + 34·[header on its own line] + 63·(rows − 1)`
/// at t = 1; the header line grows by the label line box, each row by label + value.
pub fn session_height(t: f64, header_own_line: bool, rows: u32) -> f64 {
    let (dl, dv) = growth(t);
    let row = dl + dv;
    84.0 + row + if header_own_line { 34.0 + dl } else { 0.0 } + f64::from(rows.max(1) - 1) * (63.0 + row)
}

/// Height of the global compartment: `145 + 29·[tabs on their own line] + 63·(rows − 1)` at t = 1.
pub fn global_height(t: f64, tabs_own_line: bool, rows: u32) -> f64 {
    let (dl, dv) = growth(t);
    let row = dl + dv;
    145.0 + dl + row + if tabs_own_line { 29.0 + dl } else { 0.0 } + f64::from(rows.max(1) - 1) * (63.0 + row)
}

/// Height of the filter compartment: the 45 filter row over render 11's 39 one-line session row
/// while it fits, else over the session compartment.
pub fn filter_height(t: f64, one_line: bool, session: f64) -> f64 {
    let (_, dv) = growth(t);
    45.0 + dv + if one_line { 39.0 + dv } else { session }
}

/// Measured widths of one parameter column (logical px at the active text size).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ParamWidths {
    /// The label (label style).
    pub label: f64,
    /// The value: plain, or an enum's widest option when it cycles (it never moves the row).
    pub value: f64,
    /// Width of an option strip including the 20 px gaps, when the enum gets a strip.
    pub strip: Option<f64>,
}

impl ParamWidths {
    /// Column width: the wider of the label and the value (the strip when `strip`). R6 caps the
    /// label and a cycling value at `cap` (they middle-truncate); a strip never truncates.
    fn column(&self, strip: bool, cap: f64) -> f64 {
        match (strip, self.strip) {
            (true, Some(s)) => self.label.min(cap).max(s),
            _ => self.label.min(cap).max(self.value.min(cap)),
        }
    }
}

/// Measured contents of a scope.
#[derive(Clone, Debug, PartialEq)]
pub struct ScopeWidths {
    pub scope: Scope,
    /// The header: title + 20 + `Reset`/`Inherit` (+ 20 + `Download` in the mirror). The global
    /// header always has a line of its own.
    pub header: f64,
    /// `Apply · {n} files` when shown: it ends the param row in R0-R2 and the header line from
    /// R3 on (and always in the global scope), so it never adds a row.
    pub apply: Option<f64>,
    pub params: Vec<ParamWidths>,
}

impl ScopeWidths {
    /// The header (and `Apply`) share the param row at `rung`.
    fn header_in_row(&self, rung: Rung) -> bool {
        self.scope != Scope::Global && !rung.header_own_line()
    }

    /// Width of one row of `cols` at `gap`, with the header before it and `Apply` after it when
    /// they share the row: the items' widths summed left to right, plus a gap between items.
    fn row_width(&self, cols: &[f64], gap: f64, header: bool) -> f64 {
        let mut sum = 0.0;
        let mut items = 0usize;
        if header {
            sum += self.header;
            items += 1;
        }
        for &c in cols {
            sum += c;
            items += 1;
        }
        if header && let Some(a) = self.apply {
            sum += a;
            items += 1;
        }
        if items == 0 { 0.0 } else { sum + gap * (items - 1) as f64 }
    }
}

/// Row layouts, least compressed first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Rung {
    R0 = 0,
    R1 = 1,
    R2 = 2,
    R3 = 3,
    R4 = 4,
    R5 = 5,
    R6 = 6,
}

impl Rung {
    pub const ALL: [Rung; 7] = [Rung::R0, Rung::R1, Rung::R2, Rung::R3, Rung::R4, Rung::R5, Rung::R6];

    /// Column gap.
    pub fn gap(self) -> f64 {
        if self == Rung::R0 { GAP_WIDE } else { GAP_TIGHT }
    }

    /// The header takes a line of its own (the global header always does).
    pub fn header_own_line(self) -> bool {
        self >= Rung::R3
    }

    /// Budgeted strips stay strips (R2 and R4 collapse them; R5 and R6 decide per row).
    fn strips(self) -> bool {
        matches!(self, Rung::R0 | Rung::R1 | Rung::R3)
    }
}

/// The rows of a compartment at one rung.
#[derive(Clone, Debug, PartialEq)]
pub struct RungLayout {
    pub rung: Rung,
    /// Parameter index ranges, one per row, in order (one empty row without params).
    pub rows: Vec<std::ops::Range<usize>>,
    /// Per parameter: drawn as a strip.
    pub strips: Vec<bool>,
    /// Per parameter: column width (R6: label and value capped at `Wc`).
    pub columns: Vec<f64>,
    pub gap: f64,
    /// Widest row, header and `Apply` included when they share it (R0-R2).
    pub width: f64,
    /// `Wm = min(Wc, max(880, w_R0))`: rows lay out in it from the left inset.
    pub measure: f64,
}

impl RungLayout {
    pub fn header_own_line(&self, scope: Scope) -> bool {
        scope == Scope::Global || self.rung.header_own_line()
    }

    /// Height of the compartment at text scale `t` (global: `tabs_own_line` adds the tabs line).
    pub fn height(&self, scope: Scope, t: f64, tabs_own_line: bool) -> f64 {
        let rows = self.rows.len().max(1) as u32;
        match scope {
            Scope::Global => global_height(t, tabs_own_line, rows),
            _ => session_height(t, self.rung.header_own_line(), rows),
        }
    }
}

/// `Σ cols` left to right plus `gap` between columns.
fn cols_width(cols: &[f64], gap: f64) -> f64 {
    if cols.is_empty() { 0.0 } else { cols.iter().sum::<f64>() + gap * (cols.len() - 1) as f64 }
}

/// Fewest ordered rows of `cols` within `wc` (greedy is optimal for ordered rows), or `None`
/// when one column alone is wider.
fn fewest_rows(cols: &[f64], gap: f64, wc: f64) -> Option<usize> {
    let mut rows = 1;
    let mut run: Option<f64> = None;
    for &c in cols {
        if c > wc {
            return None;
        }
        run = match run {
            None => Some(c),
            Some(r) if r + gap + c <= wc => Some(r + gap + c),
            Some(_) => {
                rows += 1;
                Some(c)
            }
        };
    }
    Some(rows)
}

/// Every split of `0..n` into exactly `rows` contiguous non-empty ranges, as the end of each
/// range, in lexicographic order (shortest first row first).
fn splits(n: usize, rows: usize, mut visit: impl FnMut(&[usize])) {
    fn rec(start: usize, n: usize, left: usize, cuts: &mut Vec<usize>, visit: &mut dyn FnMut(&[usize])) {
        if left == 1 {
            cuts.push(n);
            visit(cuts);
            cuts.pop();
            return;
        }
        for end in start + 1..=n - (left - 1) {
            cuts.push(end);
            rec(end, n, left - 1, cuts, visit);
            cuts.pop();
        }
    }
    if rows == 0 || rows > n {
        return;
    }
    let mut cuts = Vec::with_capacity(rows);
    rec(0, n, rows, &mut cuts, &mut visit);
}

/// A row split of R5/R6.
struct Split {
    rows: Vec<std::ops::Range<usize>>,
    strips: Vec<bool>,
    kept: usize,
    widest: f64,
}

/// R5 (`cap` infinite) and R6 (`cap = wc`): params in order, split into the fewest rows that fit
/// `wc` with every enum cycling; within each row the budgeted strips return in order wherever
/// the row still fits with them. Of the splits, the one keeping the most strips, then the
/// narrowest widest row; ties go to the split whose earlier rows are fuller (as text wraps).
/// `None` when one column alone is wider than `wc`.
fn split_rows(params: &[ParamWidths], wc: f64, cap: f64) -> Option<Split> {
    let n = params.len();
    let cycles: Vec<f64> = params.iter().map(|p| p.column(false, cap)).collect();
    let rows = fewest_rows(&cycles, GAP_TIGHT, wc)?;
    let mut best: Option<Split> = None;
    splits(n, rows, |cuts| {
        let mut ranges = Vec::with_capacity(cuts.len());
        let mut strips = vec![false; n];
        let (mut kept, mut widest, mut start) = (0usize, 0.0f64, 0usize);
        for &end in cuts {
            let mut cols: Vec<f64> = cycles[start..end].to_vec();
            if cols_width(&cols, GAP_TIGHT) > wc {
                return;
            }
            for i in start..end {
                if params[i].strip.is_none() {
                    continue;
                }
                let mut trial = cols.clone();
                trial[i - start] = params[i].column(true, cap);
                if cols_width(&trial, GAP_TIGHT) <= wc {
                    cols = trial;
                    strips[i] = true;
                    kept += 1;
                }
            }
            widest = widest.max(cols_width(&cols, GAP_TIGHT));
            ranges.push(start..end);
            start = end;
        }
        let better = match &best {
            None => true,
            Some(b) => kept > b.kept || (kept == b.kept && widest <= b.widest + 1e-9),
        };
        if better {
            best = Some(Split { rows: ranges, strips, kept, widest });
        }
    });
    best
}

/// The first rung whose rows all fit `wc = W − 40`; a less compressed rung than
/// `current` needs 8 px to spare (`width + 8 ≤ wc`). The global scope skips R3 and R4: its
/// header always has a line of its own, so they would repeat R1 and R2. R6 always lays out.
pub fn rung_layout(s: &ScopeWidths, wc: f64, current: Option<Rung>) -> RungLayout {
    const UNCAPPED: f64 = f64::INFINITY;
    let n = s.params.len();
    let budget: Vec<bool> = s.params.iter().map(|p| p.strip.is_some()).collect();
    let r0: Vec<f64> = s.params.iter().map(|p| p.column(p.strip.is_some(), UNCAPPED)).collect();
    let natural = s.row_width(&r0, GAP_WIDE, s.header_in_row(Rung::R0));
    let measure = wc.min(MEASURE_MIN.max(natural));
    let one_row = |rung: Rung, layout: (Vec<bool>, Vec<f64>, f64)| RungLayout {
        rung,
        rows: std::iter::once(0..n).collect(),
        strips: layout.0,
        columns: layout.1,
        gap: rung.gap(),
        width: layout.2,
        measure,
    };
    let split = |rung: Rung, sp: Split, cap: f64| RungLayout {
        rung,
        columns: s.params.iter().zip(&sp.strips).map(|(p, &st)| p.column(st, cap)).collect(),
        rows: if n == 0 { std::iter::once(0..0).collect() } else { sp.rows },
        strips: sp.strips,
        gap: GAP_TIGHT,
        width: sp.widest,
        measure,
    };
    for rung in Rung::ALL {
        if s.scope == Scope::Global && matches!(rung, Rung::R3 | Rung::R4) {
            continue;
        }
        let spare = if current.is_some_and(|c| rung < c) { RUNG_HYSTERESIS } else { 0.0 };
        match rung {
            Rung::R5 => {
                if let Some(sp) = split_rows(&s.params, wc, UNCAPPED)
                    && sp.widest + spare <= wc
                {
                    return split(rung, sp, UNCAPPED);
                }
            }
            Rung::R6 => {
                let sp = split_rows(&s.params, wc.max(0.0), wc.max(0.0)).unwrap_or(Split {
                    rows: (0..n).map(|i| i..i + 1).collect(),
                    strips: vec![false; n],
                    kept: 0,
                    widest: wc.max(0.0),
                });
                return split(rung, sp, wc.max(0.0));
            }
            _ => {
                let strips: Vec<bool> = budget.iter().map(|&b| b && rung.strips()).collect();
                let cols: Vec<f64> = s.params.iter().zip(&strips).map(|(p, &st)| p.column(st, UNCAPPED)).collect();
                let width = s.row_width(&cols, rung.gap(), s.header_in_row(rung));
                if width + spare <= wc {
                    return one_row(rung, (strips, cols, width));
                }
            }
        }
    }
    unreachable!("R6 always lays out")
}

/// How the global tabs sit, roomiest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TabsForm {
    /// Beside the title.
    Beside = 0,
    /// On a line of their own under the title (+29, `hairline_1` rule below).
    OwnLine = 1,
    /// On their own line: the run of tabs that fits around the active one, then `+N`.
    Paged = 2,
}

/// Global tabs.
#[derive(Clone, Debug, PartialEq)]
pub struct TabsLayout {
    pub form: TabsForm,
    /// Indices of the shown tabs, in order.
    pub shown: Vec<usize>,
    /// Hidden tabs, counted by the trailing `+N`.
    pub hidden: usize,
}

impl TabsLayout {
    pub fn own_line(&self) -> bool {
        self.form != TabsForm::Beside
    }
}

/// Global tabs: beside the header (`header + 45 + tabs ≤ wc`), else on a line of their own, else
/// paged: the run of neighbouring tabs that holds the active one (growing right first, then
/// left) within `wc − 20 − more`, then `+N`. `tabs` are the tab widths and `more` the width of
/// the `+N` reference. A roomier form than `current` returns only with 8 px to spare.
pub fn tabs_layout(
    header: f64,
    tabs: &[f64],
    active: usize,
    wc: f64,
    more: f64,
    current: Option<TabsForm>,
) -> TabsLayout {
    if tabs.is_empty() {
        return TabsLayout { form: TabsForm::Beside, shown: Vec::new(), hidden: 0 };
    }
    let total = cols_width(tabs, STRIP_GAP);
    let spare = |f: TabsForm| if current.is_some_and(|c| f < c) { RUNG_HYSTERESIS } else { 0.0 };
    if header + GAP_WIDE + total + spare(TabsForm::Beside) <= wc {
        return TabsLayout { form: TabsForm::Beside, shown: (0..tabs.len()).collect(), hidden: 0 };
    }
    if total + spare(TabsForm::OwnLine) <= wc {
        return TabsLayout { form: TabsForm::OwnLine, shown: (0..tabs.len()).collect(), hidden: 0 };
    }
    let room = wc - STRIP_GAP - more;
    let active = active.min(tabs.len() - 1);
    let (mut from, mut to, mut w) = (active, active + 1, tabs[active]);
    loop {
        if to < tabs.len() && w + STRIP_GAP + tabs[to] <= room {
            w += STRIP_GAP + tabs[to];
            to += 1;
        } else if from > 0 && w + STRIP_GAP + tabs[from - 1] <= room {
            from -= 1;
            w += STRIP_GAP + tabs[from];
        } else {
            break;
        }
    }
    TabsLayout { form: TabsForm::Paged, shown: (from..to).collect(), hidden: tabs.len() - (to - from) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORK: Rect = Rect::new(0.0, 0.0, 1920.0, 1032.0);

    #[test]
    fn first_run_window() {
        assert_eq!(default_window_rect(WORK), Rect::new(500.0, 278.0, 920.0, 336.0));
        let small = Rect::new(0.0, 0.0, 800.0, 552.0);
        let r = default_window_rect(small);
        assert_eq!((r.w, r.h), (752.0, 275.0));
        let tiny = Rect::new(0.0, 0.0, 300.0, 200.0);
        let r = default_window_rect(tiny);
        assert_eq!((r.w, r.h), (360.0, 200.0), "never below the minimum");
    }

    #[test]
    fn restored_rects_stay_reachable() {
        let saved = Rect::new(100.0, 100.0, 920.0, 336.0);
        assert_eq!(restore_rect(saved, WORK), saved);
        let off = Rect::new(1700.0, 900.0, 920.0, 336.0);
        let r = restore_rect(off, WORK);
        assert!(r.x >= 0.0 && r.right() <= 1920.0 && r.bottom() <= 1032.0);
        assert_eq!((r.w, r.h), (920.0, 336.0));
        let partly = Rect::new(1200.0, 100.0, 920.0, 336.0);
        assert_eq!(restore_rect(partly, WORK).x, 1000.0, "more than half inside: moved fully in");
        let huge = Rect::new(0.0, 0.0, 4000.0, 3000.0);
        assert_eq!(restore_rect(huge, WORK), WORK);
    }

    #[test]
    fn slab_floor_follows_the_body_line_box() {
        assert_eq!(slab_floor(1.0), 120.0);
        assert_eq!(slab_floor(1.5), 120.0);
        assert_eq!(slab_floor(2.25), 138.0);
        assert_eq!(slab_floor(3.0), 52.0 + 2.0 * 56.0);
    }

    #[test]
    fn plans_from_the_acceptance_matrix() {
        let w = |top: f32| Rect::new(500.0, top, 920.0, 336.0);
        let p = compartment_plan(w(600.0), Some(WORK), WindowMode::Normal, 84.0, 84.0, 120.0);
        assert_eq!(p.kind, PlanKind::Grow);
        assert_eq!((p.frame.y, p.frame.h, p.slab_h, p.shown_h), (600.0, 420.0, 336.0, 84.0));
        let p = compartment_plan(w(700.0), Some(WORK), WindowMode::Normal, 84.0, 84.0, 120.0);
        assert_eq!(p.kind, PlanKind::GrowUp);
        assert_eq!((p.frame.y, p.frame.h), (612.0, 420.0));
        assert_eq!(close_frame(p.frame, 336.0, 700.0, 612.0).y, 700.0, "returns to 700 on close");
        assert_eq!(close_frame(Rect::new(500.0, 400.0, 920.0, 420.0), 336.0, 700.0, 612.0).y, 400.0);
        let max = Rect::new(0.0, 0.0, 1920.0, 1032.0);
        let p = compartment_plan(max, Some(WORK), WindowMode::Maximized, 84.0, 84.0, 120.0);
        assert_eq!((p.kind, p.slab_h, p.paging), (PlanKind::Inset, 948.0, false));
        // Global in a 426 × 216 Arranged window: the floor yields so the one row shows.
        let arranged = Rect::new(0.0, 0.0, 426.0, 216.0);
        let p = compartment_plan(arranged, Some(WORK), WindowMode::Arranged, 174.0, 174.0, 120.0);
        assert_eq!((p.slab_h, p.shown_h, p.paging), (42.0, 174.0, false));
        // Without the exception the floor holds and the rest pages.
        let p = compartment_plan(arranged, Some(WORK), WindowMode::Arranged, 300.0, 174.0, 120.0);
        assert_eq!((p.slab_h, p.shown_h, p.paging), (42.0, 174.0, true));
        let p = compartment_plan(Rect::new(0.0, 0.0, 800.0, 600.0), None, WindowMode::Maximized, 300.0, 120.0, 120.0);
        assert_eq!((p.slab_h, p.shown_h, p.paging), (300.0, 300.0, false));
        let p = compartment_plan(Rect::new(0.0, 0.0, 800.0, 400.0), None, WindowMode::Maximized, 330.0, 120.0, 120.0);
        assert_eq!((p.slab_h, p.shown_h, p.paging), (120.0, 280.0, true));
        // Unknown work area (Wayland): request Grow.
        let p = compartment_plan(w(900.0), None, WindowMode::Normal, 84.0, 84.0, 120.0);
        assert_eq!(p.kind, PlanKind::Grow);
        // Tall window on a short work area: fill, keep the slab, inset the rest.
        let tall = Rect::new(0.0, 40.0, 920.0, 960.0);
        let p = compartment_plan(tall, Some(WORK), WindowMode::Normal, 145.0, 145.0, 120.0);
        assert_eq!(p.kind, PlanKind::FillThenInset);
        assert_eq!((p.frame.y, p.frame.h, p.slab_h + p.shown_h), (0.0, 1032.0, 1032.0));
        assert!(p.slab_h >= 887.0);
        // Totality.
        for h in [0.0, 1.0, 31.0, 33.0, 200.0] {
            let p = compartment_plan(Rect::new(0.0, 0.0, 10.0, h), None, WindowMode::FullScreen, 500.0, 200.0, 120.0);
            assert!(p.slab_h >= 0.0 && p.shown_h >= 0.0 && (p.slab_h + p.shown_h - h).abs() < 1e-3);
        }
    }

    #[test]
    fn heights_at_text_scales() {
        assert_eq!(session_height(1.0, false, 1), 84.0);
        assert_eq!(session_height(1.0, true, 1), 118.0);
        assert_eq!(session_height(1.0, true, 2), 181.0);
        assert_eq!(global_height(1.0, false, 1), 145.0);
        assert_eq!(global_height(1.0, true, 1), 174.0);
        assert_eq!(global_height(1.0, true, 2), 237.0);
        assert_eq!(filter_height(1.0, true, 84.0), 84.0);
        assert_eq!(filter_height(1.0, false, 118.0), 163.0);
        // t = 1.5: label 16.5 → 21, value 24 → 30.
        assert_eq!(session_height(1.5, false, 1), 84.0 + 7.0 + 10.0);
        assert!(session_height(2.25, true, 3) > session_height(1.5, true, 3));
    }

    fn param(label: f64, value: f64, strip: Option<f64>) -> ParamWidths {
        ParamWidths { label, value, strip }
    }

    /// The images session: `INTENSITY` strip, `MAX SIZE`, `FORMAT` (7 options, cycling),
    /// `METADATA`, with widths that make R0 826 wide like the renders.
    fn images() -> ScopeWidths {
        ScopeWidths {
            scope: Scope::Session,
            header: 210.0,
            apply: None,
            params: vec![
                param(70.0, 70.0, Some(256.0)),
                param(60.0, 50.0, None),
                param(50.0, 50.0, None),
                param(70.0, 60.0, None),
            ],
        }
    }

    #[test]
    fn rungs_fall_in_order() {
        let s = images();
        let r0 = rung_layout(&s, 880.0, None);
        assert_eq!((r0.rung, r0.width, r0.measure), (Rung::R0, 826.0, 880.0));
        assert_eq!(r0.height(s.scope, 1.0, false), 84.0);
        assert_eq!(rung_layout(&s, 770.0, None).rung, Rung::R1);
        assert_eq!(rung_layout(&s, 600.0, None).rung, Rung::R2);
        let r3 = rung_layout(&s, 530.0, None);
        assert_eq!((r3.rung, r3.height(s.scope, 1.0, false)), (Rung::R3, 118.0));
        let r4 = rung_layout(&s, 520.0, None);
        assert_eq!((r4.rung, r4.height(s.scope, 1.0, false)), (Rung::R4, 118.0));
        let r5 = rung_layout(&s, 280.0, None);
        assert_eq!(r5.rung, Rung::R5);
        assert_eq!(r5.rows, vec![0..1, 1..4], "INTENSITY strip alone, then the rest");
        assert!(r5.strips[0]);
        assert_eq!(r5.height(s.scope, 1.0, false), 181.0);
        let r6 = rung_layout(&s, 40.0, None);
        assert_eq!(r6.rung, Rung::R6);
        assert!(r6.columns.iter().all(|&c| c <= 40.0), "R6 caps every column at Wc: {:?}", r6.columns);
        assert_eq!(r6.rows.len(), 4);
        // Hysteresis: R0 returns only with 8 px to spare.
        assert_eq!(rung_layout(&s, 830.0, Some(Rung::R1)).rung, Rung::R1);
        assert_eq!(rung_layout(&s, 834.0, Some(Rung::R1)).rung, Rung::R0);
        // Wide windows keep the render measure.
        assert_eq!(rung_layout(&s, 1880.0, None).measure, 880.0);
    }

    #[test]
    fn apply_counts_only_where_it_shares_the_row() {
        let mut s = images();
        s.apply = Some(120.0);
        // R0: 826 + 45 + 120.
        assert_eq!(rung_layout(&s, 991.0, None).width, 991.0);
        assert_eq!(rung_layout(&s, 990.0, None).rung, Rung::R1);
        // R3 puts Apply on the header line: the row is the params alone.
        assert_eq!(rung_layout(&s, 530.0, None).rung, Rung::R3);
        let mut g = images();
        g.scope = Scope::Global;
        g.apply = Some(120.0);
        let r = rung_layout(&g, 600.0, None);
        assert_eq!((r.rung, r.width), (Rung::R0, 571.0), "the global row is params only");
        // The global scope skips R3 and R4 (they would repeat R1 and R2).
        assert!(Rung::ALL.iter().all(|&c| !matches!(rung_layout(&g, 300.0, Some(c)).rung, Rung::R3 | Rung::R4)));
    }

    #[test]
    fn r5_ties_fill_earlier_rows_and_skip_overflowing_splits() {
        let p = |w: f64| param(50.0, w, None);
        let s = ScopeWidths { scope: Scope::Session, header: 900.0, apply: None, params: vec![p(100.0); 3] };
        let r = rung_layout(&s, 240.0, None);
        assert_eq!((r.rung, r.rows.clone()), (Rung::R5, vec![0..2, 2..3]), "ties fill earlier rows first");
        // A split whose first row keeps a strip but whose second row overflows is not a layout.
        let s = ScopeWidths {
            scope: Scope::Session,
            header: 900.0,
            apply: None,
            params: vec![param(50.0, 60.0, Some(200.0)), p(100.0), p(150.0)],
        };
        let r = rung_layout(&s, 240.0, None);
        assert_eq!((r.rung, r.rows.clone(), r.strips.clone()), (Rung::R5, vec![0..2, 2..3], vec![false; 3]));
    }

    #[test]
    fn tabs_overflow_into_plus_n() {
        let tabs = [40.0, 55.0, 40.0, 45.0, 45.0, 35.0, 40.0];
        let more = 26.0;
        let beside = tabs_layout(120.0, &tabs, 0, 880.0, more, None);
        assert!(!beside.own_line() && beside.hidden == 0);
        let own = tabs_layout(120.0, &tabs, 0, 430.0, more, None);
        assert!(own.form == TabsForm::OwnLine && own.hidden == 0);
        let cut = tabs_layout(120.0, &tabs, 0, 320.0, more, None);
        assert_eq!(
            (cut.form, cut.shown.clone(), cut.hidden),
            (TabsForm::Paged, vec![0, 1, 2, 3], 3),
            "[All] Images Docs Video +3"
        );
        let late = tabs_layout(120.0, &tabs, 6, 320.0, more, None);
        assert_eq!((late.shown.clone(), late.hidden), (vec![3, 4, 5, 6], 3), "the run holds the active tab");
        // A roomier form returns only with 8 px to spare.
        assert_eq!(tabs_layout(120.0, &tabs, 0, 425.0, more, Some(TabsForm::Paged)).form, TabsForm::Paged);
        assert_eq!(tabs_layout(120.0, &tabs, 0, 428.0, more, Some(TabsForm::Paged)).form, TabsForm::OwnLine);
        assert_eq!(tabs_layout(120.0, &[], 0, 10.0, more, None).shown, Vec::<usize>::new());
    }
}
