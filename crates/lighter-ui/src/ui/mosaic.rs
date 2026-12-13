//! Per-file and grouped mosaics for large batches.
//!
//! The model owns the file permutation (files ordered by band) that the GPU reduce pass reads,
//! the animated band rectangles, the aggregate labels and the hover readout. No per-file scene
//! nodes exist here: one band = one `MosaicBand`, whatever its file count.

use crate::measured::{format_size, format_transition};
use lighter_plugin_sdk::bytesize::{format_count_grouped, format_savings};

use crate::backend::{FileIndex, FileInfo, GroupSummary, Totals};
use crate::cells::{Cell, CellMirror, CellState, VALUE_ERROR};
use crate::layout::labels::BandLabelForm;
use crate::layout::{
    Band, BandInput, FillOrder, MosaicGeometry, OTHER_GROUP, Orientation, Point, PxRect, Rect, Tier, bands,
    mosaic_geometry,
};
use crate::motion::{Fade, SpringParams, SpringRect};
use crate::scene::{Layer, MosaicBand, MosaicDraw, Scene};
use crate::text::TextSystem;
use crate::theme::{Rgba, color, geometry, group_display_name, group_tint};

use super::label::{self, FormFade, Halo, LabelMetrics, LineWidths, Lines};

/// Rebuild cadence of the permutation while discovery keeps adding files.
const REBUILD_INTERVAL: f64 = 0.1;
/// The hover readout returns to the aggregate 400 ms after the pointer leaves.
pub const HOVER_LINGER: f64 = 0.4;
/// Lit files drawn square by square; a type with more lights its whole band instead.
pub const LIT_SQUARES_MAX: usize = 4096;
/// A type match brightens what it lights by this much.
pub const LIT_BRIGHTNESS: f32 = 1.25;

/// One group's files in the permutation: `count` slots from `first_slot`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct GroupSlot {
    group: u8,
    count: u64,
    first_slot: u32,
}

/// A band's mosaic geometry and the inputs it was computed from.
#[derive(Clone, Copy, Debug, PartialEq)]
struct GeometryCache {
    rect: PxRect,
    count: u64,
    scale_bits: u32,
    order: FillOrder,
    geometry: MosaicGeometry,
}

#[derive(Debug)]
struct BandAnim {
    group: u8,
    count: u64,
    first_slot: u32,
    /// Logical rect on the structure spring; at rest it maps back to the band's exact px.
    rect: SpringRect,
    geometry: Option<GeometryCache>,
    form: FormFade<BandLabelForm>,
    yield_fade: Fade,
}

impl BandAnim {
    fn px(&self, scale: f32) -> PxRect {
        Rect::from_array(self.rect.value()).to_px(scale)
    }

    /// Geometry for the band's current px rect, recomputed only when that rect, the count,
    /// the scale or the fill order changed.
    fn geometry(&mut self, scale: f32, order: FillOrder) -> MosaicGeometry {
        let rect = self.px(scale);
        let key = (rect, self.count, scale.to_bits(), order);
        match self.geometry {
            Some(c) if (c.rect, c.count, c.scale_bits, c.order) == key => c.geometry,
            _ => {
                let geometry = mosaic_geometry(rect, self.count, f64::from(scale), order);
                self.geometry = Some(GeometryCache { rect, count: self.count, scale_bits: key.2, order, geometry });
                geometry
            }
        }
    }
}

/// A hovered square and the files it summarises.
#[derive(Clone, Debug, PartialEq)]
pub struct HoverSquare {
    pub band: usize,
    pub rank: u32,
    pub files: Vec<FileIndex>,
    /// The drawn square, logical.
    pub rect: Rect,
}

#[derive(Debug)]
pub struct MosaicModel {
    perm: Vec<u32>,
    generation: u64,
    identity: bool,
    /// Groups in permutation order: by count (largest first), then id, so the groups that
    /// merge into "Other" are always one contiguous suffix.
    slots: Vec<GroupSlot>,
    built_len: usize,
    built_at: f64,
    bands: Vec<BandAnim>,
    orientation: Orientation,
    pub alpha: Fade,
    shimmer_time: f32,
    hover: Option<HoverSquare>,
    hover_text: Option<Lines>,
    /// The last hovered square and when the pointer left it (the readout lingers 400 ms).
    left: Option<(HoverSquare, f64)>,
    /// File → permutation slot, built on demand for the generation it names.
    inverse: Vec<u32>,
    inverse_generation: u64,
}

impl Default for MosaicModel {
    fn default() -> Self {
        MosaicModel::new()
    }
}

impl MosaicModel {
    pub fn new() -> MosaicModel {
        MosaicModel {
            perm: Vec::new(),
            generation: 0,
            identity: true,
            slots: Vec::new(),
            built_len: 0,
            built_at: f64::NEG_INFINITY,
            bands: Vec::new(),
            orientation: Orientation::Landscape,
            alpha: Fade::new(0.0),
            shimmer_time: 0.0,
            hover: None,
            hover_text: None,
            left: None,
            inverse: Vec::new(),
            inverse_generation: u64::MAX,
        }
    }

    pub fn clear(&mut self) {
        *self = MosaicModel { generation: self.generation + 1, ..MosaicModel::new() };
    }

