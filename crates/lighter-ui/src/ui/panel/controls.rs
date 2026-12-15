//! Enums and booleans cycle. Numbers use their configured step and byte sizes follow
//! a 1-2-5 sequence. Scrubbing advances one step per 6 horizontal pixels with a mouse
//! or pen and 12 with touch. Moving `d` pixels vertically slows the rate by `1 + d/40`.

use lighter_plugin_sdk::{ParamDef, ParamKind, ParamValue};

/// Pointer travel per step while scrubbing, mouse and pen.
pub const SCRUB_PX_MOUSE: f32 = 6.0;
/// Pointer travel per step while scrubbing, touch.
pub const SCRUB_PX_TOUCH: f32 = 12.0;
/// Vertical distance that halves the scrub rate.
const SCRUB_FALLOFF: f32 = 40.0;
/// Largest byte size on the ladder (scrubbing stops there; typing goes further).
const LADDER_MAX: u64 = 100_000_000_000;
/// Smallest byte size on the ladder; one step below it is `Off`.
const LADDER_MIN: u64 = 10_000;
pub(super) const SVG_FORMATS: [usize; 5] = [0, 1, 6, 7, 8];

/// Image and audio have Auto and Keep. Video has only Auto before the destinations.
pub(super) fn is_destination(key: &str, value: ParamValue) -> bool {
    matches!((key, value), ("format", ParamValue::Enum(2..)) | ("video_format", ParamValue::Enum(1..)))
}

/// Once an export that requires a new file is selected, don't offer an
/// overwrite toggle the encoder would reject. An inherited Overwrite stays
/// editable until the user changes it or picks a different destination.
pub(super) fn fixed_copy(rows: &[crate::backend::Setting], svg: bool) -> bool {
    let selected = |key, range: std::ops::RangeInclusive<u16>| {
        rows.iter()
            .any(|r| !r.mixed && r.def.key == key && matches!(r.value, ParamValue::Enum(i) if range.contains(&i)))
    };
    selected("output", 0..=0) && (selected("video_format", 6..=9) || (svg && selected("format", 6..=8)))
}

/// Keep the geometry controls together regardless of mode.
pub(super) fn resize_control(key: &str) -> bool {
    matches!(key, "resize" | "resize_percent" | "resize_width" | "resize_height" | "smaller_only")
}

pub(super) fn available(rows: &[crate::backend::Setting], p: usize) -> bool {
    let Some(row) = rows.get(p) else { return false };
    if let Some(vf) = rows.iter().find(|r| r.def.key == "video_format") {
        if resize_control(row.def.key) && (vf.mixed || matches!(vf.value, ParamValue::Enum(6..=8))) {
            return false;
        }
        if vf.mixed && matches!(row.def.key, "audio" | "codec" | "crf" | "hardware") {
            return false;
        }
        if !vf.mixed
            && let ParamValue::Enum(format) = vf.value
        {
            if format >= 6 && matches!(row.def.key, "audio" | "codec" | "crf" | "hardware") {
                return false;
            }
            if matches!(format, 4 | 5) && row.def.key == "codec" {
                return false;
            }
        }
    }
    if !resize_control(row.def.key) || row.def.key == "resize" {
        return true;
    }
    let Some(resize) = rows.iter().find(|r| r.def.key == "resize") else {
        return true;
    };
    if resize.mixed {
        return false;
    }
    let ParamValue::Enum(mode) = resize.value else {
        return true;
    };
    match row.def.key {
        "resize_percent" => mode == 1,
        "resize_width" | "resize_height" => matches!(mode, 2 | 3),
        _ => mode != 0,
    }
}

pub(in crate::ui) fn destination_selection(row: &crate::backend::Setting, svg: bool) -> Option<usize> {
    if row.mixed {
        return None;
    }
    let current = selected(&row.def, row.value);
    if svg && row.def.key == "format" && !current.is_some_and(|o| SVG_FORMATS.contains(&o)) {
        return Some(0);
    }
    current
}

/// How a parameter is operated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlKind {
    /// Enum or bool: a strip or a cycling value.
    Choice,
    /// Number or byte size: scrub, step, or click to type.
    Scalar,
}

pub fn control_kind(def: &ParamDef) -> ControlKind {
    match def.kind {
        ParamKind::Enum { .. } | ParamKind::Bool { .. } => ControlKind::Choice,
        ParamKind::Number { .. } | ParamKind::ByteSize { .. } => ControlKind::Scalar,
    }
}

