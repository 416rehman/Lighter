//! Path normalization shared by the IPC server and the list-file reader.

use std::path::PathBuf;

/// Rewrites a Windows extended-length path (`\\?\C:\x`, `\\?\UNC\server\share\x`) to its
/// ordinary form (`C:\x`, `\\server\share\x`) when that form names exactly the same file;
/// otherwise returns the path unchanged. Elsewhere this is the identity.
///
/// The ordinary form is kept only when Win32 path normalization cannot change its meaning
/// and older tools can open it: shorter than `MAX_PATH` (260), no `.`/`..` or empty
/// components, no component ending in a dot or space, no reserved device name (`CON`, `NUL`,
/// `COM1`...), and no character Win32 forbids in names (including `/`, which is an ordinary
/// character inside a verbatim path). Long paths therefore stay verbatim; the Rust standard
/// library and Lighter's bundled tools accept them.
pub fn normalize_path(path: PathBuf) -> PathBuf {
    // The prefix test is ASCII, so it is valid on the encoded bytes and spares the common
    // case a UTF-8 validation pass.
    #[cfg(windows)]
    if path.as_os_str().as_encoded_bytes().starts_with(br"\\?\")
        && let Some(simple) = simplify_verbatim(&path)
    {
        return simple;
    }
    path
}

#[cfg(any(windows, test))]
fn simplify_verbatim(path: &std::path::Path) -> Option<PathBuf> {
    let s = path.to_str()?;
    let (simple, rest) = if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        // A UNC path needs at least `server\share`.
        if unc.trim_end_matches('\\').split('\\').count() < 2 {
            return None;
        }
        (format!(r"\\{unc}"), unc)
    } else {
        let rest = s.strip_prefix(r"\\?\")?;
        let bytes = rest.as_bytes();
        if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' || bytes[2] != b'\\' {
            return None;
        }
        (rest.to_owned(), &rest[3..])
    };
    if simple.encode_utf16().count() >= 260 {
        return None;
    }
    // A trailing separator is fine (`C:\dir\`); the components before it must all be plain.
    let rest = rest.strip_suffix('\\').unwrap_or(rest);
    if !rest.is_empty() && !rest.split('\\').all(is_plain_component) {
        return None;
    }
    Some(PathBuf::from(simple))
}

#[cfg(any(windows, test))]
fn is_plain_component(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.ends_with(['.', ' ']) {
        return false;
    }
    if name.chars().any(|c| c < ' ' || matches!(c, '<' | '>' | ':' | '"' | '/' | '|' | '?' | '*')) {
        return false;
    }
    // Device names are reserved with any extension and with trailing spaces before it.
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    let reserved = matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || ((upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.len() == 4
            && upper.as_bytes()[3].is_ascii_digit())
        || matches!(upper.as_str(), "COM¹" | "COM²" | "COM³" | "LPT¹" | "LPT²" | "LPT³");
    !reserved
}

#[cfg(test)]
mod tests {
    use super::*;

    fn simplified(s: &str) -> Option<String> {
        simplify_verbatim(std::path::Path::new(s)).map(|p| p.to_str().unwrap().to_owned())
    }

    #[test]
    fn plain_verbatim_paths_are_simplified() {
        assert_eq!(simplified(r"\\?\C:\Users\me\a.png").as_deref(), Some(r"C:\Users\me\a.png"));
        assert_eq!(simplified(r"\\?\d:\dir\").as_deref(), Some(r"d:\dir\"));
        assert_eq!(simplified(r"\\?\C:\").as_deref(), Some(r"C:\"));
        assert_eq!(simplified(r"\\?\UNC\server\share\x.pdf").as_deref(), Some(r"\\server\share\x.pdf"));
        assert_eq!(simplified(r"\\?\C:\Ünïcødé\文件.png").as_deref(), Some(r"C:\Ünïcødé\文件.png"));
    }

    #[test]
    fn paths_whose_meaning_would_change_stay_verbatim() {
        for s in [
            r"\\?\C:",
            r"\\?\C:dir",
            r"\\?\C:\a\..\b",
            r"\\?\C:\a\.\b",
            r"\\?\C:\a\\b",
            r"\\?\C:\trailing.",
            r"\\?\C:\trailing ",
            r"\\?\C:\a/b",
            r"\\?\C:\NUL",
            r"\\?\C:\dir\con.txt",
            r"\\?\C:\COM1",
            r"\\?\C:\lpt9.log",
            r"\\?\C:\COM¹",
            r"\\?\C:\what?",
            r"\\?\UNC\",
            r"\\?\UNC\server",
            r"\\?\UNC\server\",
            r"\\?\Volume{0b1c}\x",
            r"\\?\GLOBALROOT\Device\x",
            r"C:\already\plain",
            r"\\.\pipe\x",
        ] {
            assert_eq!(simplified(s), None, "{s}");
        }
        let long = format!(r"\\?\C:\{}", "a".repeat(300));
        assert_eq!(simplified(&long), None);
        assert!(is_plain_component("COM10") && is_plain_component("console") && is_plain_component("nul_file"));
    }

    #[cfg(windows)]
    #[test]
    fn normalize_is_applied_on_windows() {
        assert_eq!(normalize_path(PathBuf::from(r"\\?\C:\x\y.png")), PathBuf::from(r"C:\x\y.png"));
        assert_eq!(normalize_path(PathBuf::from(r"\\?\C:\x\..\y")), PathBuf::from(r"\\?\C:\x\..\y"));
    }

    #[cfg(unix)]
    #[test]
    fn normalize_is_identity_on_unix() {
        assert_eq!(normalize_path(PathBuf::from(r"\\?\C:\x")), PathBuf::from(r"\\?\C:\x"));
    }
}
