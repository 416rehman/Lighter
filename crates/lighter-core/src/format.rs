//! Byte, count and label formatting shared by the CLI, desktop UI, web mirror and toasts.
//!
//! Everything in [`lighter_plugin_sdk::bytesize`] is re-exported; this module adds the composite
//! strings the surfaces show (`12 files · 48.2 MB → 7.1 MB (−85%)`) so every surface spells
//! them identically.

pub use lighter_plugin_sdk::bytesize::*;

/// `1 file`, `12 files`, `1,000,000 files`.
pub fn format_file_count(n: u64) -> String {
    if n == 1 { "1 file".to_owned() } else { format!("{} files", format_count_grouped(n)) }
}

/// Drag-over hint: `12 files · 184.0 MB`; `+` marks a count that is still growing.
pub fn format_count_and_size(count: u64, bytes: u64, still_counting: bool) -> String {
    let plus = if still_counting { "+" } else { "" };
    let files = if count == 1 && !still_counting { "file" } else { "files" };
    format!("{}{plus} {files} \u{b7} {}", format_count_grouped(count), format_si(bytes))
}

/// Toast and CLI summary: `12 files · 48.2 MB → 7.1 MB (−85%)`.
pub fn format_batch_summary(files: u64, before: u64, after: u64) -> String {
    format!(
        "{} \u{b7} {} ({})",
        format_file_count(files),
        format_transition(before, after),
        format_result(before, after)
    )
}

/// Magnitude of the relative size change, without a sign or percent symbol.
pub fn change_percent(before: u64, after: u64) -> String {
    if before == 0 || before == after {
        return "0".into();
    }
    let bytes = u128::from(before);
    let rounded = (u128::from(before.abs_diff(after)) * 100 + bytes / 2) / bytes;
    let pct = if after > 0 && after < before { rounded.min(99) } else { rounded };
    if pct == 0 { "<1".into() } else { pct.to_string() }
}

/// Signed size change for a finished file or batch, including larger conversions.
pub fn format_result(before: u64, after: u64) -> String {
    if before == 0 || before == after {
        return "0%".into();
    }
    let sign = if before < after { "+" } else { "−" };
    format!("{sign}{}%", change_percent(before, after))
}

/// SSIMULACRA2 score as the loupe shows it (`SSIM 94`); `···` while unknown.
pub fn format_ssim(score: Option<f32>) -> String {
    match score {
        Some(s) if s.is_finite() => format!("SSIM {}", s.round() as i64),
        _ => "SSIM \u{b7}\u{b7}\u{b7}".to_owned(),
    }
}

/// Middle-truncates a file name to at most `max_chars` characters, keeping the extension
/// visible (`studio_he…ro.png`).
pub fn middle_truncate(name: &str, max_chars: usize) -> String {
    let count = name.chars().count();
    if count <= max_chars {
        return name.to_owned();
    }
    if max_chars <= 1 {
        return "\u{2026}".chars().take(max_chars).collect();
    }
    let keep = max_chars - 1;
    let tail = keep / 2;
    let head = keep - tail;
    let mut out: String = name.chars().take(head).collect();
    out.push('\u{2026}');
    out.extend(name.chars().skip(count - tail));
    out
}

/// Elapsed or remaining time: `0.4 s`, `12 s`, `3 min 05 s`, `2 h 07 min`.
pub fn format_duration(d: std::time::Duration) -> String {
    let secs = d.as_secs_f64();
    // Buckets are chosen after rounding, so 59.7 s reads `1 min 00 s`, never `60 s`.
    if secs < 9.95 {
        return format!("{secs:.1} s");
    }
    let s = secs.round() as u64;
    if s < 60 {
        format!("{s} s")
    } else if s < 3600 {
        format!("{} min {:02} s", s / 60, s % 60)
    } else {
        let m = (secs / 60.0).round() as u64;
        format!("{} h {:02} min", m / 60, m % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn composite_strings() {
        assert_eq!(format_file_count(1), "1 file");
        assert_eq!(format_file_count(1_000_000), "1,000,000 files");
        assert_eq!(format_batch_summary(12, 48_200_000, 7_100_000), "12 files · 48.2 MB → 7.1 MB (−85%)");
        assert_eq!(format_count_and_size(12, 184_000_000, false), "12 files · 184.0 MB");
        assert_eq!(format_count_and_size(1, 2_000_000, true), "1+ files · 2.0 MB");
        assert_eq!(format_result(100, 100), "0%");
        assert_eq!(format_result(100, 153), "+53%");
        assert_eq!(format_result(1000, 1001), "+<1%");
        assert_eq!(format_result(1000, 999), "−<1%");
        assert_eq!(format_result(1000, 1), "−99%");
        assert_eq!(format_batch_summary(1, 100, 153), "1 file · 100 B → 153 B (+53%)");
        assert_eq!(format_ssim(Some(93.6)), "SSIM 94");
        assert_eq!(format_ssim(None), "SSIM ···");
    }

    #[test]
    fn truncation_keeps_both_ends() {
        assert_eq!(middle_truncate("studio_hero.png", 20), "studio_hero.png");
        let t = middle_truncate("studio_headshot_final_hero.png", 16);
        assert_eq!(t.chars().count(), 16);
        assert!(t.starts_with("studio_h") && t.ends_with("ero.png") && t.contains('…'));
        assert_eq!(middle_truncate("abc", 1), "…");
        assert_eq!(middle_truncate("abc", 0), "");
    }

    #[test]
    fn durations() {
        assert_eq!(format_duration(Duration::from_millis(400)), "0.4 s");
        assert_eq!(format_duration(Duration::from_secs(12)), "12 s");
        assert_eq!(format_duration(Duration::from_secs(185)), "3 min 05 s");
        assert_eq!(format_duration(Duration::from_secs(7620)), "2 h 07 min");
        assert_eq!(format_duration(Duration::from_millis(9_970)), "10 s");
        assert_eq!(format_duration(Duration::from_millis(59_700)), "1 min 00 s");
        assert_eq!(format_duration(Duration::from_millis(3_599_700)), "1 h 00 min");
    }
}
