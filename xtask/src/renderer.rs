//! Live window probes, with a private IPC endpoint and state directory per invocation.
//! The optional throughput comparison runs the actual desktop engine on identical input
//! sets in fresh directories. No fixture is ever submitted to the user's running app.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::ui;
use crate::workspace::{self, Workspace};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

#[derive(Debug, clap::Subcommand)]
pub enum Ui {
    /// Exercise CPU startup, idle, animation and automatic GPU failure recovery
    Nogpu {
        /// Use an existing lighter-app executable instead of building the release binary
        #[arg(long, global = true)]
        app: Option<PathBuf>,
        /// Also save the JSON report at this path
        #[arg(long, global = true)]
        out: Option<PathBuf>,
        /// Fail the run if timing or memory budgets are missed
        #[arg(long, global = true)]
        check: bool,
        #[command(subcommand)]
        workload: Option<Workload>,
    },
}

#[derive(Debug, clap::Subcommand)]
pub enum Workload {
    /// Compare the live CPU renderer with a minimized window while compressing SVGs
    Compress {
        #[arg(long,default_value_t=384,value_parser=clap::value_parser!(u32).range(1..=10000))]
        files: u32,
        #[arg(long,default_value_t=5,value_parser=clap::value_parser!(u32).range(1..=25))]
        trials: u32,
    },
}

fn corpus(dir: &Path, files: u32) -> Result<()> {
    fs::create_dir(dir)?;
    for i in 0..files {
        let mut xml = String::from(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"800\" height=\"600\" viewBox=\"0 0 800 600\">\n",
        );
        for j in 0..160 {
            let x = (j * 137 + i * 83) % 800;
            let y = (j * 239 + i * 169) % 600;
            let radius = (j * 17 + i) % 40 + 4;
            xml.push_str(&format!("  <circle cx=\"{x}.000000\" cy=\"{y}.000000\" r=\"{radius}.000000\" style=\"fill:#465e7b;stroke:none\"/>\n"));
        }
        xml.push_str("</svg>\n");
        fs::write(dir.join(format!("drawing-{i:05}.svg")), xml)?;
    }
    Ok(())
}

fn probe(app: &Path, kind: &str, files: u32, minimized: bool) -> Result<Value> {
    let temp = tempfile::Builder::new().prefix("lighter-ui-").tempdir()?;
    let root = temp.path();
    let output = root.join("probe.json");
    #[cfg(windows)]
    let endpoint = PathBuf::from(format!("lighter-render-{}", std::process::id()));
    #[cfg(unix)]
    let endpoint = root.join("ipc.sock");
    let mut command = Command::new(app);
    command
        .env("LIGHTER_RENDERER", if kind == "switch" { "auto" } else { "cpu" })
        .env("LIGHTER_UI_PROBE", kind)
        .env("LIGHTER_UI_PROBE_OUT", &output)
        .env("LIGHTER_IPC_ENDPOINT", endpoint)
        .env_remove("LIGHTER_UI_PROBE_MINIMIZED")
        .env("LIGHTER_CONFIG_DIR", root.join("config"))
        .env("LIGHTER_DATA_DIR", root.join("data"))
        .env("LIGHTER_CACHE_DIR", root.join("cache"))
        .env("XDG_STATE_HOME", root)
        .env("LOCALAPPDATA", root);
    #[cfg(target_os = "macos")]
    command.env("HOME", root);
    if files > 0 {
        let input = root.join("inputs");
        corpus(&input, files)?;
        command.arg(input).env("LIGHTER_UI_PROBE_FILES", files.to_string());
        if minimized {
            command.env("LIGHTER_UI_PROBE_MINIMIZED", "1");
        }
    }
    ui::status("Probing", format!("{kind}{}", if minimized { " (minimized)" } else { "" }));
    let mut child = command.spawn().with_context(|| format!("starting {}", app.display()))?;
    let deadline = Instant::now() + Duration::from_secs(if files > 0 { 135 } else { 35 });
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "{kind} failed: {status}");
            break;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{kind} timed out");
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    let report: Value = serde_json::from_slice(&fs::read(output).context("missing UI probe result")?)?;
    if kind != "switch" {
        ensure!(report["adapter"] == "CPU", "{kind} did not run on the CPU");
    }
    if files > 0 {
        ensure!(!minimized || report["frames"] == 0, "minimized baseline redrew: {report}");
        ensure!(
            report["saved"].as_u64() == Some(u64::from(files)),
            "the engine did not compress every input: {report}"
        );
    }
    Ok(report)
}

