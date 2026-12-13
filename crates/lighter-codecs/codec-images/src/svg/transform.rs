//! Affine transforms: parsing `transform` lists, composing, and writing the shortest equivalent.

use svgtypes::{TransformListParser, TransformListToken};

use super::number::{self, Precision, Syntax};

/// Row-vector affine matrix `[a c e; b d f; 0 0 1]` as in SVG `matrix(a b c d e f)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Matrix {
    pub a: f64,
    pub b: f64,
    pub c: f64,
    pub d: f64,
    pub e: f64,
    pub f: f64,
}

impl Matrix {
    pub(crate) const IDENTITY: Matrix = Matrix { a: 1.0, b: 0.0, c: 0.0, d: 1.0, e: 0.0, f: 0.0 };

    pub(crate) fn translate(tx: f64, ty: f64) -> Self {
        Matrix { e: tx, f: ty, ..Self::IDENTITY }
    }

    pub(crate) fn scale(sx: f64, sy: f64) -> Self {
        Matrix { a: sx, d: sy, ..Self::IDENTITY }
    }

    /// `self × other`: `other` is applied first, then `self` (SVG list order).
    pub(crate) fn then(&self, other: &Matrix) -> Matrix {
        Matrix {
            a: self.a * other.a + self.c * other.b,
            b: self.b * other.a + self.d * other.b,
            c: self.a * other.c + self.c * other.d,
            d: self.b * other.c + self.d * other.d,
            e: self.a * other.e + self.c * other.f + self.e,
            f: self.b * other.e + self.d * other.f + self.f,
        }
    }

    pub(crate) fn apply(&self, x: f64, y: f64) -> (f64, f64) {
        (self.a * x + self.c * y + self.e, self.b * x + self.d * y + self.f)
    }

    pub(crate) fn det(&self) -> f64 {
        self.a * self.d - self.b * self.c
    }

    pub(crate) fn is_finite(&self) -> bool {
        [self.a, self.b, self.c, self.d, self.e, self.f].iter().all(|v| v.is_finite())
    }

    pub(crate) fn is_identity(&self) -> bool {
        *self == Self::IDENTITY
    }

    pub(crate) fn is_translate(&self) -> bool {
        self.a == 1.0 && self.b == 0.0 && self.c == 0.0 && self.d == 1.0
    }

    /// Largest stretch factor of the linear part (its largest singular value).
    pub(crate) fn max_scale(&self) -> f64 {
        let p = (self.a * self.a + self.b * self.b + self.c * self.c + self.d * self.d) / 2.0;
        let q = ((self.a * self.a + self.b * self.b - self.c * self.c - self.d * self.d) / 2.0).powi(2)
            + (self.a * self.c + self.b * self.d).powi(2);
        (p + q.sqrt()).max(0.0).sqrt()
    }
}

/// One item of a transform list.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Item {
    Matrix(Matrix),
    Translate(f64, f64),
    Scale(f64, f64),
    Rotate(f64, f64, f64),
    SkewX(f64),
    SkewY(f64),
}

impl Item {
    fn matrix(&self) -> Matrix {
        match *self {
            Item::Matrix(m) => m,
            Item::Translate(x, y) => Matrix::translate(x, y),
            Item::Scale(x, y) => Matrix::scale(x, y),
            Item::Rotate(angle, cx, cy) => {
                let (s, c) = angle.to_radians().sin_cos();
                let r = Matrix { a: c, b: s, c: -s, d: c, e: 0.0, f: 0.0 };
                Matrix::translate(cx, cy).then(&r).then(&Matrix::translate(-cx, -cy))
            }
            Item::SkewX(a) => Matrix { c: a.to_radians().tan(), ..Matrix::IDENTITY },
            Item::SkewY(a) => Matrix { b: a.to_radians().tan(), ..Matrix::IDENTITY },
        }
    }
}

/// A parsed transform list.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Transform {
    pub items: Vec<Item>,
}

