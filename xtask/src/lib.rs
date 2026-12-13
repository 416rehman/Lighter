//! Release automation behind `cargo xtask`.
//!
//! One module per command, plus the shared pieces the commands (and the `package-*` commands
//! that build installers from a staged dist folder) are built from:
//!
//! - [`workspace`]: workspace root, cargo target dir, host triple, release targets, cargo runs.
//! - [`lock`]: `packaging/deps.lock.toml`, the pinned third-party archives.
//! - [`cache`] and [`archive`]: the download cache (the only network access) and extraction.
//! - [`tools`]: the per-target bundled-tools folder prepared from the cache.
//! - [`executables`]: what ships, built one `cargo build -p` at a time.
//! - [`metadata`] and [`spdx`]: per-executable dependency resolution and licence expressions.
//! - [`package`]: what the package commands share: release file names and versions, the
//!   package layout, reproducible archives, artifact SBOMs, unpacking packages for inspection.
//!
//! Only `fetch-deps` touches the network; every other command works from the cache, so builds
//! and packaging run offline.

pub mod archive;
pub mod audit;
pub mod bench;
pub mod cache;
pub mod checksums;
pub mod dist;
pub mod executables;
pub mod fetch;
pub mod fonts;
pub mod license;
pub mod lock;
pub mod metadata;
pub mod notices;
pub mod package;
pub mod package_linux;
pub mod package_macos;
pub mod package_oci;
pub mod package_windows;
pub mod release;
pub mod renderer;
pub mod sbom;
pub mod sign;
pub mod size;
pub mod spdx;
pub mod tools;
pub mod ui;
pub mod verify;
pub mod workspace;

#[cfg(test)]
pub(crate) mod testutil {
    use std::path::PathBuf;

    /// An empty directory for one test under cargo's target directory (never the user's
    /// folders): `<target>/xtask-tests/<name>`.
    pub fn dir(name: &str) -> PathBuf {
        let exe = std::env::current_exe().expect("test executable path");
        // <target>[/<triple>]/<profile>/deps/xtask-<hash>
        let target = exe.ancestors().nth(3).expect("test executable inside a target directory");
        let dir = target.join("xtask-tests").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("creating test directory");
        dir
    }
}
