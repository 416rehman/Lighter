//! A conservative pixel region for every changed or animated primitive.
use super::*;
const GRID: i32 = 32;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PxRect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl PxRect {
    pub fn new(x0: i32, y0: i32, x1: i32, y1: i32) -> PxRect {
        PxRect { x0, y0, x1, y1 }
    }
    pub fn is_empty(&self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }
    pub fn inter(&self, o: &PxRect) -> PxRect {
        PxRect { x0: self.x0.max(o.x0), y0: self.y0.max(o.y0), x1: self.x1.min(o.x1), y1: self.y1.min(o.y1) }
    }
    pub fn union(&self, o: &PxRect) -> PxRect {
        if self.is_empty() {
            return *o;
        }
        if o.is_empty() {
            return *self;
        }
        PxRect { x0: self.x0.min(o.x0), y0: self.y0.min(o.y0), x1: self.x1.max(o.x1), y1: self.y1.max(o.y1) }
    }
    pub fn area(&self) -> i64 {
        if self.is_empty() { 0 } else { i64::from(self.x1 - self.x0) * i64::from(self.y1 - self.y0) }
    }
    pub(super) fn grow(&self, d: i32) -> PxRect {
        PxRect { x0: self.x0 - d, y0: self.y0 - d, x1: self.x1 + d, y1: self.y1 + d }
    }
    pub(super) fn of_f(x0: f32, y0: f32, x1: f32, y1: f32) -> PxRect {
        PxRect { x0: x0.floor() as i32, y0: y0.floor() as i32, x1: x1.ceil() as i32, y1: y1.ceil() as i32 }
    }
}

impl Raster {
    /// 32 px grid, row runs merged vertically; the whole frame past half.
    pub(super) fn merge(&mut self, damage: &[PxRect], frame: PxRect) -> Vec<PxRect> {
        let tw = (frame.x1 + GRID - 1) / GRID;
        let th = (frame.y1 + GRID - 1) / GRID;
        self.grid.clear();
        self.grid.resize((tw * th) as usize, false);
        let mut marked = 0usize;
        for d in damage {
            let r = d.inter(&frame);
            if r.is_empty() {
                continue;
            }
            for ty in r.y0 / GRID..=(r.y1 - 1) / GRID {
                for tx in r.x0 / GRID..=(r.x1 - 1) / GRID {
                    let i = (ty * tw + tx) as usize;
                    if !self.grid[i] {
                        self.grid[i] = true;
                        marked += 1;
                    }
                }
            }
        }
        if marked * 2 > self.grid.len() {
            return vec![frame];
        }
        let mut out: Vec<PxRect> = Vec::new();
        let mut open: Vec<usize> = Vec::new();
        for ty in 0..th {
            let mut next_open = Vec::new();
            let mut tx = 0;
            while tx < tw {
                if !self.grid[(ty * tw + tx) as usize] {
                    tx += 1;
                    continue;
                }
                let s = tx;
                while tx < tw && self.grid[(ty * tw + tx) as usize] {
                    tx += 1;
                }
                let r = PxRect::new(s * GRID, ty * GRID, (tx * GRID).min(frame.x1), ((ty + 1) * GRID).min(frame.y1));
                if let Some(&oi) = open.iter().find(|&&oi| out[oi].x0 == r.x0 && out[oi].x1 == r.x1) {
                    out[oi].y1 = r.y1;
                    next_open.push(oi);
                } else {
                    out.push(r);
                    next_open.push(out.len() - 1);
                }
            }
            open = next_open;
        }
        out
    }
}
pub(super) fn prim_box(p: &Prim, g: &Globals) -> PxRect {
    match quad(p, g.size_px, &PxRect::new(0, 0, g.size_px.0 as i32, g.size_px.1 as i32)) {
        Some(q) => PxRect::new(q[0] as i32, q[1] as i32, q[2] as i32, q[3] as i32),
        None => PxRect::default(),
    }
}

pub(super) fn diff_layer(old: &[Prim], new: &[Prim], g: &Globals, damage: &mut Vec<PxRect>) {
    if old.len() == new.len() {
        for (a, b) in old.iter().zip(new) {
            if a != b {
                damage.extend(changed_damage(a, b, g));
            }
        }
        return;
    }

    // Insertions can also change paint order. Only a matching prefix and suffix are
    // guaranteed to preserve the same relative ordering.
    let start = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let end = old[start..].iter().rev().zip(new[start..].iter().rev()).take_while(|(a, b)| a == b).count();
    for p in old[start..old.len() - end].iter().chain(&new[start..new.len() - end]) {
        damage.push(prim_box(p, g));
    }
}

