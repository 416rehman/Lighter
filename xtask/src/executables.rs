//! What Lighter ships, and how each piece is built: one
//! `cargo build -p` per executable, so Cargo's feature unification never links native or GPL
//! engines into the MIT/Apache binaries.

use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, ensure};

use crate::ui;
use crate::workspace::{Os, Target, Workspace, run};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Artifact {
    /// `[[bin]]` target name.
    Bin(&'static str),
    /// `[lib] crate-type = ["cdylib"]` name, and the file name it ships as (`{}` = cargo's).
    Cdylib { lib: &'static str, ships_as: Option<&'static str> },
}

#[derive(Debug, Clone, Copy)]
pub struct Executable {
    pub package: &'static str,
    pub artifact: Artifact,
    pub profile: &'static str,
    /// `None`: every OS.
    pub only_on: Option<Os>,
    /// MIT OR Apache-2.0 binaries that must never contain GNU copyleft code.
    pub permissive: bool,
    /// Starts the bundled tools (FFmpeg, qpdf) through the sandbox.
    pub runs_tools: bool,
    /// Needs NASM to build (C engines with assembly).
    pub needs_nasm: bool,
}

pub const EXECUTABLES: [Executable; 6] = [
    Executable {
        package: "lighter-cli",
        artifact: Artifact::Bin("lighter"),
        // `dist-small` (opt-level s) keeps the CLI under the 15 MB budget.
        profile: "dist-small",
        only_on: None,
        permissive: true,
        runs_tools: true,
        needs_nasm: false,
    },
    Executable {
        package: "lighter-ui",
        artifact: Artifact::Bin("lighter-app"),
        profile: "release",
        only_on: None,
        permissive: true,
        runs_tools: true,
        needs_nasm: false,
    },
    Executable {
        package: "lighter-worker",
        artifact: Artifact::Bin("lighter-worker"),
        profile: "release",
        only_on: None,
        permissive: true,
        runs_tools: false,
        needs_nasm: true,
    },
    Executable {
        package: "lighter-worker-gpl",
        artifact: Artifact::Bin("lighter-worker-gpl"),
        profile: "release",
        only_on: None,
        permissive: false,
        runs_tools: false,
        needs_nasm: true,
    },
    Executable {
        package: "lighter-shell-win",
        artifact: Artifact::Cdylib { lib: "lighter_shell_ext", ships_as: None },
        profile: "release",
        only_on: Some(Os::Windows),
        permissive: true,
        runs_tools: false,
        needs_nasm: false,
    },
    Executable {
        package: "lighter-shell-nautilus",
        artifact: Artifact::Cdylib { lib: "nautilus_lighter", ships_as: Some("libnautilus-lighter.so") },
        profile: "release",
        only_on: Some(Os::Linux),
        permissive: true,
        runs_tools: false,
        needs_nasm: false,
    },
];

/// Keep the SBOM, licence audit and cargo build on exactly the same feature set.
pub fn distribution_features(package: &str) -> &'static [&'static str] {
    distribution_features_for(package, false)
}

/// Cargo feature flags for `package`, optionally enabling `system-codecs` fallback to `PATH`.
pub fn distribution_features_for(package: &str, system_codecs: bool) -> &'static [&'static str] {
    match (package, system_codecs) {
        ("lighter-cli", false) => &["--no-default-features", "--features", "bundled-host"],
        ("lighter-cli", true) => &["--no-default-features", "--features", "bundled-host,system-codecs"],
        ("lighter-ui", true) => &["--features", "system-codecs"],
        _ => &[],
    }
}

impl Executable {
    pub fn applies_to(&self, target: &Target) -> bool {
        self.only_on.is_none_or(|os| target.os().is_ok_and(|t| t == os))
    }

