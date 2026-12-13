//! Facts about this build and install for the About row: the target triple, the
//! operating system, and where the third-party notices are.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The notices file every install tree carries (docs/DISTRIBUTION.md, `cargo xtask dist`).
const NOTICES_FILE: &str = "THIRD_PARTY_NOTICES.txt";

/// The target triple this executable was built for (`x86_64-pc-windows-msvc`), from the
/// compiler's own configuration.
pub fn target_triple() -> String {
    let vendor = if cfg!(target_vendor = "pc") {
        "pc"
    } else if cfg!(target_vendor = "apple") {
        "apple"
    } else {
        "unknown"
    };
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let env = if cfg!(target_env = "msvc") {
        "-msvc"
    } else if cfg!(target_env = "gnu") {
        "-gnu"
    } else if cfg!(target_env = "musl") {
        "-musl"
    } else {
        ""
    };
    format!("{}-{vendor}-{os}{env}", std::env::consts::ARCH)
}

/// Operating system and version (`Windows 11 26300`), read once.
pub fn os_name() -> String {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(read_os_name).clone()
}

/// `THIRD_PARTY_NOTICES.txt` of the running install, when it has one.
pub fn notices_file() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    // A symlink in /usr/local/bin resolves to the install it belongs to.
    let exe = exe.canonicalize().unwrap_or(exe);
    notice_candidates(&exe).into_iter().find(|p| p.is_file())
}

/// Beside the executable (Windows, the Linux tarball), in the macOS bundle's `Resources`
/// (`Contents/MacOS/lighter-app` → `Contents/Resources`), or in the Linux packages'
/// documentation folders (`/usr/lib/lighter/lighter-app` → `/usr/share/doc/lighter-app`).
fn notice_candidates(exe: &Path) -> Vec<PathBuf> {
    let Some(dir) = exe.parent() else { return Vec::new() };
    let mut out = vec![dir.join(NOTICES_FILE)];
    if let Some(prefix) = dir.parent() {
        out.push(prefix.join("Resources").join(NOTICES_FILE));
        if let Some(usr) = prefix.parent() {
            for folder in ["doc", "licenses"] {
                out.push(usr.join("share").join(folder).join("lighter-app").join(NOTICES_FILE));
            }
        }
    }
    out
}

#[cfg(target_os = "windows")]
fn read_os_name() -> String {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};

    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let key = wide(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
    let value = wide("CurrentBuildNumber");
    let mut buf = [0u16; 32];
    let mut len = std::mem::size_of_val(&buf) as u32;
    // SAFETY: the strings are NUL-terminated, `buf` holds `len` bytes and RegGetValueW writes at
    // most that many.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    };
    let build: Option<u32> = (status == 0)
        .then(|| String::from_utf16_lossy(&buf[..(len as usize / 2).saturating_sub(1)]))
        .and_then(|s| s.trim().parse().ok());
    match build {
        // Windows 11 kept the major version 10; its builds start at 22000.
        Some(b) if b >= 22_000 => format!("Windows 11 {b}"),
        Some(b) => format!("Windows 10 {b}"),
        None => "Windows".to_owned(),
    }
}

#[cfg(target_os = "macos")]
fn read_os_name() -> String {
    let plist = std::fs::read_to_string("/System/Library/CoreServices/SystemVersion.plist").unwrap_or_default();
    match plist_string(&plist, "ProductVersion") {
        Some(v) => format!("macOS {v}"),
        None => "macOS".to_owned(),
    }
}

/// The `<string>` after `<key>{key}</key>` in an XML property list.
#[cfg(target_os = "macos")]
fn plist_string(plist: &str, key: &str) -> Option<String> {
    let after = plist.split(&format!("<key>{key}</key>")).nth(1)?;
    let start = after.find("<string>")? + "<string>".len();
    let end = after[start..].find("</string>")? + start;
    Some(after[start..end].trim().to_owned()).filter(|v| !v.is_empty())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn read_os_name() -> String {
    let text = std::fs::read_to_string("/etc/os-release")
        .or_else(|_| std::fs::read_to_string("/usr/lib/os-release"))
        .unwrap_or_default();
    os_release_name(&text).unwrap_or_else(|| "Linux".to_owned())
}

/// `PRETTY_NAME` of an os-release file, else `NAME VERSION_ID`.
#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn os_release_name(text: &str) -> Option<String> {
    let field = |name: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix('='))
            .map(|v| v.trim().trim_matches('"').trim_matches('\'').to_owned())
            .filter(|v| !v.is_empty())
    };
    field("PRETTY_NAME").or_else(|| {
        let name = field("NAME")?;
        Some(match field("VERSION_ID") {
            Some(v) => format!("{name} {v}"),
            None => name,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_triple_names_this_build() {
        let t = target_triple();
        assert!(t.starts_with(std::env::consts::ARCH), "{t}");
        #[cfg(all(windows, target_env = "msvc"))]
        assert_eq!(t, format!("{}-pc-windows-msvc", std::env::consts::ARCH));
    }

    #[test]
    fn the_os_has_a_name() {
        let name = os_name();
        assert!(!name.is_empty());
        #[cfg(windows)]
        assert!(name.starts_with("Windows 1"), "{name}");
    }

    #[test]
    fn notices_are_looked_for_where_installs_keep_them() {
        let c = notice_candidates(Path::new("/usr/lib/lighter/lighter-app"));
        assert_eq!(c[0], Path::new("/usr/lib/lighter").join(NOTICES_FILE));
        assert!(c.contains(&Path::new("/usr/share/doc/lighter-app").join(NOTICES_FILE)));
        let mac = notice_candidates(Path::new("/Applications/Lighter.app/Contents/MacOS/lighter-app"));
        assert!(mac.contains(&Path::new("/Applications/Lighter.app/Contents/Resources").join(NOTICES_FILE)));
    }

    #[test]
    fn os_release_prefers_the_pretty_name() {
        let text = "NAME=\"Ubuntu\"\nVERSION_ID=\"24.04\"\nPRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\n";
        assert_eq!(os_release_name(text).as_deref(), Some("Ubuntu 24.04.1 LTS"));
        assert_eq!(os_release_name("NAME=Fedora Linux\nVERSION_ID=41\n").as_deref(), Some("Fedora Linux 41"));
        assert_eq!(os_release_name(""), None);
    }
}
