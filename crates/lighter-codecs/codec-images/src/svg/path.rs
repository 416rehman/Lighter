//! Path data: parsed to absolute segments, optionally transformed and simplified, rounded to a
//! grid, cleaned of redundant segments and written in the shortest mix of absolute/relative
//! commands, shorthands (H V S T), implicit repeats and compact separators.

use svgtypes::{PathParser, PathSegment};

use super::number::{self, NumberWriter, Precision, Separators, Syntax};
use super::transform::Matrix;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Pt {
    pub x: f64,
    pub y: f64,
}

impl Pt {
    pub(crate) fn new(x: f64, y: f64) -> Self {
        Pt { x, y }
    }
    fn sub(self, o: Pt) -> Pt {
        Pt::new(self.x - o.x, self.y - o.y)
    }
    fn add(self, o: Pt) -> Pt {
        Pt::new(self.x + o.x, self.y + o.y)
    }
    fn mul(self, k: f64) -> Pt {
        Pt::new(self.x * k, self.y * k)
    }
    fn len(self) -> f64 {
        self.x.hypot(self.y)
    }
    fn dot(self, o: Pt) -> f64 {
        self.x * o.x + self.y * o.y
    }
    fn cross(self, o: Pt) -> f64 {
        self.x * o.y - self.y * o.x
    }
    fn is_finite(self) -> bool {
        self.x.is_finite() && self.y.is_finite()
    }
    fn round(self, p: Precision) -> Pt {
        Pt::new(p.round(self.x), p.round(self.y))
    }
    fn transform(self, m: &Matrix) -> Pt {
        let (x, y) = m.apply(self.x, self.y);
        Pt::new(x, y)
    }
    /// Reflection of `self` about `center`.
    fn reflect(self, center: Pt) -> Pt {
        center.mul(2.0).sub(self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Seg {
    Move(Pt),
    Line(Pt),
    Cubic(Pt, Pt, Pt),
    Quad(Pt, Pt),
    Arc { rx: f64, ry: f64, rot: f64, large: bool, sweep: bool, to: Pt },
    Close,
}

impl Seg {
    fn end(&self) -> Option<Pt> {
        match *self {
            Seg::Move(p) | Seg::Line(p) | Seg::Cubic(_, _, p) | Seg::Quad(_, p) => Some(p),
            Seg::Arc { to, .. } => Some(to),
            Seg::Close => None,
        }
    }
}

/// Absolute path data.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Path {
    pub segs: Vec<Seg>,
    /// Largest number of decimals written in the source.
    pub source_decimals: u8,
}

/// How a path is written.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PathOptions {
    /// Coordinate rounding. `Exact` keeps the source precision exactly.
    pub precision: Precision,
    /// Simplification tolerance in user units (`None`: geometry is kept as is).
    pub simplify: Option<f64>,
    /// Markers may be drawn on vertices: keep every vertex, including degenerate ones.
    pub keep_vertices: bool,
}

/// Source decimals above which exact arithmetic on decimal grids is not reliable in f64.
const MAX_EXACT_DECIMALS: u8 = 12;

impl Path {
    /// Parses path data. `None` when it has an error (renderers draw only up to an error, and
    /// rewriting such data would silently change what other tools do) or non-finite numbers.
    pub(crate) fn parse(d: &str) -> Option<Path> {
        let mut segs = Vec::new();
        let mut cur = Pt::new(0.0, 0.0);
        let mut start = cur;
        let mut prev_cubic_ctrl: Option<Pt> = None;
        let mut prev_quad_ctrl: Option<Pt> = None;
        for seg in PathParser::from(d) {
            let seg = seg.ok()?;
            let rel = |abs: bool, x: f64, y: f64| if abs { Pt::new(x, y) } else { Pt::new(cur.x + x, cur.y + y) };
            let (next, cubic_ctrl, quad_ctrl) = match seg {
                PathSegment::MoveTo { abs, x, y } => {
                    let p = rel(abs, x, y);
                    start = p;
                    (Seg::Move(p), None, None)
                }
                PathSegment::LineTo { abs, x, y } => (Seg::Line(rel(abs, x, y)), None, None),
                PathSegment::HorizontalLineTo { abs, x } => {
                    let x = if abs { x } else { cur.x + x };
                    (Seg::Line(Pt::new(x, cur.y)), None, None)
                }
                PathSegment::VerticalLineTo { abs, y } => {
                    let y = if abs { y } else { cur.y + y };
                    (Seg::Line(Pt::new(cur.x, y)), None, None)
                }
                PathSegment::CurveTo { abs, x1, y1, x2, y2, x, y } => {
                    let c2 = rel(abs, x2, y2);
                    (Seg::Cubic(rel(abs, x1, y1), c2, rel(abs, x, y)), Some(c2), None)
                }
                PathSegment::SmoothCurveTo { abs, x2, y2, x, y } => {
                    let c1 = prev_cubic_ctrl.map_or(cur, |c| c.reflect(cur));
                    let c2 = rel(abs, x2, y2);
                    (Seg::Cubic(c1, c2, rel(abs, x, y)), Some(c2), None)
                }
                PathSegment::Quadratic { abs, x1, y1, x, y } => {
                    let c = rel(abs, x1, y1);
                    (Seg::Quad(c, rel(abs, x, y)), None, Some(c))
                }
                PathSegment::SmoothQuadratic { abs, x, y } => {
                    let c = prev_quad_ctrl.map_or(cur, |q| q.reflect(cur));
                    (Seg::Quad(c, rel(abs, x, y)), None, Some(c))
                }
                PathSegment::EllipticalArc { abs, rx, ry, x_axis_rotation, large_arc, sweep, x, y } => {
                    if !(rx.is_finite() && ry.is_finite() && x_axis_rotation.is_finite()) {
                        return None;
                    }
                    let seg = Seg::Arc {
                        rx: rx.abs(),
                        ry: ry.abs(),
                        rot: x_axis_rotation,
                        large: large_arc,
                        sweep,
                        to: rel(abs, x, y),
                    };
                    (seg, None, None)
                }
                PathSegment::ClosePath { .. } => (Seg::Close, None, None),
            };
            match next.end() {
                Some(p) if !p.is_finite() => return None,
                Some(p) => cur = p,
                None => cur = start,
            }
            prev_cubic_ctrl = cubic_ctrl;
            prev_quad_ctrl = quad_ctrl;
            segs.push(next);
        }
        let all_finite = segs.iter().all(|s| match *s {
            Seg::Cubic(a, b, _) => a.is_finite() && b.is_finite(),
            Seg::Quad(a, _) => a.is_finite(),
            _ => true,
        });
        all_finite.then(|| Path { segs, source_decimals: number::max_decimals(d) })
    }