/// The options of a choice in strip order (`On`, `Off` for bools); empty for scalars.
pub fn options(def: &ParamDef) -> Vec<&'static str> {
    match def.kind {
        ParamKind::Enum { options, .. } => options.to_vec(),
        ParamKind::Bool { .. } => vec!["On", "Off"],
        _ => Vec::new(),
    }
}

/// The selected option of a choice (index into [`options`]).
pub fn selected(def: &ParamDef, value: ParamValue) -> Option<usize> {
    match (def.kind, value) {
        (ParamKind::Enum { .. }, ParamValue::Enum(i)) => Some(i as usize),
        (ParamKind::Bool { .. }, ParamValue::Bool(b)) => Some(if b { 0 } else { 1 }),
        _ => None,
    }
}

/// The value of option `index` of a choice.
pub fn option_value(def: &ParamDef, index: usize) -> Option<ParamValue> {
    match def.kind {
        ParamKind::Enum { options, .. } if index < options.len() => Some(ParamValue::Enum(index as u16)),
        ParamKind::Bool { .. } if index < 2 => Some(ParamValue::Bool(index == 0)),
        _ => None,
    }
}

/// Largest enum that can show all its options side by side.
pub const STRIP_MAX_OPTIONS: usize = 4;

/// True for enums the strip budget may make strips (≤ 4 options).
pub fn strip_candidate(def: &ParamDef) -> bool {
    match def.kind {
        ParamKind::Enum { options, .. } => options.len() <= STRIP_MAX_OPTIONS,
        _ => false,
    }
}

/// `value` moved by `delta` steps: choices cycle (wrapping), numbers move by their step within
/// their range (`Shift` passes ×10 steps), byte sizes walk the 1-2-5 ladder with `Off` below it.
pub fn step(def: &ParamDef, value: ParamValue, delta: i32) -> ParamValue {
    if delta == 0 {
        return value;
    }
    match (def.kind, value) {
        (ParamKind::Enum { options, .. }, ParamValue::Enum(i)) => {
            let n = options.len().max(1) as i64;
            ParamValue::Enum((i64::from(i) + i64::from(delta)).rem_euclid(n) as u16)
        }
        (ParamKind::Bool { .. }, ParamValue::Bool(b)) => ParamValue::Bool(if delta % 2 == 0 { b } else { !b }),
        (ParamKind::Number { min, max, step, .. }, ParamValue::Number(n)) => {
            let step = if step > 0.0 { step } else { ((max - min) / 100.0).max(f64::EPSILON) };
            // Snap to the step grid first, so a value off the grid steps to its neighbour.
            let k = ((n - min) / step).round() + f64::from(delta);
            ParamValue::Number((min + k * step).clamp(min, max))
        }
        // Relative targets stay in percentage points throughout a gesture.
        // Only an explicit clear or "Off" switches back to the byte ladder.
        (ParamKind::ByteSize { .. }, ParamValue::Number(pct)) if def.key == "max_size" => {
            ParamValue::Number((pct.round() + f64::from(delta)).clamp(1.0, 100.0))
        }
        (ParamKind::ByteSize { .. }, ParamValue::ByteSize(b)) => ParamValue::ByteSize(ladder_step(b, delta)),
        _ => value,
    }
}

/// The 1-2-5 ladder from 10 kB to 100 GB (decimal units, as sizes are shown).
fn ladder() -> impl Iterator<Item = u64> {
    let mut decade = 1u64;
    std::iter::from_fn(move || {
        let out = [decade, 2 * decade, 5 * decade];
        decade = decade.checked_mul(10)?;
        Some(out)
    })
    .flatten()
    .skip_while(|&v| v < LADDER_MIN)
    .take_while(|&v| v <= LADDER_MAX)
}

/// One position on the ladder per step; `None` (`Off`) sits below its smallest rung. A value
/// between rungs steps to the neighbouring rung in the direction of travel.
pub fn ladder_step(value: Option<u64>, delta: i32) -> Option<u64> {
    let rungs: Vec<u64> = ladder().collect();
    // Position on a line where Off is 0 and rung i is i + 1; off-ladder values sit between.
    let mut pos: f64 = match value {
        None => 0.0,
        Some(v) => match rungs.iter().position(|&r| r >= v) {
            Some(i) if rungs[i] == v => (i + 1) as f64,
            Some(i) => i as f64 + 0.5,
            None => rungs.len() as f64 + 0.5,
        },
    };
    pos = if delta > 0 { pos.floor() + f64::from(delta) } else { pos.ceil() + f64::from(delta) };
    let pos = pos.clamp(0.0, rungs.len() as f64) as usize;
    if pos == 0 { None } else { Some(rungs[pos - 1]) }
}

