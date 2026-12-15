//! Pixel dimensions shared by still images, animations, video and the desktop preview.

use crate::{ParamDef, ParamKind, ResolvedConfig};

/// Resizing is opt-in. The same definitions drive the CLI, desktop, and web controls.
pub const RESIZE: ParamDef =
    ParamDef::new("resize", "RESIZE", ParamKind::Enum { options: &["Off", "Percent", "Fit", "Crop"], default_idx: 0 })
        .with_help(
            "Percent scales both sides. Fit keeps the whole frame inside the box. Crop trims the edges to fill it.",
        );

pub const RESIZE_PERCENT: ParamDef = ParamDef::new(
    "resize_percent",
    "SCALE",
    ParamKind::Number { min: 1.0, max: 400.0, step: 1.0, default: 60.0, unit: "%" },
)
.with_help("Percentage of the original width and height, from 1 to 400.");

pub const RESIZE_WIDTH: ParamDef = side("resize_width", "WIDTH", 1920.0);
pub const RESIZE_HEIGHT: ParamDef = side("resize_height", "HEIGHT", 1080.0);

pub const SMALLER_ONLY: ParamDef = ParamDef::new("smaller_only", "SMALLER ONLY", ParamKind::Bool { default: true })
    .with_help("Prevents enlargement. Crop can still trim the edges to the requested shape.");

const fn side(key: &'static str, label: &'static str, default: f64) -> ParamDef {
    ParamDef::new(key, label, ParamKind::Number { min: 1.0, max: 16_384.0, step: 1.0, default, unit: "px" })
        .with_help("Box size in pixels for Fit or Crop.")
}

/// The user-selected operation, independent of any target-size solver retries.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Request {
    #[default]
    Off,
    Percent(f64),
    Box {
        width: u32,
        height: u32,
        crop: bool,
        smaller_only: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    pub size: (u32, u32),
    pub crop: bool,
}

impl Request {
    pub fn read(config: &ResolvedConfig) -> Self {
        let smaller_only = config.flag(&SMALLER_ONLY);
        match config.enum_index(&RESIZE) {
            1 => {
                let scale = config.number(&RESIZE_PERCENT).round() / 100.0;
                Self::Percent(if smaller_only { scale.min(1.0) } else { scale })
            }
            mode @ (2 | 3) => Self::Box {
                width: config.number(&RESIZE_WIDTH).round() as u32,
                height: config.number(&RESIZE_HEIGHT).round() as u32,
                crop: mode == 3,
                smaller_only,
            },
            _ => Self::Off,
        }
    }

    /// Compute in displayed coordinates. An already matching image stays on the
    /// ordinary optimization path and retains its original size guarantee.
    pub fn plan(self, (w, h): (u32, u32)) -> Option<Plan> {
        if w == 0 || h == 0 {
            return None;
        }
        let plan = match self {
            Self::Off => return None,
            Self::Percent(factor) => Plan { size: scaled_size(w, h, factor), crop: false },
            Self::Box { width, height, crop, smaller_only } => {
                let x = f64::from(width) / f64::from(w);
                let y = f64::from(height) / f64::from(h);
                let size = if crop {
                    // Cap the box by a common factor so a small source is still
                    // cropped to the requested aspect, never stretched.
                    scaled_size(width, height, if smaller_only { (1.0 / x.max(y)).min(1.0) } else { 1.0 })
                } else {
                    let fit = x.min(y);
                    scaled_size(w, h, if smaller_only { fit.min(1.0) } else { fit })
                };
                Plan { size, crop }
            }
        };
        (plan.size != (w, h)).then_some(plan)
    }

    /// Video encoders use 4:2:0 chroma. Round down inside the chosen bounds, in display
    /// coordinates, so the preview and encoder agree even for portrait footage.
    pub fn video_plan(self, source: (u32, u32)) -> Option<Plan> {
        let mut plan = self.plan(source)?;
        let even = |v: u32| (v & !1).max(2);
        plan.size = (even(plan.size.0), even(plan.size.1));
        (plan.size != source).then_some(plan)
    }
}

/// Output size for a scale factor, never below 1 px.
pub fn scaled_size(width: u32, height: u32, scale: f64) -> (u32, u32) {
    let w = ((f64::from(width) * scale).round() as u32).max(1);
    let h = ((f64::from(height) * scale).round() as u32).max(1);
    (w, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_and_crop_keep_proportions_and_respect_the_enlargement_limit() {
        let request = |crop, smaller_only| Request::Box { width: 1280, height: 720, crop, smaller_only };
        assert_eq!(request(false, true).plan((1600, 1200)).unwrap().size, (960, 720));
        assert_eq!(request(false, true).plan((640, 480)), None);
        assert_eq!(request(true, true).plan((640, 480)).unwrap().size, (640, 360));
        assert_eq!(request(true, false).plan((640, 480)).unwrap().size, (1280, 720));
        assert_eq!(request(false, false).video_plan((1000, 751)).unwrap().size, (958, 720));
        assert_eq!(Request::Percent(0.5).video_plan((1090, 1920)).unwrap().size, (544, 960));
    }
}