    pub fn permutation(&self) -> (u64, &[u32]) {
        (self.generation, &self.perm)
    }

    /// File counts by group id.
    pub fn group_counts(&self) -> impl Iterator<Item = (u8, u64)> + '_ {
        self.slots.iter().map(|s| (s.group, s.count))
    }

    /// Order-independent digest of the group counts (part of the layout key).
    pub fn groups_hash(&self) -> u64 {
        self.slots.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, s| {
            (h ^ (u64::from(s.group) << 56 ^ s.count)).wrapping_mul(0x0100_0000_01b3)
        })
    }

    /// Recounts groups and rebuilds the permutation when the file count changed (throttled to
    /// 10 Hz during discovery; `force` for the first build). O(N), ~2 ms per million files.
    pub fn sync(&mut self, mirror: &CellMirror, now: f64, force: bool) -> bool {
        let len = mirror.len();
        if len == self.built_len || (!force && now - self.built_at < REBUILD_INTERVAL) {
            return false;
        }
        self.built_len = len;
        self.built_at = now;
        let mut counts = [0u64; 256];
        for c in mirror.cells() {
            counts[c.group() as usize] += 1;
        }
        let mut order: Vec<(u8, u64)> =
            counts.iter().enumerate().filter(|(_, n)| **n > 0).map(|(g, &n)| (g as u8, n)).collect();
        order.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        self.slots.clear();
        let mut acc = 0u32;
        for (g, n) in order {
            self.slots.push(GroupSlot { group: g, count: n, first_slot: acc });
            acc += n as u32;
        }
        self.identity = self.slots.len() <= 1;
        self.perm.clear();
        if !self.identity {
            let mut next: Vec<u32> = vec![0; 256];
            for s in &self.slots {
                next[s.group as usize] = s.first_slot;
            }
            self.perm.resize(len, 0);
            for (i, c) in mirror.cells().iter().enumerate() {
                let g = c.group() as usize;
                self.perm[next[g] as usize] = i as u32;
                next[g] += 1;
            }
        }
        self.generation += 1;
        true
    }

    /// The compact fallback for `n ≤ 100` files in a slab too small for tiles: one square per
    /// file in file order, tinted by the most common group. Bumps the generation only when
    /// the files changed.
    pub fn set_compact(&mut self, mirror: &CellMirror, n: usize) {
        let mut counts = [0u64; 256];
        for c in mirror.cells().iter().take(n) {
            counts[c.group() as usize] += 1;
        }
        let group = (0..=255u8).max_by_key(|&g| (counts[g as usize], std::cmp::Reverse(g))).unwrap_or(0);
        let slot = GroupSlot { group, count: n as u64, first_slot: 0 };
        if self.identity && self.slots == [slot] {
            return;
        }
        self.slots = vec![slot];
        self.identity = true;
        self.perm.clear();
        self.built_len = 0;
        self.generation += 1;
    }

    /// Lays out the bands for `area` (one band in MICRO_MOSAIC). Springs on count changes,
    /// snaps on window resize.
    pub fn layout(&mut self, area: Rect, scale: f32, orientation: Orientation, tier: Tier, snap: bool) {
        self.orientation = orientation;
        let area_px = area.to_px(scale);
        let targets: Vec<(Band, u32)> = if tier == Tier::Grouped {
            let inputs: Vec<BandInput> =
                self.slots.iter().map(|s| BandInput { group: s.group, count: s.count }).collect();
            bands(&inputs, area_px, f64::from(scale), orientation)
                .into_iter()
                .map(|b| {
                    let first = if b.group == OTHER_GROUP {
                        // The merged groups are the permutation's suffix after the kept ones.
                        let kept: u64 = self.slots.iter().map(|s| s.count).sum::<u64>() - b.count;
                        kept as u32
                    } else {
                        self.slots.iter().find(|s| s.group == b.group).map_or(0, |s| s.first_slot)
                    };
                    (b, first)
                })
                .collect()
        } else {
            let total: u64 = self.slots.iter().map(|s| s.count).sum();
            let group = self.slots.first().map_or(0, |s| s.group);
            vec![(Band { group, count: total, rect: area_px }, 0)]
        };
        let mut next = Vec::with_capacity(targets.len());
        for (b, first_slot) in targets {
            let target = b.rect.to_logical(scale).to_array();
            let existing = self.bands.iter().position(|a| a.group == b.group || tier != Tier::Grouped);
            let mut anim = match existing {
                Some(i) => self.bands.swap_remove(i),
                None => BandAnim {
                    group: b.group,
                    count: b.count,
                    first_slot,
                    rect: SpringRect::new(SpringParams::STRUCTURE, target),
                    geometry: None,
                    form: FormFade::default(),
                    yield_fade: label::yield_fade(),
                },
            };
            if snap {
                anim.rect.snap(target);
            } else {
                anim.rect.set_target(target);
            }
            anim.group = b.group;
            anim.count = b.count;
            anim.first_slot = first_slot;
            next.push(anim);
        }
        self.bands = next;
        self.hover = None;
    }

    pub fn step(&mut self, dt: f32, reduced: bool) {
        for b in &mut self.bands {
            b.rect.step_with(dt, reduced);
        }
    }

    pub fn is_animating(&self, now: f64) -> bool {
        self.alpha.is_animating(now)
            || self.left.as_ref().is_some_and(|(_, t)| now < t + HOVER_LINGER)
            || self.bands.iter().any(|b| {
                b.rect.value() != b.rect.target() || b.form.is_animating(now) || b.yield_fade.is_animating(now)
            })
    }

    /// Current (animated) rectangle of each band, for accessibility bounds.
    pub fn band_rects(&self) -> impl Iterator<Item = (u8, Rect)> + '_ {
        self.bands.iter().map(|b| (b.group, Rect::from_array(b.rect.value())))
    }

    /// Squares per band and files per square, for tests and diagnostics.
    pub fn geometries(&mut self, scale: f32) -> Vec<(u8, PxRect, MosaicGeometry)> {
        let order = FillOrder::for_orientation(self.orientation);
        self.bands.iter_mut().map(|b| (b.group, b.px(scale), b.geometry(scale, order))).collect()
    }

    /// Band under a device-pixel point: binary search over the band edges along the long axis.
    fn band_at(&self, x: f64, y: f64, scale: f32) -> Option<usize> {
        let along = |r: PxRect| match self.orientation {
            Orientation::Landscape => (r.x, r.right()),
            Orientation::Portrait => (r.y, r.bottom()),
        };
        let v = match self.orientation {
            Orientation::Landscape => x,
            Orientation::Portrait => y,
        };
        let i = self.bands.partition_point(|b| f64::from(along(b.px(scale)).1) <= v);
        (i < self.bands.len() && self.bands[i].px(scale).contains(x, y)).then_some(i)
    }

    /// Updates the hovered square from the pointer.
    pub fn set_pointer(&mut self, p: Option<Point>, scale: f32, now: f64, _reduced: bool) {
        let order = FillOrder::for_orientation(self.orientation);
        let mut found = None;
        if let Some(p) = p {
            let (x, y) = (f64::from(p.x * scale), f64::from(p.y * scale));
            if let Some(i) = self.band_at(x, y, scale) {
                let g = self.bands[i].geometry(scale, order);
                if let Some(rank) = g.square_at(x, y) {
                    let b = &self.bands[i];
                    let files = g
                        .files_of(rank, b.count)
                        .map(|k| {
                            let slot = u64::from(b.first_slot) + k;
                            if self.identity { slot as u32 } else { self.perm.get(slot as usize).copied().unwrap_or(0) }
                        })
                        .collect();
                    found = Some(HoverSquare { band: i, rank, files, rect: g.square_rect(rank, scale) });
                }
            }
        }
        match (&self.hover, &found) {
            (Some(a), Some(b)) if a.band == b.band && a.rank == b.rank => return,
            (None, None) => return,
            _ => {}
        }
        if found.is_some() {
            self.left = None;
            self.hover_text = None;
        } else if let Some(h) = self.hover.take() {
            self.left = Some((h, now));
        }
        self.hover = found;
    }

    pub fn hovered(&self) -> Option<&HoverSquare> {
        self.hover.as_ref()
    }

    /// Supplies the hover readout text (looked up by the caller from the backend).
    pub fn set_hover_text(&mut self, infos: &[FileInfo]) {
        if infos.is_empty() {
            return;
        }
        let bytes_in: u64 = infos.iter().map(|i| i.bytes_in).sum();
        let bytes_out: u64 = infos.iter().map(|i| i.bytes_out.unwrap_or(i.bytes_in)).sum();
        let title = if infos.len() == 1 {
            infos[0].name.clone()
        } else {
            format!("{} files", format_count_grouped(infos.len() as u64))
        };
        let any_done = infos.iter().any(|i| i.bytes_out.is_some());
        let sizes = if any_done { format_transition(bytes_in, bytes_out) } else { format_size(bytes_in) };
        let pct = if any_done { format_savings(bytes_in, bytes_out) } else { String::new() };
        self.hover_text = Some(Lines::new(title, sizes, pct));
    }

    pub fn needs_hover_text(&self) -> bool {
        self.hover.is_some() && self.hover_text.is_none()
    }

    pub fn tick(&mut self, now: f64, reduced: bool, working: bool, dt: f32) {
        if reduced {
            self.shimmer_time = 0.0;
        } else if working {
            self.shimmer_time += dt;
        }
        if let Some((_, t)) = self.left
            && now >= t + HOVER_LINGER
        {
            self.left = None;
            self.hover_text = None;
        }
    }

    /// The readout for the bottom-left slot while a square is hovered (or for 400 ms after):
    /// a stable key, the lines and the slot's area (the square's band in GROUPED).
    pub fn hover_label(&self, tier: Tier, slab: Rect, cells: &CellMirror) -> Option<(u64, Lines, Rect)> {
        let h = self.hover.as_ref().or(self.left.as_ref().map(|(h, _)| h))?;
        let mut lines = self.hover_text.clone()?;
        // A paused file can resume under a stationary pointer. Read the live
        // status without refetching file metadata or walking aggregate cells.
        if let [index] = h.files.as_slice()
            && let Some(status) = cells.get(*index).and_then(super::tiles::held_status)
        {
            lines.pct = status.into();
        }
        let area = if tier == Tier::Grouped {
            self.bands.get(h.band).map_or(slab, |b| Rect::from_array(b.rect.value()))
        } else {
            slab
        };
        Some(((h.band as u64) << 32 | u64::from(h.rank), lines, area))
    }

    /// The aggregate label (render 07): `{N} files` over `before → after  −pct`.
    pub fn aggregate_lines(totals: &Totals) -> Lines {
        let sizes = format_transition(totals.bytes_in, totals.bytes_out);
        let pct = if totals.finished > 0 { format_savings(totals.bytes_in, totals.bytes_out) } else { String::new() };
        Lines::new(format!("{} files", format_count_grouped(totals.files)), sizes, pct)
    }

    /// `{count} {Group}` over `−pct` for band `b` ("Other" sums the merged groups).
    fn band_lines(&self, b: &BandAnim, groups: &[GroupSummary]) -> Lines {
        let (name, bytes) = if b.group == OTHER_GROUP {
            let kept: Vec<u8> = self.bands.iter().map(|x| x.group).filter(|&g| g != OTHER_GROUP).collect();
            let merged = groups.iter().filter(|g| !kept.contains(&g.group));
            let (i, o) = merged.fold((0u64, 0u64), |(i, o), g| (i + g.bytes_in, o + g.bytes_out));
            (group_display_name(OTHER_GROUP).to_owned(), (i > 0).then_some((i, o)))
        } else {
            let summary = groups.iter().find(|g| g.group == b.group);
            let name = summary.map_or_else(|| group_display_name(b.group).to_owned(), |g| capitalize(&g.name));
            (name, summary.map(|g| (g.bytes_in, g.bytes_out)))
        };
        let pct = bytes.map(|(i, o)| format_savings(i, o)).unwrap_or_default();
        Lines::new(format!("{} {}", format_count_grouped(b.count), name), "", pct)
    }

    /// Permutation slot of a file (its place in band order).
    fn slot_of(&mut self, file: FileIndex) -> Option<u32> {
        if self.identity {
            return Some(file);
        }
        if self.inverse_generation != self.generation {
            self.inverse.clear();
            self.inverse.resize(self.perm.len(), u32::MAX);
            for (slot, &f) in self.perm.iter().enumerate() {
                if let Some(x) = self.inverse.get_mut(f as usize) {
                    *x = slot as u32;
                }
            }
            self.inverse_generation = self.generation;
        }
        self.inverse.get(file as usize).copied().filter(|&s| s != u32::MAX)
    }

    /// The band and square drawing `file`, and the square's logical rect.
    pub fn square_of(&mut self, file: FileIndex, scale: f32) -> Option<(usize, u32, Rect)> {
        let slot = self.slot_of(file)?;
        let order = FillOrder::for_orientation(self.orientation);
        let i = self.bands.iter().position(|b| slot >= b.first_slot && u64::from(slot - b.first_slot) < b.count)?;
        let b = &mut self.bands[i];
        let g = b.geometry(scale, order);
        let rank = (slot - b.first_slot) / g.k.max(1);
        (rank < g.squares).then(|| (i, rank, g.square_rect(rank, scale)))
    }

    /// The band showing `group`, with its rect.
    pub fn band_of_group(&self, group: u8) -> Option<(usize, Rect)> {
        let i = self.bands.iter().position(|b| b.group == group)?;
        Some((i, Rect::from_array(self.bands[i].rect.value())))
    }

    /// The band under a logical point.
    pub fn band_at_point(&self, p: Point, scale: f32) -> Option<(usize, u8)> {
        let i = self.band_at(f64::from(p.x * scale), f64::from(p.y * scale), scale)?;
        Some((i, self.bands[i].group))
    }

    /// Files per square in band `i` at the current layout.
    pub fn files_per_square(&mut self, i: usize, scale: f32) -> u32 {
        let order = FillOrder::for_orientation(self.orientation);
        self.bands.get_mut(i).map_or(1, |b| b.geometry(scale, order).k.max(1))
    }

    /// The base colour of square `rank`, before the active shimmer and completion pulse.
    fn square_color(&mut self, i: usize, rank: u32, cells: &CellMirror, scale: f32) -> Rgba {
        let order = FillOrder::for_orientation(self.orientation);
        let b = &mut self.bands[i];
        let g = b.geometry(scale, order);
        let (first_slot, count, group) = (b.first_slot, b.count, b.group);
        let files = g.files_of(rank, count).map(|k| {
            let slot = u64::from(first_slot) + k;
            if self.identity { slot as u32 } else { self.perm.get(slot as usize).copied().unwrap_or(0) }
        });
        reduced_color(files.map(|f| cells.get(f).unwrap_or_default()), group_tint(group))
    }

    /// Emits the mosaic draw, separators, the hover shading and the band labels.
    pub fn build(&mut self, scene: &mut Scene, text: &mut TextSystem, f: MosaicFrame<'_>) {
        let now = f.now;
        let alpha = self.alpha.value(now) * f.dim;
        if alpha <= 0.0 || self.bands.is_empty() {
            return;
        }
        let s = scene.scale;
        let order = FillOrder::for_orientation(self.orientation);
        let sel = f.selection.as_ref();
        let amount = sel.map_or(0.0, |x| x.amount);
        let dimmed = sel.map_or(1.0, |x| x.rest);
        // A type with more files than squares drawn one by one lights its whole band.
        let lit_band = sel.and_then(|x| x.lit_group.filter(|_| x.files.len() > LIT_SQUARES_MAX));
        let mut draw = MosaicDraw {
            bands: Vec::with_capacity(self.bands.len()),
            total_squares: 0,
            time: self.shimmer_time,
            alpha,
        };
        for b in &mut self.bands {
            let r = b.px(s);
            if r.w <= 0 || r.h <= 0 {
                continue;
            }
            let g = b.geometry(s, order);
            let mut t = group_tint(b.group);
            let kept = sel.is_some_and(|x| x.group == Some(b.group)) || lit_band == Some(b.group);
            let opacity = if sel.is_some() && !kept { dimmed } else { 1.0 };
            if lit_band == Some(b.group) {
                let k = 1.0 + (LIT_BRIGHTNESS - 1.0) * amount;
                t = t.map(|v| v * k);
            }
            draw.bands.push(MosaicBand {
                grid: [g.origin.0 as f32, g.origin.1 as f32, g.pitch as f32, g.cell as f32],
                clip: [r.x as f32, r.y as f32, r.right() as f32, r.bottom() as f32],
                tint: [t[0], t[1], t[2], opacity],
                layout: [g.minor | (g.order.bit() << 31), draw.total_squares, g.squares, g.k],
                files: [b.first_slot, b.count as u32, u32::from(b.group), u32::from(self.identity)],
            });
            draw.total_squares += g.squares;
        }
        scene.set_mosaic(draw);

        // Separators across the band axis, on the shared edges.
        let px = scene.hairline_px();
        let seam = color::HAIRLINE_1.fade(alpha);
        for b in self.bands.iter().take(self.bands.len().saturating_sub(1)) {
            let r = Rect::from_array(b.rect.value());
            match self.orientation {
                Orientation::Landscape => scene.vline(Layer::Content, r.right(), r.y, r.bottom(), seam, px),
                Orientation::Portrait => scene.hline(Layer::Content, r.x, r.right(), r.bottom(), seam, px),
            }
        }
        if let Some(sel) = sel {
            self.draw_selection(scene, sel, lit_band, alpha);
        }
        self.draw_pips(scene, f.pips, alpha);
        // Only the caption lingers. The hover shading moves or disappears on
        // the first frame, even if this square is active, selected or dimmed.
        if let Some(h) = &self.hover {
            super::tiles::hover_shade(scene, h.rect, alpha);
        }

        if f.tier != Tier::Grouped {
            return;
        }
        let hovered_band = self.hover.as_ref().or(self.left.as_ref().map(|(h, _)| h)).map(|h| h.band);
        for i in 0..self.bands.len() {
            let lines = self.band_lines(&self.bands[i], f.groups);
            let w = LineWidths::measure(text, f.labels, &lines);
            let b = &mut self.bands[i];
            let area = Rect::from_array(b.rect.value());
            let form = label::band_form(f.labels, area, &w, f.slab_w, f.touch, b.form.current());
            let fresh = b.form.current().is_none();
            b.form.set(form, now, f.reduced, fresh || f.snap_labels);
            let ink = label::block_ink(f.labels, area, &w, form);
            // A file label in this band replaces the band's own label; others yield to it.
            let avoid = if hovered_band == Some(i) && f.slot_claim.is_some() { Some(area) } else { f.slot_claim };
            let yielded = label::yield_to(&mut b.yield_fade, ink.or(Some(area)), avoid, f.labels, now, f.reduced);
            let a = alpha * yielded;
            let (cur, prev) = b.form.alphas(now);
            let prev_form = b.form.previous(now);
            label::draw_block(scene, text, f.labels, area, &lines, form, a * cur, Halo::Mosaic);
            if let Some(p) = prev_form {
                label::draw_block(scene, text, f.labels, area, &lines, p, a * prev, Halo::Mosaic);
            }
        }
    }
}