/// Pointer travel turned into scrub steps: `dx` px horizontally, `d` px from the value's line.
pub fn scrub_steps(dx: f32, d: f32, touch: bool) -> f32 {
    let per = if touch { SCRUB_PX_TOUCH } else { SCRUB_PX_MOUSE };
    dx / (per * (1.0 + d.max(0.0) / SCRUB_FALLOFF))
}

/// Texts whose widest one sizes a value's column, so values never move the row while they
/// change: every option of a choice; the range ends and default of a number; for byte sizes the
/// widest ladder text and `Off`. `current` is included (typed sizes may be wider).
pub fn reference_texts(def: &ParamDef, current: ParamValue) -> Vec<String> {
    let mut out = vec![def.display(current)];
    if def.key == "suffix" {
        out.push("{name}_compressed".to_owned());
        return out;
    }
    if def.key == "folder" {
        out.push("Beside original".to_owned());
        return out;
    }
    match def.kind {
        ParamKind::Enum { options, .. } => out.extend(options.iter().map(|o| (*o).to_owned())),
        ParamKind::Bool { .. } => out.extend(["On".to_owned(), "Off".to_owned()]),
        ParamKind::Number { min, max, default, .. } => {
            for v in [min, max, default] {
                out.push(def.display(ParamValue::Number(v)));
            }
        }
        ParamKind::ByteSize { .. } => {
            out.push(def.display(ParamValue::ByteSize(None)));
            if def.key == "max_size" {
                out.push(def.display(ParamValue::Number(100.0)));
            }
            // `500 kB`, `200 MB`: the widest ladder rungs (mono, so the length decides).
            if let Some(widest) =
                ladder().map(|v| def.display(ParamValue::ByteSize(Some(v)))).max_by_key(|s| s.chars().count())
            {
                out.push(widest);
            }
        }
    }
    out
}

/// Numbers and byte sizes draw in the mono face (tabular figures); words in Inter.
pub fn is_mono(def: &ParamDef) -> bool {
    matches!(def.kind, ParamKind::Number { .. } | ParamKind::ByteSize { .. }) && !matches!(def.key, "suffix" | "folder")
}

/// Shown value of a row, respecting multi-select mixed values and text overrides.
pub fn row_display(row: &crate::backend::Setting) -> String {
    if row.mixed {
        "Mixed".to_owned()
    } else if let Some(text) = &row.display_override {
        text.clone()
    } else {
        row.def.display(row.value)
    }
}

pub(super) fn input_text(row: &crate::backend::Setting, text: &str) -> String {
    if row.def.key == "max_size" && text.trim().is_empty() {
        return "off".into();
    }
    super::file::parse_time(row.def.key, text.to_owned())
}

/// Reject out-of-range typed dimensions. The scrubber can still clamp to the
/// nearest step without turning a typo into an unexpectedly large export.
pub(super) fn parse_scalar(row: &crate::backend::Setting, text: &str) -> Result<ParamValue, String> {
    if let ParamKind::Number { min, max, unit, .. } = row.def.kind
        && (resize_control(row.def.key) || row.def.key == "dpi")
    {
        let number = text.trim().parse::<u32>().ok().map(f64::from);
        return match number {
            Some(n) if (min..=max).contains(&n) => Ok(ParamValue::Number(n)),
            _ => {
                let unit = if row.def.key == "dpi" { "DPI" } else { unit };
                Err(format!("Enter a whole number from {min} to {max} {unit}"))
            }
        };
    }
    row.def.parse(text).map_err(|e| e.to_string())
}

/// Initial text when starting an inline edit on a row.
pub fn row_edit_text(row: &crate::backend::Setting) -> String {
    if row.mixed {
        String::new()
    } else if let Some(text) = &row.display_override {
        text.clone()
    } else {
        edit_text(&row.def, row.value)
    }
}

/// Candidate strings used to size `row`'s value column without layout jitter.
pub fn row_reference_texts(row: &crate::backend::Setting) -> Vec<String> {
    let mut out = reference_texts(&row.def, row.value);
    if let Some(text) = &row.display_override {
        out.push(text.clone());
    }
    if row.mixed {
        out.push("Mixed".to_owned());
    }
    out
}

/// The value is "unset": a byte size that is off draws muted even where it is set.
pub fn is_unset(value: ParamValue) -> bool {
    matches!(value, ParamValue::ByteSize(None))
}

