//! `cargo xtask size-check`: the binary budget (`core_cli_binary_mb < 15`, SI
//! megabytes) for the `lighter` CLI, and a size report for everything else in the dist folder.

use anyhow::{Result, bail};

use crate::executables;
use crate::ui;
use crate::workspace::{Workspace, select_targets};

/// `core_cli_binary_mb: 15` (strictly less than).
pub const CLI_BUDGET_BYTES: u64 = 15_000_000;

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Target triple whose dist folder to check (repeatable) [default: the host]
    #[arg(long = "target", value_name = "TRIPLE")]
    pub targets: Vec<String>,
}

pub fn run(workspace: &Workspace, args: &Args) -> Result<()> {
    let mut over = Vec::new();
    for target in select_targets(workspace, &args.targets, false)? {
        let dist = workspace.dist_dir(&target);
        if !dist.is_dir() {
            bail!("{} does not exist; run `cargo xtask dist --target {target}` first", dist.display());
        }
        let mut table = ui::Table::new(&[("file", false), ("size", true), ("budget", true), ("", false)]);
        let mut missing = Vec::new();
        for exe in executables::for_target(&target) {
            let file = exe.shipped_file(&target);
            let Ok(meta) = std::fs::metadata(dist.join(&file)) else {
                missing.push(file);
                continue;
            };
            let budget = (exe.package == "lighter-cli").then_some(CLI_BUDGET_BYTES);
            let verdict = match budget {
                Some(b) if meta.len() >= b => {
                    over.push(format!("{file} ({target}) is {}, budget {}", ui::bytes(meta.len()), ui::bytes(b)));
                    "over budget"
                }
                Some(_) => "ok",
                None => "",
            };
            table.row(vec![file, ui::bytes(meta.len()), budget.map(ui::bytes).unwrap_or_default(), verdict.to_owned()]);
        }
        let tools = dir_size(&dist.join("tools"));
        table.row(vec!["tools/ (bundled programs)".to_owned(), ui::bytes(tools), String::new(), String::new()]);
        table.row(vec!["dist folder total".to_owned(), ui::bytes(dir_size(&dist)), String::new(), String::new()]);
        println!("{target}");
        table.print();
        if !missing.is_empty() {
            bail!(
                "{} is incomplete: {} missing; rerun `cargo xtask dist --target {target}`",
                dist.display(),
                missing.join(", ")
            );
        }
    }
    if !over.is_empty() {
        bail!("binary size budget exceeded:\n  {}", over.join("\n  "));
    }
    ui::status("Finished", format!("lighter is under the {} budget", ui::bytes(CLI_BUDGET_BYTES)));
    Ok(())
}

fn dir_size(dir: &std::path::Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries
        .flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_size(&e.path()),
            Ok(_) => e.metadata().map_or(0, |m| m.len()),
            Err(_) => 0,
        })
        .sum()
}
