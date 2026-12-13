//! Containers for `verify-install`, through the Docker or Podman
//! command line. Files go in and out as tar streams (`cp -`), never through bind mounts, so the
//! same code works with a remote engine, rootless Podman and Docker Desktop alike, and a
//! container sees nothing of the machine it runs on.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};

use crate::package::archive::{self, Entry};

/// The container engine's command line program.
#[derive(Debug, Clone)]
pub struct Engine {
    program: String,
}

/// What a command in a container printed, and how it ended.
#[derive(Debug, Clone)]
pub struct Output {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }

    /// The last lines of both streams, for an error message.
    pub fn tail(&self) -> String {
        let text = format!("{}\n{}", self.stdout.trim_end(), self.stderr.trim_end());
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        lines[lines.len().saturating_sub(12)..].join("\n")
    }
}

impl Engine {
    /// `LIGHTER_CONTAINER_ENGINE` when set, else Docker when its daemon answers, else Podman.
    pub fn detect() -> Result<Engine> {
        if let Some(program) = std::env::var("LIGHTER_CONTAINER_ENGINE").ok().filter(|p| !p.trim().is_empty()) {
            let engine = Engine { program: program.trim().to_owned() };
            ensure!(engine.answers(), "LIGHTER_CONTAINER_ENGINE={} does not answer `{0} info`", engine.program);
            return Ok(engine);
        }
        for program in ["docker", "podman"] {
            let engine = Engine { program: program.to_owned() };
            if engine.answers() {
                return Ok(engine);
            }
        }
        bail!(
            "verify-install runs the Linux packages in containers: install Docker or Podman (or set \
             LIGHTER_CONTAINER_ENGINE to another docker-compatible command)"
        )
    }

    fn answers(&self) -> bool {
        Command::new(&self.program)
            .arg("info")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    pub fn name(&self) -> &str {
        &self.program
    }

    fn command(&self) -> Command {
        Command::new(&self.program)
    }

    /// Starts a container of `image` for `platform` (`linux/amd64`), idle until removed. Without
    /// `network` it has no network at all.
    pub fn start(&self, image: &str, platform: &str, network: bool) -> Result<Container<'_>> {
        let mut command = self.command();
        command.args(["run", "--detach", "--init", "--platform", platform, "--entrypoint", "sleep"]);
        if !network {
            command.args(["--network", "none"]);
        }
        command.args(["--label", "io.github.lighter_app.verify=1", image, "infinity"]);
        let out = command.stdin(Stdio::null()).output().with_context(|| format!("starting {}", self.program))?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !out.status.success() {
            if stderr.contains("exec format error") {
                bail!(
                    "{image} for {platform} cannot run on this machine (no binfmt emulation); run on a {platform} \
                     machine or register qemu-user-static"
                );
            }
            bail!("starting {image} ({platform}): {}", stderr.trim());
        }
        let id = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        ensure!(!id.is_empty(), "{} run printed no container id", self.program);
        let container = Container { engine: self, id, image: image.to_owned() };
        let arch = container.sh("uname -m")?;
        let want = if platform.ends_with("arm64") { "aarch64" } else { "x86_64" };
        ensure!(arch.trim() == want, "{image} for {platform} runs as {}, not {want}", arch.trim());
        Ok(container)
    }
}

/// A running container, removed when dropped.
#[derive(Debug)]
pub struct Container<'a> {
    engine: &'a Engine,
    id: String,
    pub image: String,
}

/// Who a command runs as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum As {
    Root,
    /// uid and gid 1000, `HOME` = [`HOME`].
    User,
}

/// The unprivileged user's home in every verification container.
pub const HOME: &str = "/home/lighter-verify";
/// The uid and gid of that user.
pub const USER_ID: &str = "1000:1000";

