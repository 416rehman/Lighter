//! The About tab shows the server version and links to the bundled license notices.
//! The server reads `/notices.txt` from the installation directory.
//! Development builds without that file omit the link
//! and leave the notices endpoint unavailable.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// The notices file every install tree carries (docs/DISTRIBUTION.md, `cargo xtask dist`).
pub(crate) const NOTICES_FILE: &str = "THIRD_PARTY_NOTICES.txt";
/// Where the page opens them.
pub(crate) const NOTICES_PATH: &str = "/notices.txt";
/// The page's subtitle for the license, as the desktop's About row shows it.
const LICENSE: &str = "MIT or Apache-2.0";

/// Where an installed Lighter keeps [`NOTICES_FILE`], given its executable: beside it (Windows,
/// the Linux tarball, the container image), in the macOS bundle's `Resources`
/// (`Contents/MacOS/lighter` → `Contents/Resources`), or in the Linux packages' documentation
/// folders (`/usr/lib/lighter/lighter` → `/usr/share/doc/lighter-app`).
pub(crate) fn notice_candidates(exe: &Path) -> Vec<PathBuf> {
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

/// The notices of the running executable's install, when it has them.
pub(crate) fn locate_notices() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    // A symlink in /usr/local/bin or /usr/bin resolves to the install it belongs to.
    let exe = exe.canonicalize().unwrap_or(exe);
    notice_candidates(&exe).into_iter().find(|p| p.is_file())
}

/// The target triple this server was built for (`x86_64-pc-windows-msvc`), from the compiler's
/// own configuration.
pub(crate) fn target_triple() -> String {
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

/// `GET /api/v1/about`: version, target, license, the releases page (the only update channel:
/// the server never checks for updates) and where the notices are, when this install has them.
pub(crate) fn document(has_notices: bool) -> Value {
    let repository = env!("CARGO_PKG_REPOSITORY").trim_end_matches('/');
    json!({
        "name": "Lighter",
        "version": env!("CARGO_PKG_VERSION"),
        "target": target_triple(),
        "license": LICENSE,
        "releases": format!("{repository}/releases"),
        "notices": has_notices.then_some(NOTICES_PATH),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_are_looked_for_where_each_install_puts_them() {
        let win = notice_candidates(Path::new(r"C:\Program Files\Lighter\lighter.exe"));
        assert_eq!(win[0], Path::new(r"C:\Program Files\Lighter").join(NOTICES_FILE));
        let mac = notice_candidates(Path::new("/Applications/Lighter.app/Contents/MacOS/lighter"));
        assert!(mac.contains(&PathBuf::from("/Applications/Lighter.app/Contents/Resources").join(NOTICES_FILE)));
        let linux = notice_candidates(Path::new("/usr/lib/lighter/lighter"));
        assert_eq!(linux[0], PathBuf::from("/usr/lib/lighter").join(NOTICES_FILE));
        assert!(linux.contains(&PathBuf::from("/usr/share/doc/lighter-app").join(NOTICES_FILE)));
        assert!(linux.contains(&PathBuf::from("/usr/share/licenses/lighter-app").join(NOTICES_FILE)));
        assert!(notice_candidates(Path::new("lighter")).iter().all(|p| p.ends_with(NOTICES_FILE)));
    }

    #[test]
    fn the_target_names_this_build() {
        let t = target_triple();
        assert!(t.starts_with(std::env::consts::ARCH), "{t}");
        if cfg!(all(windows, target_env = "msvc", target_arch = "x86_64")) {
            assert_eq!(t, "x86_64-pc-windows-msvc");
        }
        if cfg!(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64")) {
            assert_eq!(t, "x86_64-unknown-linux-gnu");
        }
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            assert_eq!(t, "aarch64-apple-darwin");
        }
    }

    #[test]
    fn the_document_names_version_license_and_releases() {
        let d = document(false);
        assert_eq!(d["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(d["license"], "MIT or Apache-2.0");
        assert!(d["releases"].as_str().unwrap().ends_with("/releases"));
        assert!(d["notices"].is_null());
        assert_eq!(document(true)["notices"], NOTICES_PATH);
    }
}
