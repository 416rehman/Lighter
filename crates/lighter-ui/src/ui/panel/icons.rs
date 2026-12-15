//! Small line drawings on a 16-unit grid. Both renderers use the same strokes.

use super::{ResultAction, Target};
use crate::backend::SurfaceKind;
use crate::layout::Point;
use crate::scene::{Layer, Scene};
use crate::theme::Rgba;

pub(super) const RESULT_GAP: f32 = 6.;

pub(super) fn plus_size(font: f32) -> f32 {
    font * 0.6
}

pub(super) fn plus_target(font: f32, min: f32) -> f32 {
    min.max(28.).max(plus_size(font) + 2. * RESULT_GAP)
}

pub(super) fn result_advance(font: f32) -> f32 {
    RESULT_GAP + plus_size(font)
}

pub(super) fn size(font: f32) -> f32 {
    (font * 1.35).round()
}

pub(super) fn advance(font: f32) -> f32 {
    size(font) + 5.
}

type Path = &'static [(u8, u8)];

fn strokes(target: Target) -> &'static [Path] {
    use ResultAction::*;
    match target {
        Target::Result(Open | OpenOriginal) => {
            &[&[(6, 4), (2, 4), (2, 14), (12, 14), (12, 10)], &[(8, 2), (14, 2), (14, 8)], &[(14, 2), (7, 9)]]
        }
        Target::Result(Reveal | RevealOriginal) => {
            &[&[(1, 13), (1, 3), (6, 3), (8, 5), (13, 5), (13, 7)], &[(1, 13), (3, 7), (15, 7), (13, 13), (1, 13)]]
        }
        Target::Result(CopyPath | CopyOriginalPath) => {
            &[&[(4, 10), (2, 10), (2, 2), (10, 2), (10, 4)], &[(6, 6), (14, 6), (14, 14), (6, 14), (6, 6)]]
        }
        Target::Result(Rerun) => {
            &[&[(10, 2), (14, 6), (10, 10)], &[(14, 6), (6, 6), (4, 7), (3, 9), (3, 11), (4, 13), (6, 14), (9, 14)]]
        }
        Target::Result(Remove) => &[&[(3, 3), (13, 13)], &[(3, 13), (13, 3)]],
        Target::CombinePdf => &[&[(3, 1), (10, 1), (14, 5), (14, 15), (3, 15), (3, 1)], &[(10, 1), (10, 5), (14, 5)]],
        Target::Apply => &[&[(2, 8), (6, 12), (14, 4)]],
        Target::Discard => &[&[(3, 3), (13, 13)], &[(3, 13), (13, 3)]],
        Target::Reset => {
            &[&[(6, 2), (2, 6), (6, 10)], &[(2, 6), (10, 6), (12, 7), (13, 9), (13, 11), (12, 13), (10, 14), (7, 14)]]
        }
        _ => &[],
    }
}

pub(super) fn draw(scene: &mut Scene, target: Target, at: Point, font: f32, ink: Rgba) {
    if target == Target::Result(ResultAction::UseResult) {
        let side = plus_size(font);
        let center = Point::new(at.x + side * 0.5, at.y - font * 0.36);
        crate::ui::chrome::draw_plus(scene, Layer::Compartment, center, side, ink);
        return;
    }
    if target == Target::ResultMore {
        let unit = size(font) / 16.;
        for x in [2., 8., 14.] {
            scene.circle(Layer::Compartment, Point::new(at.x + x * unit, at.y - font * 0.36), 1.2 * unit, ink);
        }
        return;
    }
    draw_paths(scene, strokes(target), at, font, ink);
}