impl Container<'_> {
    /// Runs `script` with `sh -c`, returning whatever happened.
    pub fn run(&self, who: As, env: &[(&str, &str)], script: &str) -> Result<Output> {
        let mut command = self.engine.command();
        command.arg("exec");
        if who == As::User {
            command.args(["--user", USER_ID, "--env", &format!("HOME={HOME}"), "--workdir", HOME]);
        }
        command.args(["--env", "LC_ALL=C.UTF-8", "--env", "DEBIAN_FRONTEND=noninteractive"]);
        for (key, value) in env {
            command.args(["--env", &format!("{key}={value}")]);
        }
        command.args([&self.id, "sh", "-c", script]);
        let out = command
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("running a command in {} ({})", self.image, self.engine.program))?;
        Ok(Output {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    /// Runs `script` as root and returns its standard output; any failure is an error.
    pub fn sh(&self, script: &str) -> Result<String> {
        self.checked(As::Root, &[], script)
    }

    /// Runs `script` and returns its standard output; any failure is an error naming the
    /// command and its last output lines.
    pub fn checked(&self, who: As, env: &[(&str, &str)], script: &str) -> Result<String> {
        let out = self.run(who, env, script)?;
        ensure!(out.success(), "`{script}` failed (exit {}):\n{}", code_text(out.code), out.tail());
        Ok(out.stdout)
    }

    /// Copies `entries` into the folder `dir` (created if needed), owned by root or by the
    /// verification user.
    pub fn put(&self, dir: &str, entries: Vec<Entry>, owner: As) -> Result<()> {
        self.sh(&format!("mkdir -p '{dir}'"))?;
        let mut child = self
            .engine
            .command()
            .args(["cp", "-", &format!("{}:{dir}", self.id)])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("starting {} cp", self.engine.program))?;
        // Stream directly to the engine. Each GUI package can be several hundred MiB.
        let sent = archive::write_tar(child.stdin.take().context("cp has no stdin")?, entries, 0).map(drop);
        let out = child.wait_with_output()?;
        ensure!(out.status.success(), "copying into {}: {}", self.image, String::from_utf8_lossy(&out.stderr).trim());
        sent?;
        if owner == As::User {
            self.sh(&format!("chown -R {USER_ID} '{dir}'"))?;
        }
        Ok(())
    }

    /// Copies the file or folder `path` out of the container into `into` (as `into/<name>`).
    pub fn get(&self, path: &str, into: &Path) -> Result<()> {
        let out = self
            .engine
            .command()
            .args(["cp", &format!("{}:{path}", self.id), "-"])
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("starting {} cp", self.engine.program))?;
        ensure!(
            out.status.success(),
            "copying {path} out of {}: {}",
            self.image,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        std::fs::create_dir_all(into).with_context(|| format!("creating {}", into.display()))?;
        let mut tar = tar::Archive::new(out.stdout.as_slice());
        for entry in tar.entries()? {
            let mut entry = entry?;
            let relative = entry.path()?.into_owned();
            ensure!(
                relative.components().all(|c| matches!(c, std::path::Component::Normal(_))),
                "{} sent the path {}",
                self.image,
                relative.display()
            );
            let dest = into.join(&relative);
            match entry.header().entry_type() {
                tar::EntryType::Directory => std::fs::create_dir_all(&dest)?,
                tar::EntryType::Regular => {
                    if let Some(parent) = dest.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    let mut bytes = Vec::new();
                    entry.read_to_end(&mut bytes)?;
                    std::fs::write(&dest, bytes).with_context(|| format!("writing {}", dest.display()))?;
                }
                // Links and devices are not needed outside the container.
                _ => {}
            }
        }
        Ok(())
    }

    /// The paths that differ from the image, as `A /path`, `C /path` and `D /path`.
    pub fn diff(&self) -> Result<BTreeSet<String>> {
        let out = self
            .engine
            .command()
            .args(["diff", &self.id])
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("starting {} diff", self.engine.program))?;
        ensure!(out.status.success(), "{} diff: {}", self.engine.program, String::from_utf8_lossy(&out.stderr).trim());
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect())
    }

    /// Whether a command is on the container's `PATH`.
    pub fn has(&self, program: &str) -> Result<bool> {
        Ok(self.run(As::Root, &[], &format!("command -v {program} >/dev/null 2>&1"))?.success())
    }
}

impl Drop for Container<'_> {
    fn drop(&mut self) {
        let _ = self
            .engine
            .command()
            .args(["rm", "--force", "--volumes", &self.id])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

pub fn code_text(code: Option<i32>) -> String {
    code.map_or_else(|| "killed".to_owned(), |c| c.to_string())
}

/// Quotes `text` for `sh`.
pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quoting_survives_quotes() {
        assert_eq!(quote("a b"), "'a b'");
        assert_eq!(quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn output_tails_keep_the_last_lines() {
        let out =
            Output { code: Some(1), stdout: (1..=20).map(|i| format!("{i}\n")).collect(), stderr: "boom\n".into() };
        let tail = out.tail();
        assert!(tail.ends_with("boom") && tail.starts_with("10\n"), "{tail}");
        assert!(!out.success());
    }
}
