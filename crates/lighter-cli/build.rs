//! Windows resources of `lighter.exe`: the application manifest (package identity for the
//! sparse package, long paths, UTF-8 code page), the Lighter icon and VERSIONINFO, through the
//! shared `build/winres.rs`. Also writes `lighter.ico`, the notification icon that
//! `lighter shell install` registers for the AppUserModelID, and on macOS the Finder Quick
//! Action's template icon.
//!
//! The manifest is `LIGHTER_EXE_MANIFEST` when set (release builds pass the one
//! `lighter-sparse-manifest --exe-manifest` generated with the signing publisher), else the
//! reference copy in `packaging/windows/sparse`.

use std::env;
use std::fs;
use std::path::PathBuf;

#[path = "build/winres.rs"]
mod winres;

use winres::art;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=build/winres.rs");
    println!("cargo::rerun-if-changed=../lighter-shell-win/src/art.rs");
    println!("cargo::rerun-if-env-changed=LIGHTER_EXE_MANIFEST");

    let out = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR for build scripts"));
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "macos" {
        // The Finder Quick Action's icon: a template image (black, alpha only) that Finder tints
        // for light and dark menus. Its name must end in "Template". 18 pt, at 1x and 2x.
        for (size, name) in [(18, "LighterTemplate.png"), (36, "LighterTemplate@2x.png")] {
            let png = art::encode_png(&art::mark(size, [0, 0, 0]), &winres::zlib);
            fs::write(out.join(name), png).unwrap_or_else(|e| panic!("write {name}: {e}"));
        }
        return;
    }
    if target_os != "windows" {
        return;
    }
    let icon = winres::app_icon();
    let images: Vec<art::IconImage<'_>> =
        icon.iter().map(|(size, data)| art::IconImage { size: *size, data }).collect();
    fs::write(out.join("lighter.ico"), art::ico_file(&images)).expect("write lighter.ico");

    let manifest = env::var_os("LIGHTER_EXE_MANIFEST")
        .map(PathBuf::from)
        .unwrap_or_else(|| winres::crate_path("../../packaging/windows/sparse/lighter.exe.manifest"));
    winres::embed(
        &winres::Executable {
            name: "lighter",
            description: "Lighter",
            license: "MIT OR Apache-2.0",
            manifest: &manifest,
        },
        &icon,
    );
}
