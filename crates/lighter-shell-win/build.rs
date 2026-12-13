//! Embeds the Lighter mark (both inks) and VERSIONINFO into `lighter_shell_ext.dll`.

use std::env;
use std::fs;
use std::path::PathBuf;

#[allow(dead_code)]
#[path = "src/art.rs"]
mod art;
#[path = "src/resfile.rs"]
mod resfile;
#[path = "src/resource_ids.rs"]
mod resource_ids;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=src/art.rs");
    println!("cargo::rerun-if-changed=src/resfile.rs");
    println!("cargo::rerun-if-changed=src/resource_ids.rs");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        println!(
            "cargo::warning=lighter_shell_ext.dll icon and version resources are linked only for MSVC targets; \
             this build's Explorer command will show no icon"
        );
        return;
    }

    let version = package_version();
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR for build scripts"));
    let res = out.join("lighter_shell_ext.res");
    fs::write(&res, resfile::shell_resources(version)).expect("write lighter_shell_ext.res");
    println!("cargo::rustc-link-arg-cdylib={}", res.display());
}

fn package_version() -> [u16; 4] {
    let mut parts = [0u16; 4];
    for (slot, key) in
        parts.iter_mut().zip(["CARGO_PKG_VERSION_MAJOR", "CARGO_PKG_VERSION_MINOR", "CARGO_PKG_VERSION_PATCH"])
    {
        *slot = env::var(key).ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    }
    parts
}
