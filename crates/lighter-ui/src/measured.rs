//! File sizes shown by the desktop. User-entered limits keep the SDK's unit
//! and parsing rules, independent of how the file manager displays a result.

#[cfg(not(windows))]
pub(crate) use lighter_plugin_sdk::bytesize::{format_si as format_size, format_transition};

#[cfg(windows)]
pub(crate) use explorer_size as format_size;

pub(crate) use lighter_core::format::{change_percent, format_result as format_change};

/// English Explorer formatting (StrFormatByteSizeW) without calling the shell
/// in every frame. Units use powers of 1024, but the next label starts at
/// 1000 of the current unit. Up to three significant digits, truncated.
#[cfg(any(windows, test))]
pub(crate) fn explorer_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    const UNITS: [&str; 6] = ["KB", "MB", "GB", "TB", "PB", "EB"];
    let mut shift = 10;
    while bytes >> shift >= 1000 {
        shift += 10;
    }
    let unit = UNITS[shift / 10 - 1];
    let whole = bytes >> shift;
    let hundredths = ((u128::from(bytes) * 100) >> shift) % 100;
    match whole {
        0..=9 => format!("{whole}.{hundredths:02} {unit}"),
        10..=99 => format!("{whole}.{} {unit}", hundredths / 10),
        _ => format!("{whole} {unit}"),
    }
}

#[cfg(windows)]
pub(crate) fn format_transition(before: u64, after: u64) -> String {
    format!("{} → {}", format_size(before), format_size(after))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explorer_truncates_precision_and_promotes_before_a_fourth_digit() {
        for (bytes, text) in [
            (0, "0 bytes"),
            (1023, "1023 bytes"),
            (1024, "1.00 KB"),
            (4500, "4.39 KB"),
            (10_239, "9.99 KB"),
            (10_240, "10.0 KB"),
            (18_100, "17.6 KB"),
            (102_399, "99.9 KB"),
            (102_400, "100 KB"),
            (1_000_000, "976 KB"),
            (1_023_999, "999 KB"),
            (1_024_000, "0.97 MB"),
            (1_048_575, "0.99 MB"),
            (1_048_576, "1.00 MB"),
            (93_100_000, "88.7 MB"),
            (175_000_000, "166 MB"),
            (1 << 30, "1.00 GB"),
            (1 << 40, "1.00 TB"),
            (1 << 50, "1.00 PB"),
            (1 << 60, "1.00 EB"),
            (u64::MAX, "15.9 EB"),
        ] {
            assert_eq!(explorer_size(bytes), text, "{bytes}");
        }
    }

    #[test]
    fn transitions_use_the_platform_units_on_both_sides() {
        let expected = if cfg!(windows) { "166 MB → 88.7 MB" } else { "175.0 MB → 93.1 MB" };
        assert_eq!(format_transition(175_000_000, 93_100_000), expected);
    }
}
