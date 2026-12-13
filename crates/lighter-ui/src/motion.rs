//! Motion system: one structure spring, one direct spring, one easing.
//!
//! Springs are integrated with the closed-form solution of the damped oscillator, so they are
//! exact for any frame time (120 Hz, 60 Hz, a hitch) and can be retargeted mid-flight without
//! losing velocity. Time is `f64` seconds from an arbitrary origin, supplied by the caller.

/// Spring constants with unit mass.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpringParams {
    pub stiffness: f32,
    pub damping: f32,
}

impl SpringParams {
    /// Window height, compartment, tile reflow, selection, underline, gear.
    pub const STRUCTURE: SpringParams = SpringParams { stiffness: 420.0, damping: 38.0 };
    /// Pointer-following: loupe divider, scrub values, dot-matrix lens.
    pub const DIRECT: SpringParams = SpringParams { stiffness: 900.0, damping: 60.0 };

    pub fn natural_frequency(self) -> f32 {
        self.stiffness.sqrt()
    }

    pub fn damping_ratio(self) -> f32 {
        self.damping / (2.0 * self.natural_frequency())
    }
}

/// A scalar spring. `precision` is the settle threshold in the value's own unit.
#[derive(Clone, Copy, Debug)]
pub struct Spring {
    pub params: SpringParams,
    value: f32,
    velocity: f32,
    target: f32,
    precision: f32,
}

impl Spring {
    pub fn new(params: SpringParams, value: f32) -> Spring {
        Spring { params, value, velocity: 0.0, target: value, precision: 1e-3 }
    }

    /// Settle threshold; pixel-valued springs use ~0.01 px.
    pub fn with_precision(mut self, precision: f32) -> Spring {
        self.precision = precision.max(f32::EPSILON);
        self
    }

    pub fn value(&self) -> f32 {
        self.value
    }

    pub fn velocity(&self) -> f32 {
        self.velocity
    }

    pub fn target(&self) -> f32 {
        self.target
    }

    /// Moves the rest point. Position and velocity are kept, so an interrupted motion bends
    /// smoothly toward the new target instead of restarting.
    pub fn set_target(&mut self, target: f32) {
        self.target = target;
    }

    /// Jumps to `value` at rest (reduced motion, first layout).
    pub fn snap(&mut self, value: f32) {
        self.value = value;
        self.target = value;
        self.velocity = 0.0;
    }

    /// Adds an impulse (px/s or unit/s), e.g. to make a retarget feel thrown.
    pub fn kick(&mut self, velocity: f32) {
        self.velocity += velocity;
    }

    pub fn is_settled(&self) -> bool {
        self.value == self.target && self.velocity == 0.0
    }

    /// Advances by `dt` seconds. Returns true while still moving.
    pub fn step(&mut self, dt: f32) -> bool {
        if self.is_settled() {
            return false;
        }
        let dt = dt.clamp(0.0, 0.25);
        let (y, v) = damped(self.params, self.value - self.target, self.velocity, dt);
        if y.abs() < self.precision && v.abs() < self.precision * 10.0 {
            self.snap(self.target);
            return false;
        }
        self.value = self.target + y;
        self.velocity = v;
        true
    }

    /// Steps normally, or snaps when reduced motion is on.
    pub fn step_with(&mut self, dt: f32, reduced: bool) -> bool {
        if reduced {
            let moving = !self.is_settled();
            self.snap(self.target);
            return moving;
        }
        self.step(dt)
    }
}