/// A silhouette for each surface family, independent of filename extensions and installed fonts.
pub(super) fn draw_file(scene: &mut Scene, kind: SurfaceKind, at: Point, font: f32, ink: Rgba) {
    let paths: &[Path] = match kind {
        SurfaceKind::Video => &[
            &[(1, 2), (15, 2), (15, 14), (1, 14), (1, 2)],
            &[(4, 2), (4, 14)],
            &[(12, 2), (12, 14)],
            &[(1, 8), (15, 8)],
            &[(1, 5), (4, 5)],
            &[(12, 5), (15, 5)],
            &[(1, 11), (4, 11)],
            &[(12, 11), (15, 11)],
        ],
        SurfaceKind::Image => &[
            &[(1, 2), (15, 2), (15, 14), (1, 14), (1, 2)],
            &[(1, 12), (5, 8), (8, 11), (12, 7), (15, 10)],
            &[(5, 5), (6, 5)],
        ],
        SurfaceKind::Audio => {
            &[&[(2, 6), (2, 10)], &[(5, 3), (5, 13)], &[(8, 1), (8, 15)], &[(11, 5), (11, 11)], &[(14, 6), (14, 10)]]
        }
        SurfaceKind::Document => &[
            &[(3, 1), (10, 1), (14, 5), (14, 15), (3, 15), (3, 1)],
            &[(10, 1), (10, 5), (14, 5)],
            &[(6, 8), (11, 8)],
            &[(6, 11), (10, 11)],
        ],
        SurfaceKind::Other => &[&[(3, 1), (10, 1), (14, 5), (14, 15), (3, 15), (3, 1)], &[(10, 1), (10, 5), (14, 5)]],
    };
    draw_paths(scene, paths, at, font, ink);
}

fn draw_paths(scene: &mut Scene, paths: &[Path], at: Point, font: f32, ink: Rgba) {
    let scale = scene.scale;
    let unit = size(font) / 16.;
    let width = (1.4 * unit * scale).round().max(1.);
    // Centre odd strokes on pixel centres, even strokes between pixels.
    let snap = |v: f32| ((v * scale - width * 0.5).round() + width * 0.5) / scale;
    let point = |(x, y): (u8, u8)| {
        Point::new(snap(at.x + f32::from(x) * unit), snap(at.y - font * 0.36 + (f32::from(y) - 8.) * unit))
    };
    for path in paths {
        for pair in path.windows(2) {
            scene.line(Layer::Compartment, point(pair[0]), point(pair[1]), width, ink);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::WindowShape;
    use crate::theme::color;

    #[test]
    fn result_plus_tracks_the_label_and_has_four_equal_arms() {
        let mut scene = Scene::new();
        let origin = Point::new(25.25, 41.75);
        for scale in [1., 1.25, 1.5, 1.75, 2., 2.5] {
            for font in [15., 18.75, 22.5, 30., 45.] {
                scene.begin((400, 240), scale, 0., WindowShape::Os);
                draw(&mut scene, Target::Result(ResultAction::UseResult), origin, font, color::PRIMARY_INK);
                let lines = scene.layer(Layer::Compartment);
                let [x0, y, x1, _] = lines[0].p0;
                let [x, y0, _, y1] = lines[1].p0;
                let arm = x - x0;
                for other in [x1 - x, y - y0, y1 - y] {
                    assert!((arm - other).abs() < 0.001);
                }
                assert!((x - (origin.x + plus_size(font) * 0.5) * scale).abs() <= 0.501);
                assert!((y - (origin.y - font * 0.36) * scale).abs() <= 0.501);
                let span = x1 - x0 + lines[0].p1[0];
                assert!((span - font * 0.6 * scale).abs() <= 1.5);
            }
        }
    }

    #[test]
    fn icons_share_file_action_geometry_and_snap_strokes_at_fractional_dpi() {
        for (file, original) in ResultAction::RESULT.into_iter().zip(ResultAction::ORIGINAL) {
            assert_eq!(strokes(Target::Result(file)), strokes(Target::Result(original)));
        }
        let mut scene = Scene::new();
        for scale in [1., 1.25, 1.5, 2.] {
            for target in ResultAction::ALL.into_iter().map(Target::Result).chain([
                Target::Apply,
                Target::Discard,
                Target::Reset,
                Target::CombinePdf,
            ]) {
                scene.begin((400, 240), scale, 0., WindowShape::Os);
                draw(&mut scene, target, Point::new(32., 48.), 11., color::PRIMARY_INK);
                let lines = scene.layer(Layer::Compartment);
                assert!(lines.len() >= 2, "{target:?}");
                for line in lines {
                    assert!(line.p1[0] >= 1.);
                    for v in line.p0 {
                        let edge = v - 0.5 * line.p1[0];
                        assert!((edge - edge.round()).abs() < 1e-4);
                    }
                }
            }
        }
    }
}
