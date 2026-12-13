//! The X11 window icon, and the Windows resources of `lighter-app.exe`: the application
//! manifest (per-monitor DPI v2, long paths, UTF-8 code page), the Lighter icon that the window,
//! taskbar and Alt+Tab show, and VERSIONINFO, through `lighter-cli`'s shared `build/winres.rs`.

#[allow(dead_code)]
#[path = "../lighter-cli/build/winres.rs"]
mod winres;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=../lighter-cli/build/winres.rs");
    println!("cargo::rerun-if-changed=../lighter-shell-win/src/art.rs");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" && target_os != "macos" {
        // The X11 window icon (`_NET_WM_ICON`), rasterized here instead of at startup.
        let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
        let icon = winres::art::plated_mark(64, 1);
        std::fs::write(out.join("window-icon.rgba"), icon.rgba).expect("write window-icon.rgba");
        return;
    }
    if target_os != "windows" {
        return;
    }
    winres::embed(
        &winres::Executable {
            name: "lighter-app",
            description: "Lighter",
            license: "MIT OR Apache-2.0",
            manifest: &winres::crate_path("../../packaging/windows/lighter-app.exe.manifest"),
        },
        &winres::app_icon(),
    );
}