/// Closed-form displacement and velocity of `y'' = -k y - c y'` after `t` seconds.
fn damped(p: SpringParams, y0: f32, v0: f32, t: f32) -> (f32, f32) {
    let w0 = p.natural_frequency();
    let zeta = p.damping_ratio();
    if (zeta - 1.0).abs() < 1e-4 {
        let a = y0;
        let b = v0 + w0 * y0;
        let e = (-w0 * t).exp();
        let y = (a + b * t) * e;
        let v = (b - w0 * (a + b * t)) * e;
        (y, v)
    } else if zeta < 1.0 {
        let wd = w0 * (1.0 - zeta * zeta).sqrt();
        let a = y0;
        let b = (v0 + zeta * w0 * y0) / wd;
        let e = (-zeta * w0 * t).exp();
        let (s, c) = (wd * t).sin_cos();
        let y = e * (a * c + b * s);
        let v = e * ((b * wd - zeta * w0 * a) * c - (a * wd + zeta * w0 * b) * s);
        (y, v)
    } else {
        let root = (zeta * zeta - 1.0).sqrt();
        let r1 = -w0 * (zeta - root);
        let r2 = -w0 * (zeta + root);
        let c2 = (v0 - r1 * y0) / (r2 - r1);
        let c1 = y0 - c2;
        let (e1, e2) = ((r1 * t).exp(), (r2 * t).exp());
        (c1 * e1 + c2 * e2, c1 * r1 * e1 + c2 * r2 * e2)
    }
}

/// Four springs moving a rectangle (tile reflow, selection frame).
#[derive(Clone, Copy, Debug)]
pub struct SpringRect {
    pub x: Spring,
    pub y: Spring,
    pub w: Spring,
    pub h: Spring,
}

impl SpringRect {
    pub fn new(params: SpringParams, rect: [f32; 4]) -> SpringRect {
        let s = |v| Spring::new(params, v).with_precision(0.01);
        SpringRect { x: s(rect[0]), y: s(rect[1]), w: s(rect[2]), h: s(rect[3]) }
    }

    pub fn set_target(&mut self, rect: [f32; 4]) {
        self.x.set_target(rect[0]);
        self.y.set_target(rect[1]);
        self.w.set_target(rect[2]);
        self.h.set_target(rect[3]);
    }

    pub fn snap(&mut self, rect: [f32; 4]) {
        self.x.snap(rect[0]);
        self.y.snap(rect[1]);
        self.w.snap(rect[2]);
        self.h.snap(rect[3]);
    }

    pub fn value(&self) -> [f32; 4] {
        [self.x.value(), self.y.value(), self.w.value(), self.h.value()]
    }

    pub fn target(&self) -> [f32; 4] {
        [self.x.target(), self.y.target(), self.w.target(), self.h.target()]
    }

    pub fn step_with(&mut self, dt: f32, reduced: bool) -> bool {
        let a = self.x.step_with(dt, reduced);
        let b = self.y.step_with(dt, reduced);
        let c = self.w.step_with(dt, reduced);
        let d = self.h.step_with(dt, reduced);
        a | b | c | d
    }
}

/// `1 - (1 - t)^5`, the single easing of the design language.
pub fn ease_out_quint(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u * u * u
}

/// `1 - (1 - t)^3`, used for 420 ms count-ups where quint would look abrupt.
pub fn ease_out_cubic(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u
}

pub fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Durations in seconds.
pub mod duration {
    pub const FADE_IN: f64 = 0.180;
    pub const FADE_OUT: f64 = 0.120;
    pub const HOVER: f64 = 0.120;
    pub const NUMBER_ROLL: f64 = 0.140;
    pub const COUNT_UP: f64 = 0.420;
    pub const REDUCED_CROSSFADE: f64 = 0.080;
    pub const STAGGER_STEP: f64 = 0.008;
    pub const STAGGER_CAP: f64 = 0.200;
}

/// Delay of the `index`-th item of a staggered entrance: 8 ms apart, capped at 200 ms total.
pub fn stagger_delay(index: usize, reduced: bool) -> f64 {
    if reduced {
        return 0.0;
    }
    (index as f64 * duration::STAGGER_STEP).min(duration::STAGGER_CAP)
}

/// An opacity that eases toward a target with ease-out quint: in 180 ms, out 120 ms.
///
/// Retargeting starts from the current value with a duration proportional to the remaining
/// distance, so a quick hover in-out-in never jumps.
#[derive(Clone, Copy, Debug)]
pub struct Fade {
    from: f32,
    to: f32,
    start: f64,
    duration: f64,
    in_duration: f64,
    out_duration: f64,
}