impl MosaicModel {
    /// The selection over the drawn mosaic: highlighted files with their rim,
    /// the selected band's underline growing from its centre, and a
    /// lit band's `active_frontier` rim.
    fn draw_selection(&mut self, scene: &mut Scene, sel: &MosaicSelection<'_>, lit_band: Option<u8>, alpha: f32) {
        let s = scene.scale;
        let px = scene.hairline_px();
        let a = alpha * sel.amount;
        if lit_band.is_none() && !sel.files.is_empty() {
            // A type's files share its group's band in file order, so files of one square
            // arrive together, and neighbouring squares merge into runs along the fill
            // direction: a type stored together reads as one rimmed sliver (render 11).
            let mut last: Option<(usize, u32)> = None;
            let mut runs: Vec<Rect> = Vec::new();
            for &file in sel.files.iter().take(LIT_SQUARES_MAX) {
                let Some((band, rank, r)) = self.square_of(file, s) else { continue };
                if last == Some((band, rank)) {
                    continue;
                }
                let next = last.is_some_and(|(b, k)| b == band && k + 1 == rank);
                last = Some((band, rank));
                let c = self.square_color(band, rank, sel.cells, s);
                let lit = Rgba::rgb(
                    (c.r * sel.brightness).min(1.0),
                    (c.g * sel.brightness).min(1.0),
                    (c.b * sel.brightness).min(1.0),
                );
                scene.rect(Layer::Content, r, lit.fade(alpha), 0.0);
                match runs.last_mut() {
                    Some(run) if next && ((run.x - r.x).abs() < 0.01 || (run.y - r.y).abs() < 0.01) => {
                        *run = run.union(r);
                    }
                    _ => runs.push(r),
                }
            }
            let rim = if sel.brightness > 1.0 { color::ACTIVE_FRONTIER } else { color::PRIMARY_INK };
            for run in runs {
                scene.stroke_rect(Layer::Content, run, rim.fade(a), px, 0.0);
            }
        }
        if let Some((_, r)) = lit_band.and_then(|g| self.band_of_group(g)) {
            scene.stroke_rect(Layer::Content, r, color::ACTIVE_FRONTIER.fade(a), px, 0.0);
        }
        if let Some((_, r)) = sel.group.and_then(|g| self.band_of_group(g)) {
            let w = r.w * crate::motion::ease_out_quint(sel.amount);
            let c = r.center().x;
            let y = r.bottom() - px / s;
            // This marks the selected band's edge immediately above its compartment.
            // Draw after the caption backing so even a short band's line stays crisp.
            scene.hline(Layer::Compartment, c - w * 0.5, c + w * 0.5, y, color::PRIMARY_INK.fade(alpha), px);
        }
    }

