//! Smoke-test the release archive through the local container engine without pulling any image.
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};

use super::tags;
use crate::package::OCI_IMAGE;
use crate::package_linux::container::Engine;
use crate::verify::{self, Report, Request, Step, StepLog};
use crate::workspace::output;

fn installed(engine: &str, tag: &str) -> Result<bool> {
    let id = output(Command::new(engine).args(["image", "ls", "--quiet", tag]))?;
    Ok(!id.trim().is_empty())
}

pub fn run(request: &Request<'_>, report: &mut Report) -> Result<()> {
    let engine = Engine::detect()?;
    let engine = engine.name();
    let names = tags(request.version);
    report.step(Step::V0, |log| {
        for tag in &names {
            ensure!(!installed(engine, tag)?, "refusing to replace an existing image {tag}; verify on a clean runner");
        }
        log.detail(format!("{} has none of the release tags", engine));
        Ok(())
    })?;
    let check = (|| -> Result<()> {
        report.step(Step::V1, |log| {
            log.detail(output(Command::new(engine).args(["load", "--input"]).arg(&request.file))?);
            for name in &names {
                ensure!(installed(engine, name)?, "image {name} did not load");
            }
            Ok(())
        })?;
        report.step(Step::V2, |log| offline(request, engine, log))?;
        report.step(Step::V3, |log| {
            let name = format!("lighter-auth-test-{}", std::process::id());
            let result = Command::new("timeout")
                .args([
                    "-k",
                    "5",
                    "60",
                    engine,
                    "run",
                    "--rm",
                    "--name",
                    &name,
                    "--pull=never",
                    "--network",
                    "none",
                    &names[0],
                ])
                .stdin(Stdio::null())
                .output()
                .context("running the container's default command")?;
            if matches!(result.status.code(), Some(124 | 137)) {
                let _ = Command::new(engine).args(["rm", "--force", &name]).output();
            }
            let stderr = String::from_utf8_lossy(&result.stderr);
            ensure!(
                !result.status.success() && stderr.contains("--auth-token"),
                "serve must refuse a non-loopback bind without authentication: {stderr}"
            );
            log.detail("serve refused a non-loopback bind without an access token");
            Ok(())
        })?;
        report.skip(Step::V4, "container images are immutable and have no in-place upgrade");
        Ok(())
    })();
    let cleanup = report.step(Step::V5, |log| {
        for name in &names {
            if installed(engine, name)? {
                log.detail(output(Command::new(engine).args(["image", "rm", name]))?);
            }
        }
        Ok(())
    });
    let leftovers = report.step(Step::V6, |_| {
        for name in &names {
            ensure!(!installed(engine, name)?, "image {name} still present");
        }
        Ok(())
    });
    check?;
    cleanup?;
    leftovers
}

fn offline(request: &Request<'_>, engine: &str, log: &mut StepLog) -> Result<()> {
    let tag = format!("{OCI_IMAGE}:{}", request.version);
    let run = || {
        let mut command = Command::new(engine);
        command.args(["run", "--rm", "--pull=never", "--network", "none"]);
        command
    };
    let version = output(run().args([&tag, "--version"]))?;
    verify::check_version(&version, &request.version)?;
    log.detail(version.trim());
    let help = output(run().args([&tag, "--help"]))?;
    ensure!(help.contains("--svg.precision"), "CLI help is missing the bundled SVG codec");
    let host_help = output(run().args(["--entrypoint", "/opt/lighter/lighter-app", &tag, "--help"]))?;
    ensure!(host_help.contains("lighter-app"), "the bundled host did not print help");
    log.detail("CLI and bundled host both print help without a display");
    let uid = output(Command::new("id").arg("-u"))?;
    let gid = output(Command::new("id").arg("-g"))?;
    let user = format!("{}:{}", uid.trim(), gid.trim());
    // The podman-docker shim also reports "podman version" here. Rootless Podman
    // otherwise maps the requested numeric uid into the host's subordinate uid range.
    let keep_id = uid.trim() != "0" && output(Command::new(engine).arg("--version"))?.contains("podman");
    let work = request.scratch.join("fixtures");
    let mount = format!("{}:/data", work.display());
    let with_data = || {
        let mut command = run();
        if keep_id {
            command.arg("--userns=keep-id");
        }
        command.args(["--user", &user, "-v", &mount]);
        command
    };
    let results = verify::convert_fixtures(&request.fixtures, &work, |paths| {
        let out = with_data()
            .args(["--env", "LIGHTER_LOG=lighter_core::sandbox=debug", &tag, "--json", "--fail-on-error", "--"])
            .args(paths.iter().map(|p| p.file_name().unwrap_or_default()))
            .stdin(Stdio::null())
            .output()?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        ensure!(
            out.status.success(),
            "container conversion failed: {stderr}\n{}",
            String::from_utf8_lossy(&out.stdout)
        );
        let mut workers = 0;
        for line in stderr.lines().filter(|l| l.contains("worker ready")) {
            log.detail(line);
            workers += 1;
        }
        ensure!(workers != 0, "no sandboxed worker reported readiness: {stderr}");
        Ok(String::from_utf8(out.stdout)?)
    })?;
    for result in results {
        log.detail(result);
    }
    // This codec crosses the anonymous pipes to the bundled host. The four native
    // fixtures above can all succeed even when the host cannot start headlessly.
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32">{}<circle cx="16" cy="16" r="8"/></svg>"#,
        "<!-- omit -->".repeat(100)
    );
    std::fs::write(work.join("shape.svg"), &svg)?;
    output(with_data().args([&tag, "--json", "--fail-on-error", "--", "shape.svg"]))?;
    let optimized = std::fs::read_to_string(work.join("shape.lighter.svg")).context("reading the optimized SVG")?;
    ensure!(
        optimized.len() < svg.len() && optimized.contains("<svg") && optimized.contains("</svg>"),
        "the bundled host did not return a smaller SVG"
    );
    log.detail(format!("headless SVG conversion: {} bytes to {}", svg.len(), optimized.len()));
    Ok(())
}
