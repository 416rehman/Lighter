//! `cargo xtask license-check`: no GNU copyleft crate may be compiled into the MIT/Apache
//! executables, checked per target with each executable's own
//! feature resolution. The GPL-3.0-or-later worker may hold GPL code, but nothing that cannot be
//! combined into it (GPL-2.0-only). Every crate must declare a licence that can be judged.
//!
//! The check only reads: `cargo xtask dist` writes the notices for the binaries it builds.

use std::path::Path;

use anyhow::{Result, bail};

use crate::executables::{self, Executable};
use crate::lock::DepsLock;
use crate::metadata::{Graph, Metadata};
use crate::notices::{self, NoticeInputs};
use crate::spdx::{Expr, conflicts_with_gpl3, is_gnu_copyleft};
use crate::tools::PreparedTools;
use crate::ui;
use crate::workspace::{RELEASE_TARGETS, Target, Workspace, parse_targets};

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Target triple to check (repeatable) [default: every release target]
    #[arg(long = "target", value_name = "TRIPLE")]
    pub targets: Vec<String>,
}

/// A crate that must not be where it is.
#[derive(Debug, Clone)]
pub struct Violation {
    pub executable: &'static str,
    pub target: Target,
    pub path: String,
    pub reason: String,
}

pub fn run(workspace: &Workspace, args: &Args) -> Result<()> {
    let targets = if args.targets.is_empty() { parse_targets(RELEASE_TARGETS)? } else { parse_targets(&args.targets)? };
    let metadata = Metadata::load(workspace)?;
    let mut table = ui::Table::new(&[("target", false), ("executable", false), ("crates", true), ("result", false)]);
    let mut violations = Vec::new();
    for target in &targets {
        for exe in executables::for_target(target) {
            let graph = Graph::resolve(workspace, exe.package, target)?;
            let found = check(exe, target, &graph, &metadata)?;
            let crates = graph.nodes.len();
            let result = match (found.len(), exe.permissive) {
                (0, true) => "ok".to_owned(),
                (0, false) => "ok (GPL-3.0-or-later)".to_owned(),
                (1, _) => "1 violation".to_owned(),
                (n, _) => format!("{n} violations"),
            };
            table.row(vec![target.to_string(), exe.name().to_owned(), crates.to_string(), result]);
            violations.extend(found);
        }
    }
    table.print();
    if !violations.is_empty() {
        bail!("licence check failed:\n  {}", describe(&violations));
    }
    ui::status(
        "Finished",
        format!(
            "no GNU copyleft crates in the MIT/Apache executables ({} target{})",
            targets.len(),
            if targets.len() == 1 { "" } else { "s" }
        ),
    );
    Ok(())
}

/// One line per violation, with the dependency path that pulls the crate in.
pub fn describe(violations: &[Violation]) -> String {
    violations
        .iter()
        .map(|v| format!("{} ({}): {}\n    via {}", v.executable, v.target, v.reason, v.path))
        .collect::<Vec<_>>()
        .join("\n  ")
}

/// Every crate an executable compiles (including build scripts and proc-macros) must declare a
/// licence that can be judged. In the MIT/Apache executables each must allow a choice without
/// GNU copyleft; in the GPL worker, a choice that can be combined into GPL-3.0-or-later.
pub fn check(exe: &Executable, target: &Target, graph: &Graph, metadata: &Metadata) -> Result<Vec<Violation>> {
    let allowed: &dyn Fn(&str) -> bool =
        if exe.permissive { &|id: &str| !is_gnu_copyleft(id) } else { &|id: &str| !conflicts_with_gpl3(id) };
    let mut out = Vec::new();
    for node in graph.nodes.values() {
        let license = node.license.clone().or_else(|| metadata.packages.get(&node.key).and_then(|p| p.license.clone()));
        let reason = match license {
            None => Some(format!("{} has no SPDX licence expression to check", node.key)),
            Some(text) => match Expr::parse(&text) {
                Err(e) => Some(format!("{}: {e}", node.key)),
                Ok(expr) if !expr.allows(allowed) && exe.permissive => Some(format!("{} is {text}", node.key)),
                Ok(expr) if !expr.allows(allowed) => {
                    Some(format!("{} is {text}, which cannot be combined into GPL-3.0-or-later", node.key))
                }
                Ok(_) => None,
            },
        };
        if let Some(reason) = reason {
            let path = graph.path_to(&node.key).iter().map(|k| k.name.clone()).collect::<Vec<_>>().join(" → ");
            let reason = if node.shipped { reason } else { format!("{reason} (build-time only)") };
            out.push(Violation { executable: exe.name(), target: target.clone(), path, reason });
        }
    }
    Ok(out)
}