fn compare(app: &Path, files: u32, trials: u32) -> Result<Value> {
    let mut timings = [Vec::new(), Vec::new()];
    let mut runs = Vec::new();
    for trial in 0..trials {
        for pass in 0..2 {
            let minimized = (trial + pass) % 2 != 0;
            let result = probe(app, "compress", files, minimized)?;
            timings[usize::from(minimized)].push(result["elapsed_ms"].as_f64().context("missing elapsed time")?);
            runs.push(json!({"minimized":minimized,"result":result}));
        }
    }
    let [live, baseline] = timings.map(|mut v| {
        v.sort_by(f64::total_cmp);
        (v[(v.len() - 1) / 2] + v[v.len() / 2]) / 2.0
    });
    Ok(json!({"files":files,"live_ms":live,"minimized_ms":baseline,
        "overhead_pct":100.0*(live/baseline-1.0),"runs":runs}))
}

fn check(report: &Value) -> Result<()> {
    if let Some(t) = report.get("overhead_pct") {
        if std::thread::available_parallelism().is_ok_and(|n| n.get() > 1) {
            ensure!(t.as_f64().is_some_and(|d| d <= 3.0), "compression overhead exceeds 3%");
        }
        for sample in report["runs"].as_array().context("missing compression trials")? {
            let run = &sample["result"];
            if sample["minimized"] == false
                && let Some(n) = run["min_frames_per_second"].as_u64()
            {
                ensure!(n >= 60, "live compression fell below 60 fps");
            }
        }
        return Ok(());
    }
    if let Some(first) = report["startup"]["first_pixels_ms"].as_f64() {
        ensure!(first < 100.0, "first pixels took {first:.2} ms");
    }
    let idle = &report["idle"];
    ensure!(idle["idle_frames_in_1500ms"] == 0, "window did not settle");
    for name in ["working_set_mb", "working_set_after_next_frame_mb"] {
        if let Some(mb) = idle[name].as_f64() {
            ensure!(mb < 25.0, "{name} exceeded 25 MB");
        }
    }
    let pacing = &report["pacing"];
    ensure!(pacing["frames"].as_u64().unwrap_or_default() >= 180, "fewer than 180 frames in three seconds");
    ensure!(pacing["interval_p99_ms"].as_f64().is_some_and(|ms| ms <= 16.7), "frame interval p99 exceeded 16.7 ms");
    let switch = &report["switch"];
    ensure!(switch["cpu_presented"] == true, "CPU recovery did not present a frame");
    ensure!(switch["started_on_gpu"] != true || switch["gpu_restored"] == true, "GPU was not restored");
    Ok(())
}

pub fn run(workspace: &Workspace, cmd: &Ui) -> Result<()> {
    let Ui::Nogpu { app, out, check: strict, workload } = cmd;
    let exe = if let Some(path) = app {
        path.canonicalize().with_context(|| format!("opening {}", path.display()))?
    } else {
        workspace::run(workspace.cargo("build").args([
            "--offline",
            "--release",
            "-p",
            "lighter-ui",
            "--bin",
            "lighter-app",
        ]))?;
        workspace.target_dir.join("release").join(workspace.host.exe("lighter-app"))
    };
    let report = match workload {
        Some(Workload::Compress { files, trials }) => compare(&exe, *files, *trials)?,
        None => {
            let mut document = json!({});
            for kind in ["startup", "idle", "pacing", "compartment", "switch"] {
                document[kind] = probe(&exe, kind, 0, false)?;
            }
            document
        }
    };
    let json = serde_json::to_string_pretty(&report)?;
    println!("{json}");
    if let Some(path) = out {
        fs::write(path, &json)?;
    }
    if *strict {
        check(&report)?;
    }
    Ok(())
}