impl Transform {
    /// Parses a `transform` attribute. Returns `None` for malformed or non-finite values so
    /// callers leave them untouched.
    pub(crate) fn parse(s: &str) -> Option<Transform> {
        let mut items: Vec<Item> = Vec::new();
        for token in TransformListParser::from(s) {
            let item = match token.ok()? {
                TransformListToken::Matrix { a, b, c, d, e, f } => Item::Matrix(Matrix { a, b, c, d, e, f }),
                TransformListToken::Translate { tx, ty } => Item::Translate(tx, ty),
                TransformListToken::Scale { sx, sy } => Item::Scale(sx, sy),
                TransformListToken::Rotate { angle } => Item::Rotate(angle, 0.0, 0.0),
                TransformListToken::SkewX { angle } => Item::SkewX(angle),
                TransformListToken::SkewY { angle } => Item::SkewY(angle),
            };
            items.push(item);
        }
        // svgtypes splits rotate(a cx cy) into translate, rotate, translate; fold it back.
        let mut folded = Vec::with_capacity(items.len());
        let mut i = 0;
        while i < items.len() {
            if let (Item::Translate(x, y), Some(Item::Rotate(a, 0.0, 0.0)), Some(Item::Translate(nx, ny))) =
                (items[i], items.get(i + 1).copied(), items.get(i + 2).copied())
                && nx == -x
                && ny == -y
                && (x != 0.0 || y != 0.0)
            {
                folded.push(Item::Rotate(a, x, y));
                i += 3;
                continue;
            }
            folded.push(items[i]);
            i += 1;
        }
        let t = Transform { items: folded };
        t.matrix().is_finite().then_some(t)
    }

    pub(crate) fn matrix(&self) -> Matrix {
        self.items.iter().fold(Matrix::IDENTITY, |m, item| m.then(&item.matrix()))
    }
}

/// Rounding applied when writing a transform.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TransformPrecision {
    /// Translations, in the parent's user units.
    pub translate: Precision,
    /// Significant digits of scale factors and matrix coefficients; `None` keeps them exact.
    pub linear_digits: Option<u8>,
    /// Decimal places of angles in degrees.
    pub angle: Precision,
}

impl TransformPrecision {
    pub(crate) const EXACT: TransformPrecision =
        TransformPrecision { translate: Precision::Exact, linear_digits: None, angle: Precision::Exact };

    fn linear(&self, v: f64) -> f64 {
        match self.linear_digits {
            Some(d) => number::round_significant(v, d),
            None => v,
        }
    }
}

/// The shortest text for `t`: either its own items rounded, or a single simplified form of the
/// composed matrix. An identity transform yields an empty string.
pub(crate) fn write(t: &Transform, p: &TransformPrecision) -> String {
    let own = write_items(&t.items, p);
    let m = t.matrix();
    let candidates = [Some(own), simplified(&m, p)];
    let best = candidates.into_iter().flatten().min_by_key(String::len).unwrap_or_default();
    if is_identity_text(&best) { String::new() } else { best }
}

fn is_identity_text(s: &str) -> bool {
    s.is_empty() || Transform::parse(s).is_some_and(|t| t.matrix().is_identity())
}

fn write_items(items: &[Item], p: &TransformPrecision) -> String {
    let mut out = String::new();
    for item in items {
        match *item {
            Item::Matrix(m) => {
                let vals = [
                    p.linear(m.a),
                    p.linear(m.b),
                    p.linear(m.c),
                    p.linear(m.d),
                    p.translate.round(m.e),
                    p.translate.round(m.f),
                ];
                func(&mut out, "matrix", &vals);
            }
            Item::Translate(x, y) => {
                let (x, y) = (p.translate.round(x), p.translate.round(y));
                if y == 0.0 { func(&mut out, "translate", &[x]) } else { func(&mut out, "translate", &[x, y]) }
            }
            Item::Scale(x, y) => {
                let (x, y) = (p.linear(x), p.linear(y));
                if x == y { func(&mut out, "scale", &[x]) } else { func(&mut out, "scale", &[x, y]) }
            }
            Item::Rotate(a, cx, cy) => {
                let a = p.angle.round(a);
                let (cx, cy) = (p.translate.round(cx), p.translate.round(cy));
                if cx == 0.0 && cy == 0.0 {
                    func(&mut out, "rotate", &[a])
                } else {
                    func(&mut out, "rotate", &[a, cx, cy])
                }
            }
            Item::SkewX(a) => func(&mut out, "skewX", &[p.angle.round(a)]),
            Item::SkewY(a) => func(&mut out, "skewY", &[p.angle.round(a)]),
        }
    }
    out
}