    /// Builds a path from polyline/polygon points.
    pub(crate) fn from_points(points: &[(f64, f64)], close: bool) -> Path {
        let mut segs = Vec::with_capacity(points.len() + 1);
        for (i, &(x, y)) in points.iter().enumerate() {
            segs.push(if i == 0 { Seg::Move(Pt::new(x, y)) } else { Seg::Line(Pt::new(x, y)) });
        }
        if close && !segs.is_empty() {
            segs.push(Seg::Close);
        }
        Path { segs, source_decimals: 0 }
    }

    /// Applies an affine transform to every coordinate. Arcs are re-derived so the result is the
    /// exact image of the original ellipse. `result_decimals` is the number of decimals the
    /// transformed coordinates need to stay exact, when known (pure translations).
    pub(crate) fn transform(&mut self, m: &Matrix, result_decimals: Option<u8>) {
        let reflect = m.det() < 0.0;
        for seg in &mut self.segs {
            *seg = match *seg {
                Seg::Move(p) => Seg::Move(p.transform(m)),
                Seg::Line(p) => Seg::Line(p.transform(m)),
                Seg::Cubic(a, b, p) => Seg::Cubic(a.transform(m), b.transform(m), p.transform(m)),
                Seg::Quad(a, p) => Seg::Quad(a.transform(m), p.transform(m)),
                Seg::Arc { rx, ry, rot, large, sweep, to } => {
                    let (rx, ry, rot) = transform_arc(rx, ry, rot, m);
                    Seg::Arc { rx, ry, rot, large, sweep: sweep != reflect, to: to.transform(m) }
                }
                Seg::Close => Seg::Close,
            };
        }
        self.source_decimals = result_decimals.map_or(MAX_EXACT_DECIMALS + 1, |d| d.max(self.source_decimals));
    }

    /// A box holding everything the path's geometry covers (stroke not included): curves lie
    /// within their control points, arcs within their ellipse. `None` for an empty path.
    pub(crate) fn bounds(&self) -> Option<[f64; 4]> {
        let mut b = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
        let mut add = |p: Pt, reach: f64| {
            b = [b[0].min(p.x - reach), b[1].min(p.y - reach), b[2].max(p.x + reach), b[3].max(p.y + reach)];
        };
        let mut cur = Pt::new(0.0, 0.0);
        let mut start = cur;
        for seg in &self.segs {
            match *seg {
                Seg::Move(p) => {
                    start = p;
                    add(p, 0.0);
                }
                Seg::Line(p) => add(p, 0.0),
                Seg::Cubic(a, c, p) => {
                    add(a, 0.0);
                    add(c, 0.0);
                    add(p, 0.0);
                }
                Seg::Quad(a, p) => {
                    add(a, 0.0);
                    add(p, 0.0);
                }
                Seg::Arc { rx, ry, rot, to, .. } => {
                    // Radii too small for the chord are scaled up until the ellipse fits it; every
                    // point of the ellipse is within its diameter of the start point.
                    let (sin, cos) = rot.to_radians().sin_cos();
                    let (dx, dy) = ((cur.x - to.x) / 2.0, (cur.y - to.y) / 2.0);
                    let (x1, y1) = (cos * dx + sin * dy, -sin * dx + cos * dy);
                    let lambda =
                        if rx > 0.0 && ry > 0.0 { ((x1 / rx).powi(2) + (y1 / ry).powi(2)).sqrt() } else { 1.0 };
                    let reach = 2.0 * rx.max(ry) * lambda.max(1.0);
                    add(cur, reach);
                    add(to, 0.0);
                }
                Seg::Close => {}
            }
            cur = match seg {
                Seg::Close => start,
                _ => seg.end().unwrap_or(cur),
            };
        }
        b.iter().all(|v| v.is_finite()).then_some(b)
    }