impl Fade {
    pub fn new(value: f32) -> Fade {
        Fade::with_durations(value, duration::FADE_IN, duration::FADE_OUT)
    }

    pub fn with_durations(value: f32, in_duration: f64, out_duration: f64) -> Fade {
        Fade { from: value, to: value, start: 0.0, duration: 0.0, in_duration, out_duration }
    }

    pub fn target(&self) -> f32 {
        self.to
    }

    pub fn set(&mut self, target: f32, now: f64, reduced: bool) {
        if (target - self.to).abs() < f32::EPSILON {
            return;
        }
        let current = self.value(now);
        let full = if reduced {
            duration::REDUCED_CROSSFADE
        } else if target > current {
            self.in_duration
        } else {
            self.out_duration
        };
        let span = (target - current).abs().clamp(0.0, 1.0) as f64;
        self.from = current;
        self.to = target;
        self.start = now;
        self.duration = (full * span.max(0.25)).max(1e-6);
    }

    pub fn snap(&mut self, value: f32) {
        self.from = value;
        self.to = value;
        self.duration = 0.0;
    }

    pub fn value(&self, now: f64) -> f32 {
        if self.duration <= 0.0 {
            return self.to;
        }
        let t = ((now - self.start) / self.duration) as f32;
        if t >= 1.0 {
            return self.to;
        }
        self.from + (self.to - self.from) * ease_out_quint(t)
    }

    pub fn is_animating(&self, now: f64) -> bool {
        self.duration > 0.0 && now < self.start + self.duration
    }
}

/// A one-shot 0 → 1 progress with an easing, for entrances, count-ups and collapses.
#[derive(Clone, Copy, Debug)]
pub struct Tween {
    pub start: f64,
    pub duration: f64,
}

impl Tween {
    pub fn new(start: f64, duration: f64) -> Tween {
        Tween { start, duration: duration.max(1e-6) }
    }

    pub fn linear(&self, now: f64) -> f32 {
        ((now - self.start) / self.duration).clamp(0.0, 1.0) as f32
    }

    pub fn quint(&self, now: f64) -> f32 {
        ease_out_quint(self.linear(now))
    }

    pub fn done(&self, now: f64) -> bool {
        now >= self.start + self.duration
    }
}

/// Per-character roll of a monospace number.
///
/// Changed characters slide 6 px vertically with a 140 ms cross-fade; unchanged characters stay
/// still. Strings are aligned from the right so `9%` → `10%` rolls the tens digit in.
#[derive(Clone, Debug, Default)]
pub struct RollingText {
    current: String,
    previous: String,
    start: f64,
    duration: f64,
}

/// One character of a rolling string, ready to draw.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RollGlyph {
    pub ch: char,
    /// Column from the left of the current string (may be negative for a vanishing prefix).
    pub column: isize,
    /// Vertical offset in logical px (positive = down).
    pub dy: f32,
    pub alpha: f32,
}

impl RollingText {
    pub const DISTANCE: f32 = 6.0;

    pub fn new(text: impl Into<String>) -> RollingText {
        RollingText { current: text.into(), previous: String::new(), start: f64::NEG_INFINITY, duration: 0.0 }
    }

    pub fn text(&self) -> &str {
        &self.current
    }

    /// Sets a new value. Returns true when the text changed.
    pub fn set(&mut self, text: &str, now: f64, reduced: bool) -> bool {
        if text == self.current {
            return false;
        }
        self.previous = std::mem::replace(&mut self.current, text.to_owned());
        self.start = now;
        self.duration = if reduced { duration::REDUCED_CROSSFADE } else { duration::NUMBER_ROLL };
        true
    }

    /// Replaces the text without animation (count-ups set a new value every frame).
    pub fn set_immediate(&mut self, text: &str) {
        if text != self.current {
            self.current = text.to_owned();
            self.previous.clear();
            self.duration = 0.0;
        }
    }

    pub fn is_animating(&self, now: f64) -> bool {
        self.duration > 0.0 && now < self.start + self.duration
    }

