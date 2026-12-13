//! Windows resources of `lighter-worker-gpl.exe`: the application manifest (long paths, UTF-8
//! code page), the Lighter icon and VERSIONINFO, so Task Manager shows it as "Lighter worker
//! (GPL)"; through `lighter-cli`'s shared `build/winres.rs`.

#[allow(dead_code)]
#[path = "../lighter-cli/build/winres.rs"]
mod winres;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=../lighter-cli/build/winres.rs");
    println!("cargo::rerun-if-changed=../lighter-shell-win/src/art.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    winres::embed(
        &winres::Executable {
            name: "lighter-worker-gpl",
            description: "Lighter worker (GPL)",
            license: "GPL-3.0-or-later",
            manifest: &winres::crate_path("../../packaging/windows/lighter-worker.exe.manifest"),
        },
        &winres::app_icon(),
    );
}