    /// How far a stroke may reach past the geometry, in half stroke widths: further than one
    /// only at sharp corners (miter joins, up to `miter_limit`) and at the ends of open subpaths
    /// (square caps, √2).
    pub(crate) fn stroke_factor(&self, miter_limit: f64) -> f64 {
        let limit = miter_limit.max(1.0);
        let join = |a: Pt, b: Pt| {
            let cos = (a.dot(b) / (a.len() * b.len())).clamp(-1.0, 1.0);
            let half = ((1.0 + cos) / 2.0).sqrt();
            if half > 0.0 { (1.0 / half).min(limit) } else { limit }
        };
        let nonzero = |candidates: [Pt; 3]| candidates.into_iter().find(|d| d.x != 0.0 || d.y != 0.0);
        let mut factor = 1.0f64;
        let mut cur = Pt::new(0.0, 0.0);
        let mut start = cur;
        let mut open = false;
        let mut first: Option<Pt> = None;
        let mut last: Option<Pt> = None;
        for seg in &self.segs {
            let (d_in, d_out) = match *seg {
                Seg::Move(p) => {
                    if open {
                        factor = factor.max(std::f64::consts::SQRT_2);
                    }
                    (start, cur, open, first, last) = (p, p, true, None, None);
                    continue;
                }
                Seg::Close => {
                    let closing = start.sub(cur);
                    let closing = (closing.x != 0.0 || closing.y != 0.0).then_some(closing);
                    for (a, b) in [(last, closing.or(first)), (closing, first)] {
                        if let (Some(a), Some(b)) = (a, b) {
                            factor = factor.max(join(a, b));
                        }
                    }
                    (cur, open, first, last) = (start, false, None, None);
                    continue;
                }
                Seg::Line(p) => (nonzero([p.sub(cur); 3]), nonzero([p.sub(cur); 3])),
                Seg::Cubic(a, b, p) => {
                    (nonzero([a.sub(cur), b.sub(cur), p.sub(cur)]), nonzero([p.sub(b), p.sub(a), p.sub(cur)]))
                }
                Seg::Quad(a, p) => {
                    (nonzero([a.sub(cur), p.sub(cur), p.sub(cur)]), nonzero([p.sub(a), p.sub(cur), p.sub(cur)]))
                }
                Seg::Arc { .. } => {
                    // Tangents of arcs are not worked out: assume the sharpest join.
                    factor = limit.max(std::f64::consts::SQRT_2);
                    (None, None)
                }
            };
            open = true;
            if let (Some(a), Some(b)) = (last, d_in) {
                factor = factor.max(join(a, b));
            }
            if first.is_none() {
                first = d_in;
            }
            if d_out.is_some() {
                last = d_out;
            }
            cur = seg.end().unwrap_or(cur);
        }
        if open {
            factor = factor.max(std::f64::consts::SQRT_2);
        }
        factor
    }

