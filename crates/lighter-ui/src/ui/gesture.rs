//! Touch gestures: tap, scrub, long press and pinch from raw contacts.
//!
//! Mouse and pen hover and press like a mouse and never come through here. Touch has no hover:
//! a contact is a tap until it travels more than the 10 px slop (then a scrub) or is held for
//! 400 ms within it (a long press, fired from the one `next_wake` deadline the recogniser
//! reports, never from a polling frame). A second finger turns the gesture into a pinch and
//! cancels whatever the first finger was doing; nothing fires again until every finger lifts.

use crate::layout::Point;

/// Where a pointer comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PointerKind {
    Mouse,
    Touch,
    Pen,
}

impl PointerKind {
    /// Travel before a press becomes a drag (mouse 4, pen 6, touch 10).
    pub fn slop(self) -> f32 {
        match self {
            PointerKind::Mouse => crate::theme::geometry::DRAG_SLOP,
            PointerKind::Pen => PEN_SLOP,
            PointerKind::Touch => TOUCH_SLOP,
        }
    }
}

pub const TOUCH_SLOP: f32 = 10.0;
pub const PEN_SLOP: f32 = 6.0;
/// A touch held this long within the slop is a long press.
pub const LONG_PRESS: f64 = 0.4;

/// What the contacts mean.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Gesture {
    /// The first finger touched down.
    Down(Point),
    /// It lifted within the slop before the long press.
    Tap(Point),
    /// It travelled past the slop; moves follow.
    ScrubStart(Point),
    ScrubMove(Point),
    ScrubEnd(Point),
    /// It was held within the slop for 400 ms; moves follow as `ScrubMove`, the lift as
    /// `ScrubEnd`.
    LongPress(Point),
    /// Two fingers: their distance relative to the start, and their centroid.
    Pinch {
        scale: f32,
        centroid: Point,
    },
    /// The one-finger gesture was abandoned (a second finger, or the OS cancelled it).
    Cancel,
}

#[derive(Clone, Copy, Debug)]
struct Contact {
    id: u64,
    start: Point,
    at: Point,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Phase {
    Idle,
    /// One finger, still a possible tap or long press.
    Pending {
        since: f64,
    },
    Scrub,
    Held,
    Pinch {
        d0: f32,
    },
    /// A pinch ended or a gesture was cancelled: wait for every finger to lift.
    Spent,
}

/// Turns touch contacts into [`Gesture`]s.
#[derive(Debug)]
pub struct Recognizer {
    contacts: Vec<Contact>,
    phase: Phase,
}

impl Default for Recognizer {
    fn default() -> Self {
        Recognizer { contacts: Vec::new(), phase: Phase::Idle }
    }
}

fn centroid(a: Point, b: Point) -> Point {
    Point::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5)
}

impl Recognizer {
    /// A finger touched down.
    pub fn down(&mut self, id: u64, p: Point, now: f64, out: &mut Vec<Gesture>) {
        if self.contacts.iter().any(|c| c.id == id) {
            return;
        }
        self.contacts.push(Contact { id, start: p, at: p });
        match (self.phase, self.contacts.len()) {
            (Phase::Idle, 1) => {
                self.phase = Phase::Pending { since: now };
                out.push(Gesture::Down(p));
            }
            (Phase::Pending { .. } | Phase::Scrub | Phase::Held, 2) => {
                out.push(Gesture::Cancel);
                self.start_pinch();
            }
            (Phase::Spent, 2) => self.start_pinch(),
            _ => {}
        }
    }

    fn start_pinch(&mut self) {
        let d0 = self.contacts[0].at.distance(self.contacts[1].at).max(1.0);
        self.phase = Phase::Pinch { d0 };
    }

    /// A finger moved.
    pub fn moved(&mut self, id: u64, p: Point, out: &mut Vec<Gesture>) {
        let Some(i) = self.contacts.iter().position(|c| c.id == id) else { return };
        self.contacts[i].at = p;
        match self.phase {
            Phase::Pending { .. } if i == 0 && self.contacts[0].start.distance(p) > TOUCH_SLOP => {
                self.phase = Phase::Scrub;
                out.push(Gesture::ScrubStart(p));
            }
            Phase::Scrub | Phase::Held if i == 0 => out.push(Gesture::ScrubMove(p)),
            Phase::Pinch { d0 } if i < 2 => {
                let (a, b) = (self.contacts[0].at, self.contacts[1].at);
                out.push(Gesture::Pinch { scale: a.distance(b) / d0, centroid: centroid(a, b) });
            }
            _ => {}
        }
    }

    /// A finger lifted.
    pub fn up(&mut self, id: u64, p: Point, out: &mut Vec<Gesture>) {
        let Some(i) = self.contacts.iter().position(|c| c.id == id) else { return };
        self.contacts.remove(i);
        match self.phase {
            Phase::Pending { .. } => out.push(Gesture::Tap(p)),
            Phase::Scrub | Phase::Held => out.push(Gesture::ScrubEnd(p)),
            Phase::Pinch { .. } if self.contacts.len() >= 2 => self.start_pinch(),
            _ => {}
        }
        self.phase = if self.contacts.is_empty() {
            Phase::Idle
        } else if matches!(self.phase, Phase::Pinch { .. }) && self.contacts.len() >= 2 {
            self.phase
        } else {
            Phase::Spent
        };
    }