    /// Glyphs to draw at `now`, with offsets and opacities. `reduced` replaces the slide with
    /// a pure cross-fade.
    pub fn glyphs(&self, now: f64, reduced: bool) -> Vec<RollGlyph> {
        let cur: Vec<char> = self.current.chars().collect();
        if !self.is_animating(now) {
            return cur
                .iter()
                .enumerate()
                .map(|(i, &ch)| RollGlyph { ch, column: i as isize, dy: 0.0, alpha: 1.0 })
                .collect();
        }
        let t = ease_out_quint(((now - self.start) / self.duration) as f32);
        let slide = if reduced { 0.0 } else { Self::DISTANCE };
        let prev: Vec<char> = self.previous.chars().collect();
        // Right alignment: column of prev char j in the current string's coordinates.
        let shift = cur.len() as isize - prev.len() as isize;
        let mut out = Vec::with_capacity(cur.len() + prev.len());
        for (i, &ch) in cur.iter().enumerate() {
            let pj = i as isize - shift;
            let old = (pj >= 0).then(|| prev.get(pj as usize).copied()).flatten();
            if old == Some(ch) {
                out.push(RollGlyph { ch, column: i as isize, dy: 0.0, alpha: 1.0 });
            } else {
                out.push(RollGlyph { ch, column: i as isize, dy: slide * (1.0 - t), alpha: t });
            }
        }
        for (j, &ch) in prev.iter().enumerate() {
            let col = j as isize + shift;
            let same = col >= 0 && cur.get(col as usize) == Some(&ch);
            if !same {
                out.push(RollGlyph { ch, column: col, dy: -slide * t, alpha: 1.0 - t });
            }
        }
        out
    }
}

/// Seconds since the first call on this thread's clock; the app's single time source.
#[derive(Clone, Copy, Debug)]
pub struct Clock {
    origin: std::time::Instant,
}

impl Clock {
    pub fn new() -> Clock {
        Clock { origin: std::time::Instant::now() }
    }

    pub fn origin(&self) -> std::time::Instant {
        self.origin
    }

    pub fn now(&self) -> f64 {
        self.origin.elapsed().as_secs_f64()
    }

    pub fn seconds_at(&self, instant: std::time::Instant) -> f64 {
        instant.saturating_duration_since(self.origin).as_secs_f64()
    }
}

