//! FFmpeg `-progress pipe:1` parsing.

/// Turns the `key=value` lines FFmpeg writes with `-progress pipe:1` into a percentage of
/// `total_us`, the media duration in microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FfmpegProgress {
    total_us: u64,
    last: Option<u8>,
}

impl FfmpegProgress {
    pub fn new(total_us: u64) -> Self {
        Self { total_us, last: None }
    }

    /// Feeds one line; returns the new percentage when it changed. Encoding position maps to
    /// 0-99; only `progress=end` reports 100, so a job never looks finished before it is.
    pub fn feed(&mut self, line: &str) -> Option<u8> {
        let (key, value) = line.trim().split_once('=')?;
        let percent = match key.trim() {
            "progress" if value.trim() == "end" => 100,
            // FFmpeg reports microseconds under both names.
            "out_time_us" | "out_time_ms" => self.percent_of(value.trim().parse::<u64>().ok()?)?,
            "out_time" => self.percent_of(parse_timestamp_us(value.trim())?)?,
            _ => return None,
        };
        if self.last == Some(percent) || self.last.is_some_and(|last| last == 100) {
            return None;
        }
        self.last = Some(percent);
        Some(percent)
    }

    fn percent_of(&self, position_us: u64) -> Option<u8> {
        if self.total_us == 0 {
            return None;
        }
        let percent = (u128::from(position_us) * 100 / u128::from(self.total_us)).min(99);
        Some(percent as u8)
    }
}

/// `HH:MM:SS.ffffff` → microseconds. FFmpeg prints negative values before the first frame.
fn parse_timestamp_us(value: &str) -> Option<u64> {
    if value.starts_with('-') {
        return Some(0);
    }
    let mut parts = value.split(':');
    let hours: u64 = parts.next()?.parse().ok()?;
    let minutes: u64 = parts.next()?.parse().ok()?;
    let seconds = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let (whole, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
    let whole: u64 = whole.parse().ok()?;
    if !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let digits = &fraction[..fraction.len().min(6)];
    let micros: u64 = if digits.is_empty() { 0 } else { format!("{digits:0<6}").parse().ok()? };
    // A compromised or confused tool may print anything; values past u64 saturate.
    let seconds = hours.saturating_mul(3600).saturating_add(minutes.saturating_mul(60)).saturating_add(whole);
    Some(seconds.saturating_mul(1_000_000).saturating_add(micros))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_lines_map_to_percentages() {
        let mut progress = FfmpegProgress::new(2_000_000);
        assert_eq!(progress.feed("frame=12"), None);
        assert_eq!(progress.feed("out_time_us=N/A"), None);
        assert_eq!(progress.feed("out_time_us=500000"), Some(25));
        assert_eq!(progress.feed("out_time_ms=500000"), None, "unchanged values are not repeated");
        assert_eq!(progress.feed("out_time=00:00:01.000000"), Some(50));
        assert_eq!(progress.feed("out_time_us=4000000"), Some(99), "overshoot stays below 100");
        assert_eq!(progress.feed("progress=continue"), None);
        assert_eq!(progress.feed("progress=end\r"), Some(100));
        assert_eq!(progress.feed("out_time_us=1"), None, "nothing after the end");
    }

    #[test]
    fn unknown_duration_only_reports_the_end() {
        let mut progress = FfmpegProgress::new(0);
        assert_eq!(progress.feed("out_time_us=123"), None);
        assert_eq!(progress.feed("progress=end"), Some(100));
    }

    #[test]
    fn timestamps_parse() {
        assert_eq!(parse_timestamp_us("01:02:03.5"), Some(3_723_500_000));
        assert_eq!(parse_timestamp_us("00:00:00"), Some(0));
        assert_eq!(parse_timestamp_us("-00:00:00.040000"), Some(0));
        assert_eq!(parse_timestamp_us("garbage"), None);
        assert_eq!(parse_timestamp_us("1:2:3:4"), None);
        assert_eq!(parse_timestamp_us("00:00:01.5é"), None);
        assert_eq!(parse_timestamp_us("18446744073709551615:00:00.0"), Some(u64::MAX));
        assert_eq!(parse_timestamp_us("0:0:18446744073709551615.999999"), Some(u64::MAX));
    }

    #[test]
    fn hostile_lines_never_panic() {
        let mut progress = FfmpegProgress::new(1);
        for line in ["out_time=99999999999999:99:99.9", "out_time_us=18446744073709551615", "=", "progress=", "é=é"] {
            let _ = progress.feed(line);
        }
        assert_eq!(FfmpegProgress::new(1).feed("out_time_us=18446744073709551615"), Some(99));
    }
}