    /// Writes the path in its shortest form.
    pub(crate) fn write(&self, opts: &PathOptions) -> String {
        let mut segs = self.segs.clone();
        normalize_arcs(&mut segs);
        let mut simplified = false;
        if let Some(tol) = opts.simplify.filter(|t| *t > 0.0)
            && !opts.keep_vertices
        {
            simplify(&mut segs, tol);
            simplified = true;
        }
        let src = self.source_decimals;
        let grid = match opts.precision {
            Precision::Exact if src <= MAX_EXACT_DECIMALS => Precision::Decimals(src),
            Precision::Exact => Precision::Exact,
            // Source values with fewer decimals sit on a coarser grid already; rounding there
            // also clears floating-point noise from relative conversions.
            Precision::Decimals(d) if simplified || src > MAX_EXACT_DECIMALS => Precision::Decimals(d),
            Precision::Decimals(d) => Precision::Decimals(d.min(src)),
        };
        let angle = match grid {
            Precision::Decimals(d) => Precision::Decimals(d.max(2)),
            Precision::Exact => Precision::Exact,
        };
        round_segments(&mut segs, grid, angle);
        if !opts.keep_vertices {
            remove_redundant(&mut segs);
        }
        serialize(&segs, grid, angle)
    }
}

/// Image of an ellipse (radii, x-axis rotation in degrees) under the linear part of `m`.
fn transform_arc(rx: f64, ry: f64, rot: f64, m: &Matrix) -> (f64, f64, f64) {
    let (sin, cos) = rot.to_radians().sin_cos();
    // Columns of L · R(rot) · diag(rx, ry).
    let m00 = (m.a * cos + m.c * sin) * rx;
    let m10 = (m.b * cos + m.d * sin) * rx;
    let m01 = (-m.a * sin + m.c * cos) * ry;
    let m11 = (-m.b * sin + m.d * cos) * ry;
    // 2×2 SVD: M = R(phi) · diag(s1, s2) · R(theta).
    let e = (m00 + m11) / 2.0;
    let f = (m00 - m11) / 2.0;
    let g = (m10 + m01) / 2.0;
    let h = (m10 - m01) / 2.0;
    let q = e.hypot(h);
    let r = f.hypot(g);
    let s1 = q + r;
    let s2 = (q - r).abs();
    let a1 = g.atan2(f);
    let a2 = h.atan2(e);
    let phi = ((a2 + a1) / 2.0).to_degrees();
    (s1, s2, phi)
}

/// Zero-radius arcs are straight lines (SVG 1.1 F.6.2); circles need no rotation.
fn normalize_arcs(segs: &mut [Seg]) {
    for seg in segs.iter_mut() {
        if let Seg::Arc { rx, ry, rot, to, .. } = seg {
            if *rx == 0.0 || *ry == 0.0 {
                *seg = Seg::Line(*to);
            } else if rx == ry {
                *rot = 0.0;
            }
        }
    }
}

fn round_segments(segs: &mut [Seg], grid: Precision, angle: Precision) {
    let radius = |r: f64| {
        let v = grid.round(r);
        // A radius rounded to zero would turn the arc into a line.
        if v == 0.0 && r != 0.0 { r } else { v }
    };
    for seg in segs.iter_mut() {
        *seg = match *seg {
            Seg::Move(p) => Seg::Move(p.round(grid)),
            Seg::Line(p) => Seg::Line(p.round(grid)),
            Seg::Cubic(a, b, p) => Seg::Cubic(a.round(grid), b.round(grid), p.round(grid)),
            Seg::Quad(a, p) => Seg::Quad(a.round(grid), p.round(grid)),
            Seg::Arc { rx, ry, rot, large, sweep, to } => {
                let (rx, ry) = (radius(rx), radius(ry));
                let rot = if rx == ry { 0.0 } else { angle.round(rot) };
                Seg::Arc { rx, ry, rot, large, sweep, to: to.round(grid) }
            }
            Seg::Close => Seg::Close,
        };
    }
}

/// Drops segments that draw nothing: zero-length segments in subpaths that draw something
/// else, a move followed by another move, a trailing move, and a line back to the subpath start
/// right before a close.
fn remove_redundant(segs: &mut Vec<Seg>) {
    let mut out: Vec<Seg> = Vec::with_capacity(segs.len());
    let mut cur = Pt::new(0.0, 0.0);
    let mut start = cur;
    let n = segs.len();
    for i in 0..n {
        let seg = segs[i];
        match seg {
            Seg::Move(p) => {
                if matches!(out.last(), Some(Seg::Move(_))) {
                    out.pop();
                }
                start = p;
                cur = p;
                out.push(seg);
                continue;
            }
            Seg::Close => {
                // A line back to the start right before a close is redundant.
                if let Some(Seg::Line(p)) = out.last()
                    && *p == start
                    && subpath_draws_besides_last(&out)
                {
                    out.pop();
                }
                cur = start;
                out.push(seg);
                continue;
            }
            _ => {}
        }
        let end = seg.end().unwrap_or(cur);
        let zero = end == cur
            && match seg {
                Seg::Line(_) | Seg::Arc { .. } => true,
                Seg::Cubic(a, b, _) => a == cur && b == cur,
                Seg::Quad(a, _) => a == cur,
                _ => false,
            };
        if zero && subpath_has_drawing(&segs[i + 1..], &out, cur) {
            continue;
        }
        cur = end;
        out.push(seg);
    }
    while matches!(out.last(), Some(Seg::Move(_))) {
        out.pop();
    }
    *segs = out;
}

/// Whether the current subpath has a non-degenerate segment, before or after position `i`, so a
/// zero-length segment there can go without losing a dot drawn by line caps.
fn subpath_has_drawing(rest: &[Seg], done: &[Seg], cur: Pt) -> bool {
    // Anything kept since the subpath began (a move or a close) draws, or is the dot this one
    // would draw.
    if done.last().is_some_and(|s| !matches!(s, Seg::Move(_) | Seg::Close)) {
        return true;
    }
    let mut p = cur;
    for s in rest {
        match *s {
            Seg::Move(_) => return false,
            Seg::Close => return false,
            _ => {
                let e = s.end().unwrap_or(p);
                if e != p {
                    return true;
                }
                p = e;
            }
        }
    }
    false
}

fn subpath_draws_besides_last(out: &[Seg]) -> bool {
    out.iter().rev().skip(1).take_while(|s| !matches!(s, Seg::Move(_))).any(|s| !matches!(s, Seg::Close))
}

/// Simplification within `tol` user units: near-straight curves become lines, runs of lines lose
/// near-collinear points (Douglas-Peucker against segments, so spikes stay), and adjacent cubics
/// that are pieces of one cubic merge back.
fn simplify(segs: &mut Vec<Seg>, tol: f64) {
    let mut cur = Pt::new(0.0, 0.0);
    let mut start = cur;
    for seg in segs.iter_mut() {
        match *seg {
            Seg::Cubic(a, b, p) if dist_to_segment(a, cur, p) <= tol && dist_to_segment(b, cur, p) <= tol => {
                *seg = Seg::Line(p);
            }
            Seg::Quad(a, p) if dist_to_segment(a, cur, p) <= tol => *seg = Seg::Line(p),
            _ => {}
        }
        match *seg {
            Seg::Move(p) => {
                start = p;
                cur = p;
            }
            Seg::Close => cur = start,
            _ => cur = seg.end().unwrap_or(cur),
        }
    }
    merge_cubics(segs, tol);
    simplify_lines(segs, tol);
}

fn simplify_lines(segs: &mut Vec<Seg>, tol: f64) {
    let mut out = Vec::with_capacity(segs.len());
    let mut cur = Pt::new(0.0, 0.0);
    let mut start = cur;
    let mut i = 0;
    while i < segs.len() {
        if let Seg::Line(_) = segs[i] {
            let mut run = vec![cur];
            while let Some(Seg::Line(p)) = segs.get(i) {
                run.push(*p);
                i += 1;
            }
            let mut keep = vec![false; run.len()];
            keep[0] = true;
            keep[run.len() - 1] = true;
            douglas_peucker(&run, 0, run.len() - 1, tol, &mut keep);
            for (p, k) in run.iter().zip(&keep).skip(1) {
                if *k {
                    out.push(Seg::Line(*p));
                }
            }
            cur = *run.last().unwrap_or(&cur);
            continue;
        }
        let seg = segs[i];
        match seg {
            Seg::Move(p) => {
                start = p;
                cur = p;
            }
            Seg::Close => cur = start,
            _ => cur = seg.end().unwrap_or(cur),
        }
        out.push(seg);
        i += 1;
    }
    *segs = out;
}

fn douglas_peucker(pts: &[Pt], first: usize, last: usize, tol: f64, keep: &mut [bool]) {
    // Iterative to keep stack use flat on long polylines.
    let mut stack = vec![(first, last)];
    while let Some((a, b)) = stack.pop() {
        if b <= a + 1 {
            continue;
        }
        let (mut worst, mut worst_d) = (a, -1.0);
        for (k, p) in pts.iter().enumerate().take(b).skip(a + 1) {
            let d = dist_to_segment(*p, pts[a], pts[b]);
            if d > worst_d {
                worst = k;
                worst_d = d;
            }
        }
        if worst_d > tol {
            keep[worst] = true;
            stack.push((a, worst));
            stack.push((worst, b));
        }
    }
}

fn merge_cubics(segs: &mut Vec<Seg>, tol: f64) {
    let mut out: Vec<Seg> = Vec::with_capacity(segs.len());
    // Start point of the last segment in `out`.
    let mut last_start = Pt::new(0.0, 0.0);
    let mut cur = last_start;
    let mut start = cur;
    for &seg in segs.iter() {
        if let (Seg::Cubic(b1, b2, b3), Some(&Seg::Cubic(a1, a2, a3))) = (seg, out.last())
            && let Some(merged) = merge_pair(last_start, a1, a2, a3, b1, b2, b3, tol)
        {
            out.pop();
            out.push(merged);
            cur = b3;
            continue;
        }
        last_start = cur;
        match seg {
            Seg::Move(p) => {
                start = p;
                cur = p;
            }
            Seg::Close => cur = start,
            _ => cur = seg.end().unwrap_or(cur),
        }
        out.push(seg);
    }
    *segs = out;
}

/// One cubic that matches cubic A (p0 a1 a2 a3) followed by cubic B (a3 b1 b2 b3) within `tol`.
#[allow(clippy::too_many_arguments)]
fn merge_pair(p0: Pt, a1: Pt, a2: Pt, a3: Pt, b1: Pt, b2: Pt, b3: Pt, tol: f64) -> Option<Seg> {
    let u = a3.sub(a2);
    let v = b1.sub(a3);
    let (lu, lv) = (u.len(), v.len());
    if lu <= 0.0 || lv <= 0.0 || u.dot(v) <= 0.0 {
        return None;
    }
    // Tangent continuity at the joint.
    if u.cross(v).abs() > tol * (lu + lv) {
        return None;
    }
    let t = lu / (lu + lv);
    if !(0.02..=0.98).contains(&t) {
        return None;
    }
    let c1 = p0.add(a1.sub(p0).mul(1.0 / t));
    let c2 = b3.add(b2.sub(b3).mul(1.0 / (1.0 - t)));
    if !(c1.is_finite() && c2.is_finite()) {
        return None;
    }
    const SAMPLES: [f64; 7] = [0.1, 0.25, 0.4, 0.5, 0.6, 0.75, 0.9];
    for s in SAMPLES {
        let on_a = cubic_at(p0, a1, a2, a3, s);
        if on_a.sub(cubic_at(p0, c1, c2, b3, t * s)).len() > tol {
            return None;
        }
        let on_b = cubic_at(a3, b1, b2, b3, s);
        if on_b.sub(cubic_at(p0, c1, c2, b3, t + (1.0 - t) * s)).len() > tol {
            return None;
        }
    }
    Some(Seg::Cubic(c1, c2, b3))
}

fn cubic_at(p0: Pt, p1: Pt, p2: Pt, p3: Pt, t: f64) -> Pt {
    let mt = 1.0 - t;
    p0.mul(mt * mt * mt).add(p1.mul(3.0 * mt * mt * t)).add(p2.mul(3.0 * mt * t * t)).add(p3.mul(t * t * t))
}

fn dist_to_segment(p: Pt, a: Pt, b: Pt) -> f64 {
    let ab = b.sub(a);
    let len2 = ab.dot(ab);
    if len2 == 0.0 {
        return p.sub(a).len();
    }
    let t = (p.sub(a).dot(ab) / len2).clamp(0.0, 1.0);
    p.sub(a.add(ab.mul(t))).len()
}

/// One value of an encoding: a number token (a range of the segment's token buffer) or an arc
/// flag.
#[derive(Clone, Copy)]
enum Item {
    Num(u32, u32),
    Flag(bool),
}

/// One way to write a segment: a command letter and its parameters.
#[derive(Clone, Copy)]
struct Encoding {
    letter: char,
    items: [Item; 7],
    count: usize,
}

impl Encoding {
    fn new(letter: char, values: &[Item]) -> Self {
        let mut items = [Item::Flag(false); 7];
        items[..values.len()].copy_from_slice(values);
        Self { letter, items, count: values.len() }
    }