    /// The 3 px override pip of each band whose session scope sets values, at
    /// `(right − 11, top + 12)` like a tile's; bands too small to carry it go without.
    fn draw_pips(&self, scene: &mut Scene, pips: &[u8], alpha: f32) {
        let d = geometry::OVERRIDE_PIP;
        let (dx, dy) = geometry::OVERRIDE_PIP_CENTER;
        for &g in pips {
            if let Some((_, r)) = self.band_of_group(g)
                && r.w >= 2.0 * dx
                && r.h >= 2.0 * dy
            {
                let pip = Rect::new(r.right() - dx - d * 0.5, r.y + dy - d * 0.5, d, d);
                scene.rect(Layer::Content, pip.snapped(scene.scale), color::ACTIVE_FRONTIER.fade(alpha), 0.0);
            }
        }
    }
}

/// What the open compartment highlights on the mosaic.
pub struct MosaicSelection<'a> {
    /// 0 → 1 as the highlight appears (180 ms), and back as it goes.
    pub amount: f32,
    /// Opacity of everything not selected: 1, tweening to 0.35 while a scope is selected.
    pub rest: f32,
    /// SESSION · {GROUP}: this band stays lit and gets the underline.
    pub group: Option<u8>,
    /// Files lit square by square: the selected file, or a type's files.
    pub files: &'a [FileIndex],
    /// 1 for a file (rim in `primary_ink`), 1.25 for a type (`active_frontier` rim).
    pub brightness: f32,
    /// The lit type's group: its band lights whole when the type has too many files to draw
    /// square by square.
    pub lit_group: Option<u8>,
    pub cells: &'a CellMirror,
}