impl Default for Clock {
    fn default() -> Self {
        Clock::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(spring: &mut Spring, seconds: f32, dt: f32) -> (f32, f32) {
        let mut t = 0.0;
        let (mut min, mut max) = (f32::MAX, f32::MIN);
        while t < seconds {
            spring.step(dt);
            min = min.min(spring.value());
            max = max.max(spring.value());
            t += dt;
        }
        (min, max)
    }

    #[test]
    fn structure_spring_converges_without_visible_overshoot() {
        let mut s = Spring::new(SpringParams::STRUCTURE, 0.0).with_precision(0.01);
        s.set_target(100.0);
        let (_, max) = run(&mut s, 1.0, 1.0 / 120.0);
        assert!(s.is_settled(), "settled after 1 s, value {}", s.value());
        assert_eq!(s.value(), 100.0);
        // ζ ≈ 0.93: overshoot must stay below a tenth of a pixel on a 100 px move.
        assert!(max < 100.1, "overshoot {max}");
    }

    #[test]
    fn direct_spring_is_critically_damped() {
        assert!((SpringParams::DIRECT.damping_ratio() - 1.0).abs() < 1e-6);
        let mut s = Spring::new(SpringParams::DIRECT, 0.0);
        s.set_target(1.0);
        let (_, max) = run(&mut s, 0.6, 1.0 / 240.0);
        assert!(max <= 1.0 + 1e-4);
        assert!(s.is_settled());
    }

    #[test]
    fn spring_is_frame_rate_independent() {
        let mut a = Spring::new(SpringParams::STRUCTURE, 0.0);
        let mut b = Spring::new(SpringParams::STRUCTURE, 0.0);
        a.set_target(1.0);
        b.set_target(1.0);
        for _ in 0..12 {
            a.step(1.0 / 120.0);
        }
        for _ in 0..6 {
            b.step(1.0 / 60.0);
        }
        assert!((a.value() - b.value()).abs() < 1e-4, "{} vs {}", a.value(), b.value());
    }

    #[test]
    fn retarget_mid_flight_keeps_velocity() {
        let mut s = Spring::new(SpringParams::STRUCTURE, 0.0);
        s.set_target(100.0);
        for _ in 0..6 {
            s.step(1.0 / 120.0);
        }
        let v_before = s.velocity();
        let x_before = s.value();
        assert!(v_before > 0.0);
        s.set_target(-50.0);
        assert_eq!(s.velocity(), v_before, "retarget must not reset velocity");
        s.step(1.0 / 120.0);
        // Still moving forward for a moment (momentum), then reverses.
        assert!(s.value() > x_before);
        run(&mut s, 1.5, 1.0 / 120.0);
        assert_eq!(s.value(), -50.0);
    }

    #[test]
    fn reduced_motion_snaps() {
        let mut s = Spring::new(SpringParams::STRUCTURE, 0.0);
        s.set_target(10.0);
        assert!(s.step_with(1.0 / 120.0, true));
        assert_eq!(s.value(), 10.0);
        assert!(!s.step_with(1.0 / 120.0, true));
    }

    #[test]
    fn easing_endpoints_and_monotonicity() {
        assert_eq!(ease_out_quint(0.0), 0.0);
        assert_eq!(ease_out_quint(1.0), 1.0);
        let mut last = 0.0;
        for i in 1..=100 {
            let v = ease_out_quint(i as f32 / 100.0);
            assert!(v >= last);
            last = v;
        }
        // Ease-out: most of the change happens early.
        assert!(ease_out_quint(0.25) > 0.75);
    }

    #[test]
    fn fade_uses_in_and_out_durations_and_retargets_smoothly() {
        let mut f = Fade::new(0.0);
        f.set(1.0, 0.0, false);
        assert!((f.value(0.180) - 1.0).abs() < 1e-6);
        assert!(f.value(0.05) > 0.5);
        f.set(0.0, 0.180, false);
        assert!(f.value(0.180 + 0.120) < 1e-6);
        // Interrupt halfway: starts from the current value, no jump.
        let mut g = Fade::new(0.0);
        g.set(1.0, 0.0, false);
        let mid = g.value(0.02);
        g.set(0.0, 0.02, false);
        assert!((g.value(0.02) - mid).abs() < 1e-6);
    }

    #[test]
    fn stagger_is_capped() {
        assert_eq!(stagger_delay(0, false), 0.0);
        assert!((stagger_delay(3, false) - 0.024).abs() < 1e-9);
        assert_eq!(stagger_delay(10_000, false), 0.200);
        assert_eq!(stagger_delay(5, true), 0.0);
    }

    #[test]
    fn number_roll_moves_only_changed_digits() {
        let mut r = RollingText::new("64%");
        assert!(r.set("65%", 0.0, false));
        let mid = r.glyphs(0.03, false);
        let six = mid.iter().find(|g| g.ch == '6').unwrap();
        assert_eq!((six.dy, six.alpha), (0.0, 1.0));
        let five = mid.iter().find(|g| g.ch == '5').unwrap();
        assert!(five.dy > 0.0 && five.alpha > 0.0 && five.alpha < 1.0);
        let four = mid.iter().find(|g| g.ch == '4').unwrap();
        assert!(four.dy < 0.0 && four.alpha < 1.0);
        let done = r.glyphs(0.2, false);
        assert_eq!(done.len(), 3);
        assert!(done.iter().all(|g| g.alpha == 1.0 && g.dy == 0.0));
    }

    #[test]
    fn number_roll_aligns_from_the_right() {
        let mut r = RollingText::new("9%");
        r.set("10%", 0.0, false);
        let g = r.glyphs(0.05, false);
        // '%' stays put at the last column.
        let pct: Vec<_> = g.iter().filter(|g| g.ch == '%').collect();
        assert_eq!(pct.len(), 1);
        assert_eq!(pct[0].column, 2);
        assert_eq!(pct[0].dy, 0.0);
    }
}