    /// The name used for SBOMs and messages (`lighter`, `lighter_shell_ext`).
    pub fn name(&self) -> &'static str {
        match self.artifact {
            Artifact::Bin(name) | Artifact::Cdylib { lib: name, .. } => name,
        }
    }

    /// The file cargo writes.
    pub fn built_file(&self, target: &Target) -> String {
        match self.artifact {
            Artifact::Bin(name) => target.exe(name),
            Artifact::Cdylib { lib, .. } => target.cdylib(lib),
        }
    }

    /// The file name in the dist folder.
    pub fn shipped_file(&self, target: &Target) -> String {
        match self.artifact {
            Artifact::Cdylib { ships_as: Some(name), .. } => name.to_owned(),
            _ => self.built_file(target),
        }
    }

    pub fn built_path(&self, workspace: &Workspace, target: &Target) -> PathBuf {
        workspace.artifact_dir(target, self.profile).join(self.built_file(target))
    }

    /// `cargo build -p <package> --bin|--lib --profile <p> --target <t>`, on its own, with
    /// `path_prefix` before `PATH` and `env` set for build scripts.
    pub fn build(
        &self,
        workspace: &Workspace,
        target: &Target,
        jobs: Option<u32>,
        path_prefix: &[PathBuf],
        env: &[(&str, &str)],
    ) -> Result<PathBuf> {
        self.build_with_features(workspace, target, jobs, path_prefix, env, false)
    }

    /// Same as [`Self::build`], with optional `system-codecs` feature forwarding.
    pub fn build_with_features(
        &self,
        workspace: &Workspace,
        target: &Target,
        jobs: Option<u32>,
        path_prefix: &[PathBuf],
        env: &[(&str, &str)],
        system_codecs: bool,
    ) -> Result<PathBuf> {
        ui::status("Building", format!("{} ({}, {} profile)", self.name(), target, self.profile));
        let static_cxx = target.os()? == Os::Linux && matches!(self.package, "lighter-worker" | "lighter-worker-gpl");
        let mut cargo = workspace.cargo(if static_cxx { "rustc" } else { "build" });
        cargo.args(["-p", self.package, "--profile", self.profile, "--target", target.triple()]);
        cargo.args(distribution_features_for(self.package, system_codecs));
        match self.artifact {
            Artifact::Bin(name) => cargo.args(["--bin", name]),
            Artifact::Cdylib { .. } => cargo.arg("--lib"),
        };
        if let Some(jobs) = jobs {
            cargo.args(["-j", &jobs.to_string()]);
        }
        if !path_prefix.is_empty() {
            let path = std::env::var_os("PATH").unwrap_or_default();
            let joined = std::env::join_paths(path_prefix.iter().cloned().chain(std::env::split_paths(&path)))
                .context("joining PATH")?;
            cargo.env("PATH", joined);
        }
        cargo.envs(env.iter().copied());
        if static_cxx {
            let dir = static_cxx_dir(workspace, target)?;
            cargo.args(["--", "-L"]).arg(format!("native={}", dir.display()));
        }
        run(&mut cargo).with_context(|| format!("building {}", self.name()))?;
        let built = self.built_path(workspace, target);
        ensure!(built.is_file(), "cargo finished but {} is missing", built.display());
        Ok(built)
    }
}

/// Native codecs request `-lstdc++`. Search an isolated directory with only the target's
/// static C++ runtime first, leaving glibc and the compiler's unwinder dynamically linked.
/// Pass it to the final worker link alone so this does not change dependency fingerprints.
fn static_cxx_dir(workspace: &Workspace, target: &Target) -> Result<PathBuf> {
    let key = format!("CXX_{}", target.triple().replace('-', "_"));
    let compiler = std::env::var_os(key).or_else(|| std::env::var_os("CXX")).unwrap_or_else(|| "c++".into());
    let archive = crate::workspace::output(Command::new(compiler).arg("-print-file-name=libstdc++.a"))?;
    let source = std::path::Path::new(archive.trim());
    ensure!(source.is_absolute() && source.is_file(), "install the static C++ runtime for {target} (libstdc++.a)");
    let dir = workspace.target_dir.join("lighter-static-cxx").join(target.triple());
    std::fs::create_dir_all(&dir)?;
    std::fs::copy(source, dir.join("libstdc++.a"))?;
    Ok(dir)
}

/// The executables built for `target`, in build order.
pub fn for_target(target: &Target) -> Vec<&'static Executable> {
    EXECUTABLES.iter().filter(|e| e.applies_to(target)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_platform_ships_its_shell_integration() {
        let names = |t: &str| for_target(&Target::new(t).unwrap()).iter().map(|e| e.name()).collect::<Vec<_>>();
        assert_eq!(
            names("x86_64-pc-windows-msvc"),
            ["lighter", "lighter-app", "lighter-worker", "lighter-worker-gpl", "lighter_shell_ext"]
        );
        assert_eq!(
            names("x86_64-unknown-linux-gnu"),
            ["lighter", "lighter-app", "lighter-worker", "lighter-worker-gpl", "nautilus_lighter"]
        );
        assert_eq!(names("aarch64-apple-darwin"), ["lighter", "lighter-app", "lighter-worker", "lighter-worker-gpl"]);
        let linux = Target::new("x86_64-unknown-linux-gnu").unwrap();
        let nautilus = EXECUTABLES.iter().find(|e| e.package == "lighter-shell-nautilus").unwrap();
        assert_eq!(nautilus.built_file(&linux), "libnautilus_lighter.so");
        assert_eq!(nautilus.shipped_file(&linux), "libnautilus-lighter.so");
    }

    #[test]
    fn only_the_gpl_worker_may_be_copyleft() {
        let copyleft: Vec<_> = EXECUTABLES.iter().filter(|e| !e.permissive).map(|e| e.package).collect();
        assert_eq!(copyleft, ["lighter-worker-gpl"]);
    }

    #[test]
    fn system_codecs_features_keep_cli_and_ui_flags_distinct() {
        assert_eq!(distribution_features("lighter-cli"), ["--no-default-features", "--features", "bundled-host"]);
        assert_eq!(
            distribution_features_for("lighter-cli", true),
            ["--no-default-features", "--features", "bundled-host,system-codecs"]
        );
        assert!(distribution_features_for("lighter-ui", false).is_empty());
        assert_eq!(distribution_features_for("lighter-ui", true), ["--features", "system-codecs"]);
        assert!(distribution_features_for("lighter-worker", true).is_empty());
    }
}