/// Damage of a prim changed in place: edge strips for a rect whose geometry alone changed,
/// the animated rows for a develop whose front moved, the divider band for the loupe.
fn changed_damage(a: &Prim, b: &Prim, g: &Globals) -> Vec<PxRect> {
    let same_but = |f: fn(&mut Prim)| {
        let (mut x, mut y) = (*a, *b);
        f(&mut x);
        f(&mut y);
        x == y
    };
    if a.kind == kind::RECT && b.kind == kind::RECT && same_but(|p| p.rect = [0.0; 4]) {
        let pad = (a.p0[0].max(b.p0[0]) + a.p0[1].max(b.p0[1])).ceil() as i32 + 3;
        let ra = PxRect::of_f(a.rect[0], a.rect[1], a.rect[0] + a.rect[2], a.rect[1] + a.rect[3]);
        let rb = PxRect::of_f(b.rect[0], b.rect[1], b.rect[0] + b.rect[2], b.rect[1] + b.rect[3]);
        let u = ra.union(&rb).grow(pad);
        let mut out = Vec::new();
        // Coverage changes even if an edge stays in the same pixel.
        for (e0, e1, vertical) in [
            (a.rect[0], b.rect[0], true),
            (a.rect[0] + a.rect[2], b.rect[0] + b.rect[2], true),
            (a.rect[1], b.rect[1], false),
            (a.rect[1] + a.rect[3], b.rect[1] + b.rect[3], false),
        ] {
            if e0 == e1 {
                continue;
            }
            let (lo, hi) = (e0.min(e1).floor() as i32 - pad, e0.max(e1).ceil() as i32 + pad);
            out.push(if vertical { PxRect::new(lo, u.y0, hi, u.y1) } else { PxRect::new(u.x0, lo, u.x1, hi) });
        }
        if out.is_empty() {
            out.push(ra.union(&rb).grow(pad));
        }
        return out;
    }
    if a.kind == kind::DEVELOP
        && b.kind == kind::DEVELOP
        && b.flags & 2 != 0
        && same_but(|p| {
            p.p0[0] = 0.0;
            p.p0[1] = 0.0;
        })
    {
        let fa = a.rect[1] + a.rect[3] * (1.0 - a.p0[0]);
        let fb = b.rect[1] + b.rect[3] * (1.0 - b.p0[0]);
        let bot = fa.max(fb) + 7.0 * b.p0[2] + 2.0;
        let pb = prim_box(b, g);
        return vec![PxRect::new(pb.x0, pb.y0, pb.x1, (bot.ceil() as i32).min(pb.y1))];
    }

    if a.kind == kind::COLOR_IMAGE
        && b.kind == kind::COLOR_IMAGE
        && same_but(|p| p.clip = [0.0; 4])
        && a.clip[1] == b.clip[1]
        && a.clip[3] == b.clip[3]
    {
        let old = prim_box(a, g);
        let new = prim_box(b, g);
        let area = old.union(&new);
        if !old.is_empty() && !new.is_empty() {
            return [(old.x0, new.x0), (old.x1, new.x1)]
                .into_iter()
                .filter(|(x, y)| x != y)
                .map(|(x, y)| PxRect::new(x.min(y), area.y0, x.max(y), area.y1))
                .collect();
        }
    }
    vec![prim_box(a, g).grow(1), prim_box(b, g).grow(1)]
}

/// Prims whose pixels change with time alone.
pub(super) fn animated_damage(p: &Prim, g: &Globals, damage: &mut Vec<PxRect>) {
    match p.kind {
        kind::FIELD if p.flags & 1 == 0 => damage.push(prim_box(p, g)),
        kind::DEVELOP if p.flags & 3 == 0 => damage.push(prim_box(p, g)),
        kind::DEVELOP if p.flags & 1 == 0 => {
            let front_y = p.rect[1] + p.rect[3] * (1.0 - p.p0[0]);
            let bot = front_y + 7.0 * p.p0[2] + 2.0;
            let pb = prim_box(p, g);
            damage.push(PxRect::new(pb.x0, pb.y0, pb.x1, (bot.ceil() as i32).min(pb.y1)));
        }
        _ => {}
    }
}

/// The pixel rectangle `p` paints opaquely, if any.
pub(super) fn cover_rect(p: &Prim, g: &Globals) -> Option<PxRect> {
    if p.color[3] < 1.0 || p.mask[0] < 1.0 {
        return None;
    }
    let frame = PxRect::new(0, 0, g.size_px.0 as i32, g.size_px.1 as i32);
    let c = match p.kind {
        // Pixel centres inside the quad are painted at full alpha (no edge coverage).
        kind::IMAGE | kind::DEVELOP => {
            let q = quad(p, g.size_px, &frame)?;
            PxRect::new(q[0] as i32, q[1] as i32, q[2] as i32, q[3] as i32)
        }
        kind::RECT if p.p0[1] <= 0.0 && p.p0[0] <= 0.5 => {
            let clip = prim_box(p, g);
            PxRect::new(
                (p.rect[0] + 1.0).ceil() as i32,
                (p.rect[1] + 1.0).ceil() as i32,
                (p.rect[0] + p.rect[2] - 1.0).floor() as i32,
                (p.rect[1] + p.rect[3] - 1.0).floor() as i32,
            )
            .inter(&clip)
        }
        _ => return None,
    };
    let mut c = c.inter(&frame);
    if g.radius > 0.0 {
        // Keep clear of the window's rounded corners and its 1 px edge.
        let k = g.radius.ceil() as i32 + 2;
        c = c.inter(&PxRect::new(1, k, frame.x1 - 1, frame.y1 - k));
    }
    (!c.is_empty()).then_some(c)
}