/// The mosaic shader's reduce and state colour for one square's cells (`mosaic.wgsl`).
pub fn reduced_color(cells: impl Iterator<Item = Cell>, tint: [f32; 3]) -> Rgba {
    const QUEUED: [f32; 3] = [0.0667, 0.0667, 0.0706];
    let (mut count, mut active, mut finished, mut errors, mut saved_sum, mut saved_n) =
        (0u32, 0u32, 0u32, 0u32, 0u32, 0u32);
    let mut hash = 0u8;
    for (j, c) in cells.enumerate() {
        if j == 0 {
            hash = c.luma_hash();
        }
        count += 1;
        match c.state() {
            CellState::Active => active += 1,
            CellState::Done => {
                finished += 1;
                saved_sum += u32::from(c.value().min(100));
                saved_n += 1;
            }
            CellState::Settled => {
                finished += 1;
                errors += u32::from(c.value() == VALUE_ERROR);
            }
            CellState::Queued => {}
        }
    }
    let frac = (finished * 255 / count.max(1)) as f32 / 255.0;
    let mix = |a: [f32; 3], b: [f32; 3], t: f32| {
        [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t]
    };
    let rgb = if active > 0 {
        let f = color::ACTIVE_FRONTIER;
        [f.r, f.g, f.b]
    } else if finished > 0 && errors * 2 > finished {
        mix(QUEUED, color::FAILED_CELL, frac)
    } else if finished > 0 {
        let done = if saved_n > 0 {
            let savings = (saved_sum / saved_n) as f32;
            let k = 1.5 * (0.62 + 0.55 * f32::from(hash) / 255.0) * (1.0 + 0.22 * savings / 100.0);
            tint.map(|t| (t * k).min(1.0))
        } else {
            tint.map(|t| t * 0.9)
        };
        mix(QUEUED, done, frac)
    } else {
        QUEUED
    };
    Rgba::rgb(rgb[0], rgb[1], rgb[2])
}