/// Writes `<dir>/THIRD_PARTY_NOTICES.txt` for `target` from already resolved graphs.
pub fn write_notices(
    dir: &Path,
    workspace: &Workspace,
    target: &Target,
    lock: &DepsLock,
    metadata: &Metadata,
    graphs: &[Graph],
    tools: &PreparedTools,
) -> Result<()> {
    let text = notices::third_party_notices(&NoticeInputs { workspace, target, lock, metadata, graphs, tools })?;
    let path = dir.join("THIRD_PARTY_NOTICES.txt");
    std::fs::write(&path, text)?;
    ui::status("Wrote", format!("THIRD_PARTY_NOTICES.txt ({})", ui::bytes(std::fs::metadata(&path)?.len())));
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;
    use crate::metadata::{Key, Node};

    fn key(name: &str) -> Key {
        Key { name: name.into(), version: "1.0.0".into() }
    }

    fn node(name: &str, license: Option<&str>, shipped: bool, deps: &[&str]) -> (Key, Node) {
        (
            key(name),
            Node {
                key: key(name),
                license: license.map(str::to_owned),
                features: BTreeSet::new(),
                shipped,
                deps: deps.iter().map(|d| key(d)).collect(),
            },
        )
    }

    #[test]
    fn copyleft_crates_are_reported_with_their_path() {
        let graph = Graph {
            root: key("lighter-cli"),
            nodes: BTreeMap::from([
                node("lighter-cli", Some("MIT OR Apache-2.0"), true, &["codec", "build-helper"]),
                node("codec", Some("MIT"), true, &["imagequant"]),
                node("imagequant", Some("GPL-3.0-or-later"), true, &[]),
                node("build-helper", Some("LGPL-2.1-only OR MIT"), false, &["anon"]),
                node("anon", None, false, &[]),
            ]),
        };
        let metadata = Metadata { packages: BTreeMap::new() };
        let target = Target::new("x86_64-pc-windows-msvc").unwrap();
        let cli = executables::EXECUTABLES[0];
        let found = check(&cli, &target, &graph, &metadata).unwrap();
        let reasons: Vec<_> = found.iter().map(|v| v.reason.as_str()).collect();
        assert_eq!(
            reasons,
            [
                "anon 1.0.0 has no SPDX licence expression to check (build-time only)",
                "imagequant 1.0.0 is GPL-3.0-or-later"
            ]
        );
        assert_eq!(found[1].path, "lighter-cli → codec → imagequant");
        // The GPL worker may hold GPL-3.0 code, but still needs judgeable licences.
        let gpl_worker = executables::EXECUTABLES.iter().find(|e| !e.permissive).unwrap();
        let found = check(gpl_worker, &target, &graph, &metadata).unwrap();
        let reasons: Vec<_> = found.iter().map(|v| v.reason.as_str()).collect();
        assert_eq!(reasons, ["anon 1.0.0 has no SPDX licence expression to check (build-time only)"]);
    }

    #[test]
    fn the_gpl_worker_refuses_gpl2_only_code() {
        let graph = Graph {
            root: key("lighter-worker-gpl"),
            nodes: BTreeMap::from([
                node("lighter-worker-gpl", Some("GPL-3.0-or-later"), true, &["imagequant", "old", "dual"]),
                node("imagequant", Some("GPL-3.0-or-later"), true, &[]),
                node("old", Some("GPL-2.0-only"), true, &[]),
                node("dual", Some("BSD-3-Clause OR GPL-2.0-only"), true, &[]),
            ]),
        };
        let metadata = Metadata { packages: BTreeMap::new() };
        let target = Target::new("x86_64-unknown-linux-gnu").unwrap();
        let gpl_worker = executables::EXECUTABLES.iter().find(|e| !e.permissive).unwrap();
        let found = check(gpl_worker, &target, &graph, &metadata).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].reason.starts_with("old 1.0.0 is GPL-2.0-only, which cannot be combined"),
            "{}",
            found[0].reason
        );
        assert_eq!(found[0].path, "lighter-worker-gpl → old");
    }
}
