//! Builds the vendored libjxl when the native engines are enabled.
//!
//! `jpegxl-src` picks the Visual Studio generator with the ClangCL toolset on Windows, which is an
//! optional Visual Studio component. When the caller has not chosen a generator, prefer Ninja
//! (shipped with Visual Studio's CMake tools) so a stock MSVC install builds libjxl with cl.exe.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(feature = "engine-native")]
    native::build_libjxl();
}

#[cfg(feature = "engine-native")]
mod native {
    use std::env;
    use std::path::PathBuf;
    use std::process::Command;

    pub fn build_libjxl() {
        println!("cargo:rerun-if-env-changed=CMAKE_GENERATOR");
        let msvc = env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
        if msvc
            && env::var_os("CMAKE_GENERATOR").is_none()
            && let Some(dir) = ninja_dir()
        {
            let mut paths: Vec<PathBuf> =
                env::var_os("PATH").map(|p| env::split_paths(&p).collect()).unwrap_or_default();
            if let Some(dir) = dir {
                paths.insert(0, dir);
            }
            let joined = env::join_paths(paths).expect("PATH entries are valid");
            // SAFETY: build scripts are single-threaded at this point; nothing reads the
            // environment concurrently.
            unsafe {
                env::set_var("PATH", joined);
                env::set_var("CMAKE_GENERATOR", "Ninja");
            }
        }
        jpegxl_src::build();
    }

    /// `Some(None)` when `ninja` is already on PATH, `Some(Some(dir))` for Visual Studio's copy.
    fn ninja_dir() -> Option<Option<PathBuf>> {
        if runs(&PathBuf::from("ninja")) {
            return Some(None);
        }
        let program_files = env::var_os("ProgramFiles(x86)").or_else(|| env::var_os("ProgramFiles"))?;
        let vswhere =
            PathBuf::from(program_files).join("Microsoft Visual Studio").join("Installer").join("vswhere.exe");
        let out = Command::new(vswhere)
            .args(["-latest", "-products", "*", "-requires", "Microsoft.VisualStudio.Component.VC.Tools.x86.x64"])
            .args(["-property", "installationPath"])
            .output()
            .ok()?;
        let root = String::from_utf8(out.stdout).ok()?;
        let dir = PathBuf::from(root.trim())
            .join("Common7")
            .join("IDE")
            .join("CommonExtensions")
            .join("Microsoft")
            .join("CMake")
            .join("Ninja");
        runs(&dir.join("ninja.exe")).then_some(Some(dir))
    }

    fn runs(program: &PathBuf) -> bool {
        Command::new(program).arg("--version").output().is_ok_and(|o| o.status.success())
    }
}