/// Inputs of [`MosaicModel::build`].
pub struct MosaicFrame<'a> {
    pub tier: Tier,
    pub groups: &'a [GroupSummary],
    pub labels: &'a LabelMetrics,
    pub slab_w: f32,
    pub touch: bool,
    /// The bottom-left slot's box while a message or file label claims it.
    pub slot_claim: Option<Rect>,
    /// Label forms change without a cross-fade (layout snapped).
    pub snap_labels: bool,
    /// Opacity of the whole session: 0.35 while files are dragged over it, else 1.
    pub dim: f32,
    /// What the open compartment selects.
    pub selection: Option<MosaicSelection<'a>>,
    /// Groups whose session scope sets values (3 px pip on their band).
    pub pips: &'a [u8],
    pub now: f64,
    pub reduced: bool,
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cells::{Cell, CellState};

    fn mirror(groups: &[u8]) -> CellMirror {
        let mut m = CellMirror::new();
        let raw: Vec<u32> = groups.iter().map(|&g| Cell::pack(g, CellState::Queued, false, 0, 0, 0).0).collect();
        m.replace(&raw);
        m
    }

    #[test]
    fn single_group_uses_identity_permutation() {
        let mut model = MosaicModel::new();
        assert!(model.sync(&mirror(&[0; 500]), 0.0, true));
        assert!(model.identity);
        assert!(model.permutation().1.is_empty());
        assert_eq!(model.group_counts().collect::<Vec<_>>(), vec![(0, 500)]);
    }

    #[test]
    fn grouped_permutation_orders_files_by_group_size() {
        let groups: Vec<u8> = (0..300).map(|i| if i % 3 == 0 { 0 } else { 1 }).collect();
        let mut model = MosaicModel::new();
        model.sync(&mirror(&groups), 0.0, true);
        let (_, perm) = model.permutation();
        assert_eq!(perm.len(), 300);
        assert!(perm[..200].iter().all(|&i| groups[i as usize] == 1), "the larger group first");
        assert!(perm[200..].iter().all(|&i| groups[i as usize] == 0));
        let mut sorted = perm.to_vec();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..300).collect::<Vec<u32>>());
    }

    #[test]
    fn merged_groups_are_one_contiguous_run() {
        // 100 groups, sizes 1..=100 files, at 360 × 200: 90 bands, the 11 smallest merged.
        let mut groups = Vec::new();
        for g in 0..100u8 {
            groups.extend(std::iter::repeat_n(g, usize::from(g) + 1));
        }
        let mut model = MosaicModel::new();
        model.sync(&mirror(&groups), 0.0, true);
        model.layout(Rect::new(0.0, 0.0, 360.0, 200.0), 1.0, Orientation::Landscape, Tier::Grouped, true);
        assert_eq!(model.bands.len(), 90);
        let other = model.bands.last().unwrap();
        assert_eq!(other.group, OTHER_GROUP);
        assert_eq!(other.count, (1..=11).sum::<u64>());
        let (_, perm) = model.permutation();
        let run = &perm[other.first_slot as usize..(u64::from(other.first_slot) + other.count) as usize];
        assert!(run.iter().all(|&i| groups[i as usize] < 11), "the Other band reads exactly the merged files");
        for b in model.bands.iter().filter(|b| b.group != OTHER_GROUP) {
            let run = &perm[b.first_slot as usize..(u64::from(b.first_slot) + b.count) as usize];
            assert!(run.iter().all(|&i| groups[i as usize] == b.group));
        }
        let mut text = TextSystem::new();
        let m = LabelMetrics::new(&mut text, 1.0);
        let summaries: Vec<GroupSummary> = (0..100u8)
            .map(|g| GroupSummary {
                group: g,
                name: format!("g{g}"),
                files: u64::from(g) + 1,
                bytes_in: 100,
                bytes_out: 50,
                finished: 1,
            })
            .collect();
        let lines = model.band_lines(model.bands.last().unwrap(), &summaries);
        assert_eq!(lines.title, "66 Other");
        assert_eq!(lines.pct, "\u{2212}50%");
        let _ = m;
    }

    #[test]
    fn portrait_bands_stack_and_fill_row_major() {
        let groups: Vec<u8> = (0..1000).map(|i| (i % 2) as u8).collect();
        let mut model = MosaicModel::new();
        model.sync(&mirror(&groups), 0.0, true);
        model.layout(Rect::new(0.0, 0.0, 420.0, 900.0), 1.0, Orientation::Portrait, Tier::Grouped, true);
        let geos = model.geometries(1.0);
        assert_eq!(geos.len(), 2);
        assert_eq!((geos[0].1.y, geos[0].1.h, geos[1].1.y, geos[1].1.bottom()), (0, 450, 450, 900));
        assert!(geos.iter().all(|g| g.2.order == FillOrder::RowMajor));
        let mut scene = Scene::new();
        scene.begin((420, 900), 1.0, 0.0, crate::scene::WindowShape::Os);
        model.alpha.snap(1.0);
        let mut text = TextSystem::new();
        let m = LabelMetrics::new(&mut text, 1.0);
        let f = MosaicFrame {
            tier: Tier::Grouped,
            groups: &[],
            labels: &m,
            slab_w: 420.0,
            touch: false,
            slot_claim: None,
            snap_labels: true,
            dim: 1.0,
            selection: None,
            pips: &[],
            now: 1.0,
            reduced: true,
        };
        model.build(&mut scene, &mut text, f);
        let draw = scene.mosaic.as_ref().unwrap();
        assert!(draw.bands.iter().all(|b| b.layout[0] >> 31 == 1), "row-major bit");
        assert_eq!(draw.bands[0].layout[0] & 0x7FFF_FFFF, geos[0].2.minor);
    }

    #[test]
    fn rebuild_is_throttled_during_discovery() {
        let mut model = MosaicModel::new();
        model.sync(&mirror(&[0; 200]), 0.0, true);
        assert!(!model.sync(&mirror(&[0; 300]), 0.05, false));
        assert!(model.sync(&mirror(&[0; 300]), 0.2, false));
    }

    #[test]
    fn hover_shading_is_immediate_and_only_the_caption_lingers() {
        let mut model = MosaicModel::new();
        model.sync(&mirror(&[0; 1000]), 0.0, true);
        let area = Rect::new(0.0, 0.0, 120.0, 120.0);
        model.layout(area, 1.0, Orientation::Landscape, Tier::MicroMosaic, true);
        model.alpha.snap(1.0);
        let mut text = TextSystem::new();
        let m = LabelMetrics::new(&mut text, 1.0);
        let mut scene = Scene::new();
        for p in [Some(Point::new(40.0, 20.0)), Some(Point::new(90.0, 85.0)), None] {
            scene.begin((120, 120), 1.0, 0.0, crate::scene::WindowShape::Os);
            model.set_pointer(p, 1.0, 0.0, false);
            model.build(
                &mut scene,
                &mut text,
                MosaicFrame {
                    tier: Tier::MicroMosaic,
                    groups: &[],
                    labels: &m,
                    slab_w: area.w,
                    touch: false,
                    slot_claim: None,
                    snap_labels: true,
                    dim: 1.0,
                    selection: None,
                    pips: &[],
                    now: 0.0,
                    reduced: false,
                },
            );
            let marks = scene.layer(Layer::Overlay);
            if let Some(p) = p {
                assert_eq!(marks.len(), 2);
                let [x, y, w, h] = marks[0].rect;
                assert!(Rect::new(x, y, w, h).contains(p));
                assert!((0.12..=0.22).contains(&marks[0].color[3]));
                assert_eq!(marks[1].color[3], 0.25);
            } else {
                assert!(marks.is_empty());
            }
        }
    }

    #[test]
    fn hover_maps_squares_back_to_files() {
        let groups: Vec<u8> = (0..1000).map(|i| (i % 2) as u8).collect();
        let mut model = MosaicModel::new();
        model.sync(&mirror(&groups), 0.0, true);
        let area = Rect::new(0.0, 0.0, 920.0, 336.0);
        model.layout(area, 1.0, Orientation::Landscape, Tier::Grouped, true);
        let geos = model.geometries(1.0);
        let (_, r, g) = geos[1];
        let (x, y) = g.square_origin(0);
        model.set_pointer(Some(Point::new(x as f32 + 0.5, y as f32 + 0.5)), 1.0, 0.0, false);
        let h = model.hovered().expect("square under pointer");
        assert_eq!(h.band, 1);
        assert!(r.contains(f64::from(x), f64::from(y)));
        assert!(h.files.iter().all(|&f| groups[f as usize] == 1));
        let index = h.files[0];
        assert_eq!(h.files.len(), 1);
        model.set_hover_text(&[]);
        model.hover_text = Some(Lines::new("a.png", "1 MB", ""));
        let mut cells = mirror(&groups);
        for (value, label) in
            [(crate::backend::QUEUED_PAUSED, "Paused"), (crate::backend::QUEUED_STOPPED, "Stopped"), (0, "")]
        {
            cells.apply(crate::cells::CellUpdate {
                index,
                packed: Cell::pack(1, CellState::Queued, false, value, 0, 0).0,
            });
            assert_eq!(model.hover_label(Tier::Grouped, area, &cells).unwrap().1.pct, label);
        }
        // The readout lingers 400 ms after the pointer leaves.
        model.set_pointer(None, 1.0, 1.0, false);
        assert!(model.hover_label(Tier::Grouped, area, &cells).is_some());
        model.tick(1.5, false, false, 0.0);
        assert!(model.hover_label(Tier::Grouped, area, &cells).is_none());
    }

    #[test]
    fn geometry_is_cached_per_layout() {
        let mut model = MosaicModel::new();
        model.sync(&mirror(&[0; 5000]), 0.0, true);
        model.layout(Rect::new(0.0, 0.0, 920.0, 336.0), 1.0, Orientation::Landscape, Tier::MicroMosaic, true);
        let a = model.geometries(1.0)[0].2;
        let cached = model.bands[0].geometry.unwrap();
        assert_eq!(model.geometries(1.0)[0].2, a);
        assert_eq!(model.bands[0].geometry.unwrap(), cached);
        model.layout(Rect::new(0.0, 0.0, 921.0, 336.0), 1.0, Orientation::Landscape, Tier::MicroMosaic, true);
        assert_ne!(model.geometries(1.0)[0].1, cached.rect);
    }

    #[test]
    fn capitalizes_group_names() {
        assert_eq!(capitalize("docs"), "Docs");
        assert_eq!(capitalize(""), "");
    }
}