/// A shorter equivalent of `m` built from translate/scale/rotate, when one exists exactly (or
/// within the requested rounding).
fn simplified(m: &Matrix, p: &TransformPrecision) -> Option<String> {
    let mut out = String::new();
    let (e, f) = (p.translate.round(m.e), p.translate.round(m.f));
    let (a, b, c, d) = (p.linear(m.a), p.linear(m.b), p.linear(m.c), p.linear(m.d));
    if b == 0.0 && c == 0.0 {
        if e != 0.0 || f != 0.0 {
            if f == 0.0 { func(&mut out, "translate", &[e]) } else { func(&mut out, "translate", &[e, f]) }
        }
        if a != 1.0 || d != 1.0 {
            if a == d { func(&mut out, "scale", &[a]) } else { func(&mut out, "scale", &[a, d]) }
        }
        return Some(out);
    }
    // Pure rotation (possibly about a point): a = d = cos, b = -c = sin.
    let exact = p.linear_digits.is_none();
    let tol = if exact { 0.0 } else { 10f64.powi(-i32::from(p.linear_digits.unwrap_or(6))) };
    if (m.a - m.d).abs() <= tol && (m.b + m.c).abs() <= tol && ((m.a * m.a + m.b * m.b) - 1.0).abs() <= tol.max(1e-12) {
        let angle = m.b.atan2(m.a).to_degrees();
        let angle_r = p.angle.round(angle);
        // Exact output must reproduce the coefficients bit for bit.
        if exact {
            let back = Item::Rotate(angle_r, 0.0, 0.0).matrix();
            if back.a != m.a || back.b != m.b {
                return None;
            }
        }
        if e == 0.0 && f == 0.0 {
            func(&mut out, "rotate", &[angle_r]);
            return Some(out);
        }
        // rotate(a cx cy) has translation (I - R)·c; solve for c.
        let (cos, sin) = (m.a, m.b);
        let det = (1.0 - cos) * (1.0 - cos) + sin * sin;
        if det > 1e-12 && !exact {
            let cx = ((1.0 - cos) * m.e - sin * m.f) / det;
            let cy = (sin * m.e + (1.0 - cos) * m.f) / det;
            let mut rot = String::new();
            func(&mut rot, "rotate", &[angle_r, p.translate.round(cx), p.translate.round(cy)]);
            let mut tr = String::new();
            func(&mut tr, "translate", &[e, f]);
            func(&mut tr, "rotate", &[angle_r]);
            return Some(if rot.len() < tr.len() { rot } else { tr });
        }
        func(&mut out, "translate", &[e, f]);
        func(&mut out, "rotate", &[angle_r]);
        return Some(out);
    }
    func(&mut out, "matrix", &[a, b, c, d, e, f]);
    Some(out)
}

fn func(out: &mut String, name: &str, values: &[f64]) {
    out.push_str(name);
    out.push('(');
    let mut w = number::NumberWriter::new(out);
    for v in values {
        w.token(&number::format(*v, Syntax::Svg));
    }
    out.push(')');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p2() -> TransformPrecision {
        TransformPrecision { translate: Precision::Decimals(2), linear_digits: Some(6), angle: Precision::Decimals(4) }
    }

    #[test]
    fn simplifies_matrices() {
        let t = Transform::parse("matrix(1 0 0 1 10.123 -20)").unwrap();
        assert_eq!(write(&t, &p2()), "translate(10.12-20)");
        let t = Transform::parse("matrix(2,0,0,2,0,0)").unwrap();
        assert_eq!(write(&t, &TransformPrecision::EXACT), "scale(2)");
        let t = Transform::parse("translate(0,0) scale(1)").unwrap();
        assert_eq!(write(&t, &TransformPrecision::EXACT), "");
        let t = Transform::parse("rotate(45 10 10)").unwrap();
        assert_eq!(t.items, vec![Item::Rotate(45.0, 10.0, 10.0)]);
        assert_eq!(write(&t, &p2()), "rotate(45 10 10)");
        let t = Transform::parse("matrix(0.70710678,0.70710678,-0.70710678,0.70710678,0,0)").unwrap();
        assert_eq!(write(&t, &p2()), "rotate(45)");
    }

    #[test]
    fn composes_and_measures() {
        let m = Transform::parse("translate(5) scale(2 3)").unwrap().matrix();
        assert_eq!(m.apply(1.0, 1.0), (7.0, 3.0));
        assert!((m.max_scale() - 3.0).abs() < 1e-12);
        let r = Transform::parse("rotate(30) scale(2)").unwrap().matrix();
        assert!((r.max_scale() - 2.0).abs() < 1e-12);
        assert!(Transform::parse("scale(1e309)").is_none());
        assert!(Transform::parse("translate(").is_none());
    }
}