    /// The OS took the contact away (palm rejection, a system gesture).
    pub fn cancel(&mut self, id: u64, out: &mut Vec<Gesture>) {
        let Some(i) = self.contacts.iter().position(|c| c.id == id) else { return };
        self.contacts.remove(i);
        if matches!(self.phase, Phase::Pending { .. } | Phase::Scrub | Phase::Held) {
            out.push(Gesture::Cancel);
        }
        self.phase = if self.contacts.is_empty() { Phase::Idle } else { Phase::Spent };
    }

    /// Fires the long press once its deadline has passed.
    pub fn tick(&mut self, now: f64, out: &mut Vec<Gesture>) {
        if let Phase::Pending { since } = self.phase
            && now >= since + LONG_PRESS
            && let Some(c) = self.contacts.first()
        {
            self.phase = Phase::Held;
            out.push(Gesture::LongPress(c.at));
        }
    }

    /// When [`Recognizer::tick`] has something to fire.
    pub fn deadline(&self) -> Option<f64> {
        match self.phase {
            Phase::Pending { since } => Some(since + LONG_PRESS),
            _ => None,
        }
    }

    /// A finger is down.
    pub fn is_active(&self) -> bool {
        !self.contacts.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(f: impl FnOnce(&mut Recognizer, &mut Vec<Gesture>)) -> Vec<Gesture> {
        let mut r = Recognizer::default();
        let mut out = Vec::new();
        f(&mut r, &mut out);
        out
    }

    const P: Point = Point::new(100.0, 100.0);

    #[test]
    fn a_short_touch_within_the_slop_is_a_tap() {
        let out = run(|r, o| {
            r.down(1, P, 0.0, o);
            r.moved(1, Point::new(108.0, 104.0), o);
            r.tick(0.2, o);
            r.up(1, Point::new(108.0, 104.0), o);
        });
        assert_eq!(out, vec![Gesture::Down(P), Gesture::Tap(Point::new(108.0, 104.0))]);
    }

    #[test]
    fn travel_past_the_slop_scrubs() {
        let out = run(|r, o| {
            r.down(1, P, 0.0, o);
            r.moved(1, Point::new(111.0, 100.0), o);
            r.moved(1, Point::new(150.0, 100.0), o);
            r.tick(1.0, o);
            r.up(1, Point::new(150.0, 100.0), o);
        });
        assert_eq!(
            out,
            vec![
                Gesture::Down(P),
                Gesture::ScrubStart(Point::new(111.0, 100.0)),
                Gesture::ScrubMove(Point::new(150.0, 100.0)),
                Gesture::ScrubEnd(Point::new(150.0, 100.0)),
            ]
        );
    }

    #[test]
    fn holding_fires_one_long_press_at_its_deadline() {
        let mut r = Recognizer::default();
        let mut o = Vec::new();
        r.down(7, P, 1.0, &mut o);
        assert_eq!(r.deadline(), Some(1.4));
        r.tick(1.39, &mut o);
        assert_eq!(o, vec![Gesture::Down(P)]);
        r.tick(1.4, &mut o);
        assert_eq!(o.last(), Some(&Gesture::LongPress(P)));
        assert_eq!(r.deadline(), None, "no further wakes");
        r.moved(7, Point::new(140.0, 100.0), &mut o);
        r.up(7, Point::new(140.0, 100.0), &mut o);
        assert_eq!(
            &o[2..],
            &[Gesture::ScrubMove(Point::new(140.0, 100.0)), Gesture::ScrubEnd(Point::new(140.0, 100.0))]
        );
        assert!(!r.is_active());
    }

    #[test]
    fn a_second_finger_cancels_and_pinches() {
        let out = run(|r, o| {
            r.down(1, Point::new(100.0, 100.0), 0.0, o);
            r.down(2, Point::new(200.0, 100.0), 0.05, o);
            r.moved(2, Point::new(300.0, 100.0), o);
            r.up(2, Point::new(300.0, 100.0), o);
            // The remaining finger neither taps nor scrubs.
            r.moved(1, Point::new(400.0, 100.0), o);
            r.up(1, Point::new(400.0, 100.0), o);
        });
        assert_eq!(
            out,
            vec![Gesture::Down(P), Gesture::Cancel, Gesture::Pinch { scale: 2.0, centroid: Point::new(200.0, 100.0) },]
        );
    }

    #[test]
    fn cancel_abandons_the_gesture() {
        let out = run(|r, o| {
            r.down(1, P, 0.0, o);
            r.cancel(1, o);
            r.up(1, P, o);
        });
        assert_eq!(out, vec![Gesture::Down(P), Gesture::Cancel]);
    }

    #[test]
    fn slops_per_kind() {
        assert_eq!(PointerKind::Mouse.slop(), 4.0);
        assert_eq!(PointerKind::Pen.slop(), 6.0);
        assert_eq!(PointerKind::Touch.slop(), 10.0);
    }
}
