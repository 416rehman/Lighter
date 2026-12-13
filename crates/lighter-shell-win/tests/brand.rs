//! The SVG files of the mark are written from `art`'s geometry, so the Linux icons, the web
//! mirror's favicon and the brand files can never drift from the rasterized icons.
//! `LIGHTER_BLESS=1 cargo test -p lighter-shell-win --test brand` rewrites them after a change
//! to the mark.

use std::path::{Path, PathBuf};

use lighter_shell_ext::art;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Every generated SVG: its path from the repository root and its expected content.
fn files() -> Vec<(&'static str, String)> {
    vec![
        ("packaging/linux/share/icons/hicolor/scalable/apps/io.github.lighter_app.lighter.svg", art::plated_svg(128)),
        // GNOME recolours #2e3436 in symbolic icons to the theme's foreground.
        (
            "packaging/linux/share/icons/hicolor/symbolic/apps/io.github.lighter_app.lighter-symbolic.svg",
            art::mark_svg(16, "#2e3436"),
        ),
        // Browser tabs draw it at 16 and 32 px; on a 32 grid every dot centre is a whole pixel.
        ("crates/lighter-server/web/favicon.svg", art::plated_svg(32)),
        ("docs/brand/lighter-icon.svg", art::plated_svg(256)),
        // The logo lockups embed this one: its rim is one unit on the 64 grid they draw it at.
        ("docs/brand/lighter-icon-64.svg", art::plated_svg(64)),
        ("docs/brand/lighter-mark-dark.svg", art::mark_svg(64, "#141415")),
        ("docs/brand/lighter-mark-light.svg", art::mark_svg(64, "#f4f4f5")),
    ]
}

#[test]
fn svg_files_match_the_mark() {
    let bless = std::env::var_os("LIGHTER_BLESS").is_some_and(|v| v == "1");
    let mut stale = Vec::new();
    for (relative, expected) in files() {
        let path = repo().join(relative);
        let current = std::fs::read_to_string(&path).unwrap_or_default();
        if current == expected {
            continue;
        }
        if bless {
            std::fs::create_dir_all(path.parent().expect("file in a folder")).expect("create folder");
            std::fs::write(&path, &expected).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        } else {
            stale.push(relative);
        }
    }
    assert!(stale.is_empty(), "out of date (rerun with LIGHTER_BLESS=1): {stale:?}");
}
