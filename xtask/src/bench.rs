//! `cargo xtask bench ui|engine`.
//!
//! - `ui`: the lighter-ui frame-time test (`crates/lighter-ui/tests/perf.rs`) in release mode.
//! - `engine`: builds both workers, then runs `lighter-bench-engine` (this crate's binary,
//!   feature `engine-bench`) against a generated corpus with the bundled tools.

use anyhow::{Context, Result};

use crate::cache::Cache;
use crate::executables::EXECUTABLES;
use crate::lock::DepsLock;
use crate::tools;
use crate::ui;
use crate::workspace::{Workspace, run};

#[derive(Debug, clap::Subcommand)]
pub enum Bench {
    /// Frame-time benchmark of the desktop UI (lighter-ui's perf test, release build)
    Ui {
        /// Parallel cargo jobs for the build
        #[arg(short, long)]
        jobs: Option<u32>,
        /// Extra arguments for the test binary (after `--`)
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Compression throughput per group and discovery walk rate, through lighter-core
    Engine(EngineArgs),
}

#[derive(Debug, clap::Args)]
pub struct EngineArgs {
    /// Files generated per format (PNG, JPEG, SVG, DOCX, PDF, WAV, JSON, XML, GZip)
    #[arg(long, default_value_t = 24)]
    pub files: usize,
    /// Empty files in the discovery tree (reused between runs)
    #[arg(long, default_value_t = 250_000)]
    pub walk_files: usize,
    /// Only these groups (repeatable)
    #[arg(long = "group", value_name = "GROUP", value_parser = ["images", "docs", "video", "audio", "misc"])]
    pub groups: Vec<String>,
    /// Fail when the walk is below the throughput target or any file fails
    #[arg(long)]
    pub check: bool,
    /// Regenerate the corpus and discovery tree
    #[arg(long)]
    pub fresh: bool,
    /// Remove the generated corpus and tree afterwards
    #[arg(long)]
    pub clean: bool,
    /// Parallel cargo jobs for the builds
    #[arg(short, long)]
    pub jobs: Option<u32>,
}

pub fn run_bench(workspace: &Workspace, bench: &Bench) -> Result<()> {
    match bench {
        Bench::Ui { jobs, args } => {
            let mut cargo = workspace.cargo("test");
            cargo.args(["-p", "lighter-ui", "--release", "--test", "perf"]);
            if let Some(jobs) = jobs {
                cargo.args(["-j", &jobs.to_string()]);
            }
            cargo.args(["--", "--nocapture"]).args(args);
            run(&mut cargo)
        }
        Bench::Engine(args) => engine(workspace, args),
    }
}

fn engine(workspace: &Workspace, args: &EngineArgs) -> Result<()> {
    let lock = DepsLock::load(&workspace.lock_path())?;
    let cache = Cache::from_env()?;
    let host = &workspace.host;
    let build_path = crate::dist::build_tool_path(workspace, &lock, &cache, std::slice::from_ref(host))?;
    let tools_dir = match tools::prepare(workspace, &lock, &cache, host, false) {
        Ok(prepared) => Some(prepared.dir),
        Err(e) => {
            ui::warn(format!("{e:#}\n         video, audio and PDF files will fail without the bundled tools"));
            None
        }
    };
    let mut worker_dir = None;
    for exe in EXECUTABLES.iter().filter(|e| e.package.starts_with("lighter-worker")) {
        let built = exe.build(workspace, host, args.jobs, &build_path, &[])?;
        worker_dir = built.parent().map(std::path::Path::to_path_buf);
    }
    let worker_dir = worker_dir.context("no worker executables are defined")?;

    let scratch = workspace.scratch_dir("bench");
    let mut cargo = workspace.cargo("run");
    cargo.args(["-p", "xtask", "--release", "--features", "engine-bench", "--bin", "lighter-bench-engine"]);
    if let Some(jobs) = args.jobs {
        cargo.args(["-j", &jobs.to_string()]);
    }
    cargo.arg("--").arg("--dir").arg(&scratch);
    cargo.args(["--files", &args.files.to_string(), "--walk-files", &args.walk_files.to_string()]);
    for group in &args.groups {
        cargo.args(["--group", group]);
    }
    if args.check {
        cargo.arg("--check");
    }
    if args.fresh {
        cargo.arg("--fresh");
    }
    cargo.env(lighter_env::WORKER_DIR, &worker_dir);
    match &tools_dir {
        Some(dir) => cargo.env(lighter_env::TOOLS_DIR, dir),
        None => cargo.env_remove(lighter_env::TOOLS_DIR),
    };
    let result = run(&mut cargo);
    if args.clean {
        std::fs::remove_dir_all(&scratch).with_context(|| format!("removing {}", scratch.display()))?;
        ui::status("Removed", ui::path(&scratch));
    } else {
        ui::note(format!(
            "the corpus and discovery tree stay in {} for the next run (--clean removes them)",
            ui::path(&scratch)
        ));
    }
    result
}

/// Environment variables lighter-core reads (`lighter_core::tools`), kept here so everyday
/// xtask builds do not compile the engine.
mod lighter_env {
    pub const TOOLS_DIR: &str = "LIGHTER_TOOLS_DIR";
    pub const WORKER_DIR: &str = "LIGHTER_WORKER_DIR";
}