    fn items(&self) -> &[Item] {
        &self.items[..self.count]
    }

    /// Characters this encoding adds after a writer in state `sep`.
    fn len(&self, mut sep: Separators, with_letter: bool, tokens: &str) -> usize {
        let mut len = if with_letter { sep.letter_len() } else { 0 };
        for item in self.items() {
            len += match *item {
                Item::Num(a, b) => sep.token_len(&tokens[a as usize..b as usize]),
                Item::Flag(_) => sep.flag_len(),
            };
        }
        len
    }
}

fn serialize(segs: &[Seg], grid: Precision, angle: Precision) -> String {
    let mut out = String::with_capacity(segs.len() * 12);
    let mut w = NumberWriter::new(&mut out);
    // Formatted number tokens of the current segment, shared by its encodings.
    let mut tokens = String::with_capacity(128);
    let mut encodings: Vec<Encoding> = Vec::with_capacity(6);
    // The command whose parameters may continue implicitly.
    let mut implicit: Option<char> = None;
    let mut cur = Pt::new(0.0, 0.0);
    let mut start = cur;
    let mut prev_cubic_ctrl: Option<Pt> = None;
    let mut prev_quad_ctrl: Option<Pt> = None;

    for seg in segs {
        tokens.clear();
        encodings.clear();
        let mut num = |v: f64, p: Precision| {
            let a = tokens.len() as u32;
            number::write_at(&mut tokens, v, p, Syntax::Svg);
            Item::Num(a, tokens.len() as u32)
        };
        let mut next_cubic: Option<Pt> = None;
        let mut next_quad: Option<Pt> = None;
        match *seg {
            Seg::Move(p) => {
                let abs = [num(p.x, grid), num(p.y, grid)];
                let rel = [num(p.x - cur.x, grid), num(p.y - cur.y, grid)];
                encodings.push(Encoding::new('M', &abs));
                encodings.push(Encoding::new('m', &rel));
            }
            Seg::Line(p) => {
                if p.y == cur.y {
                    encodings.push(Encoding::new('H', &[num(p.x, grid)]));
                    encodings.push(Encoding::new('h', &[num(p.x - cur.x, grid)]));
                }
                if p.x == cur.x {
                    encodings.push(Encoding::new('V', &[num(p.y, grid)]));
                    encodings.push(Encoding::new('v', &[num(p.y - cur.y, grid)]));
                }
                let abs = [num(p.x, grid), num(p.y, grid)];
                let rel = [num(p.x - cur.x, grid), num(p.y - cur.y, grid)];
                encodings.push(Encoding::new('L', &abs));
                encodings.push(Encoding::new('l', &rel));
            }
            Seg::Cubic(a, b, p) => {
                let abs =
                    [num(a.x, grid), num(a.y, grid), num(b.x, grid), num(b.y, grid), num(p.x, grid), num(p.y, grid)];
                let rel = [
                    num(a.x - cur.x, grid),
                    num(a.y - cur.y, grid),
                    num(b.x - cur.x, grid),
                    num(b.y - cur.y, grid),
                    num(p.x - cur.x, grid),
                    num(p.y - cur.y, grid),
                ];
                let reflected = prev_cubic_ctrl.map_or(cur, |c| c.reflect(cur).round(grid));
                if a == reflected {
                    encodings.push(Encoding::new('S', &abs[2..]));
                    encodings.push(Encoding::new('s', &rel[2..]));
                }
                encodings.push(Encoding::new('C', &abs));
                encodings.push(Encoding::new('c', &rel));
                next_cubic = Some(b);
            }
            Seg::Quad(a, p) => {
                let abs = [num(a.x, grid), num(a.y, grid), num(p.x, grid), num(p.y, grid)];
                let rel =
                    [num(a.x - cur.x, grid), num(a.y - cur.y, grid), num(p.x - cur.x, grid), num(p.y - cur.y, grid)];
                let reflected = prev_quad_ctrl.map_or(cur, |c| c.reflect(cur).round(grid));
                if a == reflected {
                    encodings.push(Encoding::new('T', &abs[2..]));
                    encodings.push(Encoding::new('t', &rel[2..]));
                }
                encodings.push(Encoding::new('Q', &abs));
                encodings.push(Encoding::new('q', &rel));
                next_quad = Some(a);
            }
            Seg::Arc { rx, ry, rot, large, sweep, to } => {
                // Radii are already rounded (and never to zero).
                let head = [num(rx, Precision::Exact), num(ry, Precision::Exact), num(rot, angle)];
                let flags = [Item::Flag(large), Item::Flag(sweep)];
                let abs = [head[0], head[1], head[2], flags[0], flags[1], num(to.x, grid), num(to.y, grid)];
                let rel =
                    [head[0], head[1], head[2], flags[0], flags[1], num(to.x - cur.x, grid), num(to.y - cur.y, grid)];
                encodings.push(Encoding::new('A', &abs));
                encodings.push(Encoding::new('a', &rel));
            }
            Seg::Close => {
                w.letter('z');
                implicit = None;
                cur = start;
                prev_cubic_ctrl = None;
                prev_quad_ctrl = None;
                continue;
            }
        }
        let can_omit = |c: &Encoding| match implicit {
            Some('M') => c.letter == 'L',
            Some('m') => c.letter == 'l',
            Some(prev) => prev == c.letter && !matches!(c.letter, 'M' | 'm'),
            None => false,
        };
        let Some(best) = encodings.iter().min_by_key(|c| c.len(w.state, !can_omit(c), &tokens)).copied() else {
            continue;
        };
        if !can_omit(&best) {
            w.letter(best.letter);
        }
        for item in best.items() {
            match *item {
                Item::Num(a, b) => w.token(&tokens[a as usize..b as usize]),
                Item::Flag(f) => w.flag(f),
            }
        }
        implicit = Some(best.letter);
        match *seg {
            Seg::Move(p) => {
                // The renderer's current point is the reconstructed one; on the grid it equals p.
                start = p;
                cur = p;
            }
            _ => cur = seg.end().unwrap_or(cur),
        }
        prev_cubic_ctrl = next_cubic;
        prev_quad_ctrl = next_quad;
    }
    out
}

/// Writes a list of numbers (points, dash arrays, coordinate lists) with minimal separators.
pub(crate) fn write_numbers(values: &[f64], precision: Precision) -> String {
    let mut out = String::new();
    let mut w = NumberWriter::new(&mut out);
    for &v in values {
        w.number(v, precision);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opt(p: u8) -> PathOptions {
        PathOptions { precision: Precision::Decimals(p), simplify: None, keep_vertices: false }
    }

    fn exact() -> PathOptions {
        PathOptions { precision: Precision::Exact, simplify: None, keep_vertices: false }
    }

    #[test]
    fn shortest_commands() {
        let p = Path::parse("M 10 10 L 20 10 L 20 20 L 10 20 Z").unwrap();
        assert_eq!(p.write(&exact()), "M10 10H20V20H10z");
        let p = Path::parse("M0,0 L10,10 L20,20 L30,30").unwrap();
        assert_eq!(p.write(&exact()), "M0 0 10 10 20 20 30 30");
        let p = Path::parse("M0 0 C 0 10 10 10 10 0 C 10 -10 20 -10 20 0").unwrap();
        assert_eq!(p.write(&exact()), "M0 0C0 10 10 10 10 0S20-10 20 0");
        let p = Path::parse("M0 0 Q 5 5 10 0 T 20 0").unwrap();
        assert_eq!(p.write(&exact()), "M0 0Q5 5 10 0T20 0");
        let p = Path::parse("M0 0 A 5 5 30 0 1 10 0").unwrap();
        assert_eq!(p.write(&exact()), "M0 0A5 5 0 0110 0");
    }

    #[test]
    fn rounding_and_lossless() {
        let p = Path::parse("M10.123456 20.987654 L 30.5 40.25").unwrap();
        assert_eq!(p.write(&opt(2)), "M10.12 20.99 30.5 40.25");
        let p = Path::parse("m10.5 0.25 l0.25 0.125 l-0.75 0.125").unwrap();
        assert_eq!(p.write(&exact()), "M10.5.25l.25.125L10 .5");
    }

    #[test]
    fn removes_redundant_segments() {
        let p = Path::parse("M0 0 M5 5 L5 5 L10 5 L10 10 L5 5 Z M3 3").unwrap();
        assert_eq!(p.write(&exact()), "M5 5h5v5z");
        // A lone zero-length subpath draws a dot with round caps: keep it.
        let p = Path::parse("M5 5 L5 5").unwrap();
        assert_eq!(p.write(&exact()), "M5 5H5");
        // After a close, a zero-length segment starts its own subpath (and its own dot).
        let p = Path::parse("M0 0 L10 0 L10 10 Z L0 0").unwrap();
        assert_eq!(p.write(&exact()), "M0 0H10V10zH0");
        let keep = PathOptions { keep_vertices: true, ..exact() };
        assert_eq!(Path::parse("M0 0 M5 5 L5 5").unwrap().write(&keep), "M0 0M5 5H5");
    }

    #[test]
    fn bounds_cover_the_geometry() {
        let b = Path::parse("M10 10 C0 30 40 30 30 10 Z").unwrap().bounds().unwrap();
        assert_eq!(b, [0.0, 10.0, 40.0, 30.0]);
        // A half circle of radius 5 bulging to y = -5 lies within the bound.
        let b = Path::parse("M0 0 A5 5 0 0 1 10 0").unwrap().bounds().unwrap();
        assert!(b[1] <= -5.0 && b[2] >= 10.0);
        // Radii too small are scaled up to fit the chord.
        let b = Path::parse("M0 0 A1 1 0 0 1 100 0").unwrap().bounds().unwrap();
        assert!(b[1] <= -50.0);
        assert_eq!(Path::parse("").unwrap().bounds(), None);
    }

    #[test]
    fn stroke_reach_follows_corners() {
        let factor = |d: &str| Path::parse(d).unwrap().stroke_factor(4.0);
        // Rounded rectangle: every join is smooth.
        assert!((factor("M2 0h6c1 0 2 1 2 2v6c0 1-1 2-2 2H2c-1 0-2-1-2-2V2c0-1 1-2 2-2z") - 1.0).abs() < 1e-9);
        // Square corners: √2.
        assert!((factor("M0 0h10v10H0z") - std::f64::consts::SQRT_2).abs() < 1e-9);
        // A sharp spike is limited by the miter limit; open ends get square caps.
        assert_eq!(factor("M0 0 10 1 0 2z"), 4.0);
        assert!((factor("M0 0h10") - std::f64::consts::SQRT_2).abs() < 1e-9);
        assert_eq!(factor("M0 0a5 5 0 0 1 10 0z"), 4.0);
    }

    #[test]
    fn simplification() {
        let p = Path::parse("M0 0 L1 0.001 L2 0 L3 0 L3 5 C3 5 3 7 3 10").unwrap();
        let o = PathOptions { simplify: Some(0.01), ..opt(2) };
        assert_eq!(p.write(&o), "M0 0H3V10");
        // A spike is not collinear even though its points lie on one line.
        let p = Path::parse("M0 0 L10 0 L5 0").unwrap();
        assert_eq!(p.write(&o), "M0 0H10 5");
        // Two halves of one cubic merge back.
        let p = Path::parse("M0 0C0 5 3.75 7.5 7.5 7.5C11.25 7.5 15 5 15 0").unwrap();
        assert_eq!(p.write(&PathOptions { simplify: Some(0.01), ..opt(3) }), "M0 0C0 10 15 10 15 0");
    }

    #[test]
    fn transforms_arcs_exactly() {
        let mut p = Path::parse("M0 0 A10 5 0 0 1 20 0").unwrap();
        p.transform(&Matrix { a: 0.0, b: 2.0, c: -2.0, d: 0.0, e: 0.0, f: 0.0 }, None);
        let Seg::Arc { rx, ry, rot, sweep, to, .. } = p.segs[1] else { panic!() };
        assert!((rx - 20.0).abs() < 1e-9 && (ry - 10.0).abs() < 1e-9);
        assert!((rot.rem_euclid(180.0) - 90.0).abs() < 1e-9);
        assert!(sweep);
        assert!((to.x - 0.0).abs() < 1e-9 && (to.y - 40.0).abs() < 1e-9);
        let mut f = Path::parse("M0 0 A10 10 0 0 1 20 0").unwrap();
        f.transform(&Matrix { a: -1.0, ..Matrix::IDENTITY }, None);
        assert!(matches!(f.segs[1], Seg::Arc { sweep: false, .. }));
    }

    #[test]
    fn rejects_bad_data() {
        assert!(Path::parse("M0 0 L").is_none());
        assert!(Path::parse("L 0 0").is_none());
        assert!(Path::parse("M1e400 0").is_none());
        assert_eq!(Path::parse("").unwrap().write(&exact()), "");
        assert_eq!(Path::parse("M 0 0 z z").unwrap().write(&exact()), "M0 0zz");
    }
}
