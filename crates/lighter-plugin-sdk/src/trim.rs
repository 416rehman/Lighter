//! Shared audio and video time range, measured from the start of the input.

use std::ffi::OsString;

use crate::{CodecError, ParamDef, ParamKind, ResolvedConfig};

const SECONDS: ParamKind = ParamKind::Number { min: 0.0, max: 31_536_000.0, step: 0.1, default: 0.0, unit: "s" };

pub const TRIM_START: ParamDef = ParamDef::new("trim_start", "TRIM START", SECONDS)
    .with_help("Keep media from this point in seconds. Zero starts at the beginning.");
pub const TRIM_END: ParamDef = ParamDef::new("trim_end", "TRIM END", SECONDS)
    .with_help("Stop at this point in seconds from the beginning. Zero keeps the rest of the file.");

/// Half-open interval in the source timeline. A full-file range is represented by no trim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Trim {
    pub start_us: u64,
    pub duration_us: u64,
}

impl Trim {
    pub fn resolve(config: &ResolvedConfig, duration_us: Option<u64>) -> Result<Option<Self>, CodecError> {
        let start = (config.number(&TRIM_START) * 1e6).round() as u64;
        let end = (config.number(&TRIM_END) * 1e6).round() as u64;
        if start == 0 && end == 0 {
            return Ok(None);
        }
        if end != 0 && end <= start {
            return Err(CodecError::Other("Trim end must be later than trim start".into()));
        }
        let duration = duration_us
            .filter(|d| *d > 0)
            .ok_or_else(|| CodecError::Unsupported("Cannot trim a file with an unknown duration".into()))?;
        if start >= duration {
            return Err(CodecError::Other("Trim start must be before the end of the file".into()));
        }
        let end = if end == 0 { duration } else { end.min(duration) };
        Ok((start > 0 || end < duration).then_some(Self { start_us: start, duration_us: end - start }))
    }

    /// Output-side seeking decodes up to the requested timestamp even for inputs with sparse
    /// keyframes. Pass the same options to every encode pass, after the inputs.
    pub fn output_args(self) -> [OsString; 4] {
        ["-ss".into(), format!("{}us", self.start_us).into(), "-t".into(), format!("{}us", self.duration_us).into()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ParamValue;

    fn config(start: f64, end: f64) -> ResolvedConfig {
        ResolvedConfig::new().with("trim_start", ParamValue::Number(start)).with("trim_end", ParamValue::Number(end))
    }

    #[test]
    fn endpoints_are_source_times_and_zero_is_open() {
        let d = Some(5_000_000);
        assert_eq!(Trim::resolve(&config(0.0, 0.0), None).unwrap(), None);
        assert_eq!(Trim::resolve(&config(0.0, 10.0), d).unwrap(), None);
        assert_eq!(Trim::resolve(&config(0.0, 1.5), d).unwrap().unwrap().duration_us, 1_500_000);
        assert_eq!(Trim::resolve(&config(0.7, 0.0), d).unwrap().unwrap().duration_us, 4_300_000);
        let trim = Trim::resolve(&config(1.2, 2.5), d).unwrap().unwrap();
        assert_eq!(trim, Trim { start_us: 1_200_000, duration_us: 1_300_000 });
        assert_eq!(trim.output_args(), ["-ss", "1200000us", "-t", "1300000us"]);
    }

    #[test]
    fn rejects_unknown_or_empty_intervals() {
        assert!(Trim::resolve(&config(1.0, 0.0), None).is_err());
        for (start, end) in [(2.0, 2.0), (3.0, 2.0), (4.0, 0.0), (5.0, 9.0)] {
            assert!(Trim::resolve(&config(start, end), Some(4_000_000)).is_err());
        }
    }
}