/// The text a click-to-type field starts with: the shown value without its unit, or empty for
/// an unset byte size.
pub fn edit_text(def: &ParamDef, value: ParamValue) -> String {
    match (def.kind, value) {
        (ParamKind::ByteSize { .. }, ParamValue::ByteSize(None)) => String::new(),
        (ParamKind::Number { unit, .. }, v) if !unit.is_empty() => {
            def.display(v).trim_end_matches(unit).trim_end().to_owned()
        }
        (_, v) => def.display(v),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighter_plugin_sdk::common;

    const DPI: ParamDef =
        ParamDef::new("dpi", "DPI", ParamKind::Number { min: 36.0, max: 600.0, step: 1.0, default: 150.0, unit: "" });
    const FLAG: ParamDef = ParamDef::new("flag", "FLAG", ParamKind::Bool { default: false });

    #[test]
    fn choices_cycle_and_wrap() {
        let intensity = common::INTENSITY;
        assert_eq!(step(&intensity, ParamValue::Enum(2), 1), ParamValue::Enum(0));
        assert_eq!(step(&intensity, ParamValue::Enum(0), -1), ParamValue::Enum(2));
        assert_eq!(step(&FLAG, ParamValue::Bool(false), 1), ParamValue::Bool(true));
        assert_eq!(step(&FLAG, ParamValue::Bool(false), 2), ParamValue::Bool(false));
        assert_eq!(options(&FLAG), ["On", "Off"]);
        assert_eq!(selected(&FLAG, ParamValue::Bool(true)), Some(0));
        assert_eq!(option_value(&FLAG, 1), Some(ParamValue::Bool(false)));
    }

    #[test]
    fn numbers_step_on_their_grid_within_range() {
        assert_eq!(step(&DPI, ParamValue::Number(150.0), 3), ParamValue::Number(153.0));
        assert_eq!(step(&DPI, ParamValue::Number(599.0), 10), ParamValue::Number(600.0));
        assert_eq!(step(&DPI, ParamValue::Number(40.0), -10), ParamValue::Number(36.0));
        assert_eq!(step(&DPI, ParamValue::Number(150.4), 1), ParamValue::Number(151.0));
    }

    #[test]
    fn relative_size_steps_in_percentage_points_and_retains_its_unit() {
        let target = &common::MAX_SIZE;
        let value = ParamValue::Number(60.);
        assert_eq!(edit_text(target, value), "60%");
        assert_eq!(step(target, value, 1), ParamValue::Number(61.));
        assert_eq!(step(target, value, -10), ParamValue::Number(50.));
        assert_eq!(step(target, value, 100), ParamValue::Number(100.));
        assert_eq!(step(target, value, -100), ParamValue::Number(1.));
        assert!(reference_texts(target, value).contains(&"100%".to_owned()));
    }

    #[test]
    fn byte_sizes_walk_the_1_2_5_ladder_with_off_below() {
        assert_eq!(ladder_step(None, 1), Some(10_000));
        assert_eq!(ladder_step(Some(10_000), -1), None);
        assert_eq!(ladder_step(Some(1_000_000), 1), Some(2_000_000));
        assert_eq!(ladder_step(Some(2_000_000), 1), Some(5_000_000));
        assert_eq!(ladder_step(Some(5_000_000), 1), Some(10_000_000));
        assert_eq!(ladder_step(Some(1_500_000), 1), Some(2_000_000), "off-ladder values step to a rung");
        assert_eq!(ladder_step(Some(1_500_000), -1), Some(1_000_000));
        assert_eq!(ladder_step(Some(LADDER_MAX), 5), Some(LADDER_MAX));
        assert_eq!(ladder_step(Some(500_000_000_000), -1), Some(LADDER_MAX));
        assert_eq!(ladder_step(None, -3), None);
    }

    #[test]
    fn scrub_slows_with_distance_from_the_value() {
        assert_eq!(scrub_steps(12.0, 0.0, false), 2.0);
        assert_eq!(scrub_steps(12.0, 0.0, true), 1.0);
        assert_eq!(scrub_steps(12.0, 40.0, false), 1.0);
    }

    #[test]
    fn widths_come_from_every_value_a_control_can_show() {
        let refs = reference_texts(&common::MAX_SIZE, ParamValue::ByteSize(Some(2_000_000)));
        assert!(refs.contains(&"Off".to_owned()));
        assert!(refs.iter().any(|s| s.chars().count() >= 6), "{refs:?}");
        let refs = reference_texts(&DPI, ParamValue::Number(150.0));
        assert!(refs.contains(&"600".to_owned()));
        assert_eq!(edit_text(&common::MAX_SIZE, ParamValue::ByteSize(None)), "");
        assert_eq!(edit_text(&DPI, ParamValue::Number(150.0)), "150");
    }
}
