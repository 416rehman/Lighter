//! Sizing and command-line rules for handing a selection over. The wire format itself (IPC
//! frames, list files) belongs to `lighter-ipc`, which the DLL uses without its `server`
//! feature, so Explorer loads no async runtime and no serde.

use std::path::PathBuf;

/// Selections whose inline `open` message would exceed this go through a list file and an
/// `open_list` message instead, which keeps the pipe write short for six-figure selections.
pub const INLINE_LIMIT_BYTES: usize = 16 << 20;

/// Upper bound of the JSON body of an inline `open` message carrying `paths`: their WTF-8
/// bytes, a second byte for every escaped `\` or `"`, five more for a control character or an
/// unpaired surrogate written as `\uXXXX`, plus quotes, commas and the fixed fields.
pub fn inline_message_len(paths: &[PathBuf]) -> usize {
    const FIXED: usize = r#"{"v":1,"type":"open","mode":"aggressive","source":"shell","paths":[]}"#.len();
    FIXED
        + paths
            .iter()
            .map(|path| {
                let bytes = path.as_os_str().as_encoded_bytes();
                3 + bytes
                    .iter()
                    .map(|&b| match b {
                        b'\\' | b'"' => 2,
                        0..=0x1F => 6,
                        // Lead byte of a 3-byte sequence that may encode a lone surrogate
                        // (`\uXXXX`, 6 bytes for 3).
                        0xED => 4,
                        _ => 1,
                    })
                    .sum::<usize>()
            })
            .sum::<usize>()
}

/// Appends `arg` (UTF-16, unpaired surrogates allowed) to a Windows command line so that
/// `CommandLineToArgvW` and the MSVC CRT read it back verbatim: quoted when it is empty or holds
/// whitespace or quotes, backslashes before a quote doubled, embedded quotes escaped.
pub fn push_arg(command_line: &mut Vec<u16>, arg: &[u16]) {
    const SPACE: u16 = b' ' as u16;
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    if !command_line.is_empty() {
        command_line.push(SPACE);
    }
    let needs_quotes = arg.is_empty() || arg.iter().any(|&u| matches!(u, 0x20 | 0x09 | 0x0A | 0x0B) || u == QUOTE);
    if !needs_quotes {
        command_line.extend_from_slice(arg);
        return;
    }
    command_line.push(QUOTE);
    let mut backslashes = 0usize;
    for &unit in arg {
        match unit {
            BACKSLASH => backslashes += 1,
            QUOTE => {
                command_line.extend(std::iter::repeat_n(BACKSLASH, 2 * backslashes + 1));
                command_line.push(QUOTE);
                backslashes = 0;
            }
            _ => {
                command_line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
                command_line.push(unit);
                backslashes = 0;
            }
        }
    }
    command_line.extend(std::iter::repeat_n(BACKSLASH, 2 * backslashes));
    command_line.push(QUOTE);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn inline_estimate_bounds_the_real_message() {
        let paths: Vec<PathBuf> = [
            r"C:\Users\ana\Pictures\hero.png",
            r#"D:\odd "quotes" and \back\slashes\"#,
            "C:\\tab\there\u{1}ctl\u{7f}\u{e9}\u{1F600}\u{ed5f}",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        let strings: Vec<&str> = paths.iter().map(|p| p.to_str().unwrap()).collect();
        for mode in ["instant", "aggressive", "slab"] {
            let exact = serde_json::to_vec(
                &serde_json::json!({"v": 1, "type": "open", "mode": mode, "source": "shell", "paths": strings}),
            )
            .unwrap()
            .len();
            let estimate = inline_message_len(&paths);
            assert!(estimate >= exact, "{estimate} < {exact}");
            assert!(estimate <= exact + 64, "estimate {estimate} is loose against {exact}");
        }
        assert!(inline_message_len(&[]) < 128);
    }

    #[test]
    fn quoting_matches_the_crt_rules() {
        let cases = [
            ("plain", "plain"),
            ("", "\"\""),
            ("with space", "\"with space\""),
            (r"C:\dir\", r"C:\dir\"),
            (r"C:\a dir\", r#""C:\a dir\\""#),
            (r#"say "hi""#, r#""say \"hi\"""#),
            (r#"back\"quote"#, r#""back\\\"quote""#),
            ("tab\there", "\"tab\there\""),
        ];
        for (arg, expected) in cases {
            let mut line = Vec::new();
            push_arg(&mut line, &utf16(arg));
            assert_eq!(String::from_utf16(&line).unwrap(), expected, "{arg:?}");
        }
        let mut line = Vec::new();
        for arg in ["C:\\Program Files\\Lighter\\lighter.exe", "--from-list", "C:\\T\\x.list"] {
            push_arg(&mut line, &utf16(arg));
        }
        assert_eq!(
            String::from_utf16(&line).unwrap(),
            r#""C:\Program Files\Lighter\lighter.exe" --from-list C:\T\x.list"#
        );
    }

    #[test]
    fn unpaired_surrogates_pass_through_unchanged() {
        let arg = [u16::from(b'C'), u16::from(b':'), 0xD800, u16::from(b' '), 0xDC01];
        let mut line = Vec::new();
        push_arg(&mut line, &arg);
        assert_eq!(line, [u16::from(b'"'), u16::from(b'C'), u16::from(b':'), 0xD800, 0x20, 0xDC01, u16::from(b'"')]);
    }

    /// Round trip through the real parser the child process uses.
    #[cfg(windows)]
    #[test]
    fn command_line_to_argv_reads_it_back() {
        use windows::Win32::Foundation::{HLOCAL, LocalFree};
        use windows::Win32::UI::Shell::CommandLineToArgvW;
        use windows_core::PCWSTR;

        let args = ["C:\\Program Files\\Lighter\\lighter.exe", "--from-list", "C:\\a b\\", "x\"y", "", "tail\\\\"];
        let mut line = Vec::new();
        for arg in args {
            push_arg(&mut line, &utf16(arg));
        }
        line.push(0);
        let mut count = 0;
        // SAFETY: NUL-terminated command line; the returned block is freed below.
        let argv = unsafe { CommandLineToArgvW(PCWSTR(line.as_ptr()), &mut count) };
        assert!(!argv.is_null());
        // SAFETY: CommandLineToArgvW returned `count` valid NUL-terminated strings.
        let parsed: Vec<String> = (0..count as usize).map(|i| unsafe { (*argv.add(i)).to_string() }.unwrap()).collect();
        // SAFETY: allocated by CommandLineToArgvW with LocalAlloc.
        unsafe { LocalFree(Some(HLOCAL(argv.cast()))) };
        assert_eq!(parsed, args);
    }
}
