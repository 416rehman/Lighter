//! `verify-install` for the DMG (M1) and the CLI tarball (M2), on a macOS
//! runner with passwordless sudo (GitHub's macOS images have it).
//!
//! The programs under test run as `lightertest`, a standard user created for the run, whose
//! TCP and UDP traffic a `pf` rule drops; the runner's own connections are untouched.
//! The run proves the rule works before relying on it. The DMG is
//! installed the documented way (`ditto` into `/Applications`, quarantine set and removed)
//! and removed with its `uninstall.sh`; the tarball is downloaded with `/usr/bin/curl`, extracted
//! to `~/lighter` and removed with `lighter shell uninstall` and `rm`, all as `lightertest`.
//!
//! Everything the run adds is removed again, also when a step fails: the test user and its
//! home, the pf rule and the reference that enabled pf, an installed bundle, the CLI link and
//! the Quick Action.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use super::signature::{self, ENTITLED};
use crate::package::{Artifact, MACOS_BUNDLE_ID};
use crate::verify::{Fixture, Format, Report, Request, Step, StepLog, check_conversion, check_version};
use crate::workspace::describe;

/// The standard user the programs run as.
const USER: &str = "lightertest";
const APP: &str = "/Applications/Lighter.app";
/// What the app's "Install Command Line Tool…" creates.
const CLI_LINK: &str = "/usr/local/bin/lighter";
/// What `lighter shell install` writes, relative to a home folder.
const WORKFLOW: &str = "Library/Services/Make Lighter.workflow";
/// A sub-anchor of the `com.apple/*` anchor that macOS's /etc/pf.conf evaluates.
const ANCHOR: &str = "com.apple/lighter-verify";
const LSREGISTER: &str =
    "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";
/// The user data uninstalling keeps on purpose.
const KEPT: [&str; 2] = ["Library/Application Support/Lighter", "Library/Caches/Lighter"];
/// The longest any one command may take (a conversion batch, building the plugin).
const TIMEOUT: Duration = Duration::from_secs(900);
/// How long a context-menu batch may take to leave its result.
const ENTRY_WAIT: Duration = Duration::from_secs(120);

pub fn run(request: &Request<'_>, report: &mut Report) -> Result<()> {
    preflight(request)?;
    let plugin = build_plugin(request)?;
    let mut env = Env::create()?;
    match request.artifact {
        Artifact::Dmg => dmg(request, report, &mut env, &plugin),
        Artifact::MacOsTarball => tarball(request, report, &mut env, &plugin),
        other => bail!("{} is not a macOS package", other.file_name(&request.version)),
    }
}

// ---------------------------------------------------------------------------------------------
// Commands

/// Runs `command` to completion, with its output captured. A command that outlives
/// [`TIMEOUT`] is killed, with every process of the test user.
fn capture(command: &mut Command) -> Result<Output> {
    let what = describe(command);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {what}"))?;
    let pipe = |mut reader: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut out = Vec::new();
            let _ = reader.read_to_end(&mut out);
            out
        })
    };
    let stdout = pipe(Box::new(child.stdout.take().context("stdout")?));
    let stderr = pipe(Box::new(child.stderr.take().context("stderr")?));
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > TIMEOUT {
            let _ = child.kill();
            let _ = Command::new("sudo").args(["-n", "pkill", "-KILL", "-u", USER]).status();
            let _ = child.wait();
            bail!("{what} did not finish within {} minutes", TIMEOUT.as_secs() / 60);
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    Ok(Output { status, stdout: stdout.join().unwrap_or_default(), stderr: stderr.join().unwrap_or_default() })
}

/// [`capture`], failing (with its error output) unless it exits 0; returns standard output.
fn checked(command: &mut Command) -> Result<String> {
    let out = capture(command)?;
    if !out.status.success() {
        bail!(
            "{} failed ({}): {}{}",
            describe(command),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim(),
            String::from_utf8_lossy(&out.stdout).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn sudo(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new("sudo");
    command.arg("-n").arg(program);
    command
}

fn runner_home() -> Result<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from).filter(|h| h.is_absolute()).context("HOME is not set")
}

fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

// ---------------------------------------------------------------------------------------------
// The environment: test user, network block, shared folder

#[derive(Debug, Default)]
struct Env {
    home: PathBuf,
    /// World-readable files the runner hands to the test user.
    shared: PathBuf,
    user: bool,
    pf_token: Option<String>,
    anchor: bool,
    /// Installed outside the test user's home; removed on drop if still there.
    installed: Vec<PathBuf>,
    notes: Vec<String>,
}

impl Env {
    fn create() -> Result<Env> {
        let mut env = Env::default();
        env.home = Path::new("/Users").join(USER);
        env.shared = Path::new("/private/tmp").join(format!("lighter-verify-{}", std::process::id()));
        std::fs::create_dir_all(&env.shared).with_context(|| format!("creating {}", env.shared.display()))?;
        checked(Command::new("chmod").arg("755").arg(&env.shared))?;
        env.create_user()?;
        env.block_network()?;
        Ok(env)
    }

    fn create_user(&mut self) -> Result<()> {
        let listing = checked(Command::new("dscl").args([".", "-list", "/Users", "UniqueID"]))?;
        let uid = free_uid(&listing);
        let record = format!("/Users/{USER}");
        checked(sudo("dscl").args([".", "-create", &record]))?;
        self.user = true;
        let home = self.home.to_string_lossy().into_owned();
        for (key, value) in [
            ("UserShell", "/bin/zsh"),
            ("RealName", "Lighter verify-install"),
            ("UniqueID", &uid.to_string()),
            ("PrimaryGroupID", "20"),
            ("NFSHomeDirectory", &home),
            // No password: nobody can log in; the runner switches to it with sudo.
            ("Password", "*"),
        ] {
            checked(sudo("dscl").args([".", "-create", &record, key, value]))?;
        }
        checked(sudo("createhomedir").args(["-c", "-u", USER]))?;
        ensure!(self.home.is_dir(), "createhomedir did not create {}", self.home.display());
        checked(sudo("chmod").arg("755").arg(&self.home))?;
        self.notes.push(format!("standard user {USER} (uid {uid}) with home {}", self.home.display()));
        Ok(())
    }

    fn block_network(&mut self) -> Result<()> {
        let rules = self.shared.join("pf.conf");
        std::fs::write(
            &rules,
            format!(
                "pass out quick on lo0 all\nblock drop out quick proto {{ tcp udp }} from any to any user {USER}\n"
            ),
        )?;
        let enabled = capture(sudo("pfctl").arg("-E"))?;
        let text = format!("{}{}", String::from_utf8_lossy(&enabled.stdout), String::from_utf8_lossy(&enabled.stderr));
        self.pf_token = Some(pf_token(&text).with_context(|| format!("pfctl -E printed no token: {}", text.trim()))?);
        let anchors = checked(sudo("pfctl").args(["-s", "Anchors"]))?;
        if !anchors.lines().any(|line| line.trim() == "com.apple") {
            checked(sudo("pfctl").args(["-f", "/etc/pf.conf"]))?;
            self.notes.push("loaded /etc/pf.conf, which declares the com.apple anchors".into());
        }
        checked(sudo("pfctl").args(["-a", ANCHOR, "-f"]).arg(&rules))?;
        self.anchor = true;
        let probe =
            capture(self.user("/usr/bin/curl").args(["-sS", "-m", "10", "-o", "/dev/null", "https://github.com"]))?;
        ensure!(
            !probe.status.success(),
            "the pf rule in {ANCHOR} did not stop {USER} from reaching github.com, so V2 would not run offline"
        );
        self.notes.push(format!("pf drops {USER}'s TCP and UDP traffic: curl https://github.com failed as {USER}"));
        Ok(())
    }

    /// `program` as the test user, in its home.
    fn user(&self, program: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new("sudo");
        command.args(["-n", "-u", USER, "-H", "--"]).arg(program).current_dir(&self.home);
        command
    }

    /// Copies `files` into `dir` (created) as the test user, so it owns them.
    fn give(&self, files: &[PathBuf], dir: &Path) -> Result<Vec<PathBuf>> {
        checked(self.user("/bin/mkdir").arg("-p").arg(dir))?;
        let mut out = Vec::new();
        for file in files {
            let to = dir.join(file.file_name().context("a file without a name")?);
            checked(self.user("/bin/cp").arg(file).arg(&to))?;
            out.push(to);
        }
        Ok(out)
    }

    /// Lets the runner read what the test user wrote below `dir`.
    fn share(&self, dir: &Path) -> Result<()> {
        checked(self.user("/bin/chmod").args(["-R", "a+rX"]).arg(dir)).map(drop)
    }

    /// Copies a file into the shared folder, readable by the test user.
    fn stage(&self, file: &Path, name: &str) -> Result<PathBuf> {
        let to = self.shared.join(name);
        std::fs::copy(file, &to).with_context(|| format!("copying {}", file.display()))?;
        checked(Command::new("chmod").arg("644").arg(&to))?;
        Ok(to)
    }

    /// Every path below the test user's home, relative to it.
    fn home_tree(&self) -> Result<BTreeSet<String>> {
        let listing = checked(sudo("find").arg(&self.home).arg("-mindepth").arg("1"))?;
        let prefix = format!("{}/", self.home.display());
        Ok(listing.lines().filter_map(|l| l.strip_prefix(&prefix)).map(str::to_owned).collect())
    }

    fn user_has(&self, rel: &str) -> bool {
        capture(sudo("test").arg("-e").arg(self.home.join(rel))).is_ok_and(|o| o.status.success())
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        for path in self.installed.iter().rev() {
            if !exists(path) {
                continue;
            }
            if path == Path::new(APP) {
                let _ = capture(Command::new(LSREGISTER).arg("-u").arg(path));
            }
            let _ = capture(sudo("rm").arg("-rf").arg(path));
        }
        if self.anchor {
            let _ = capture(sudo("pfctl").args(["-a", ANCHOR, "-F", "all"]));
        }
        if let Some(token) = &self.pf_token {
            let _ = capture(sudo("pfctl").args(["-X", token]));
        }
        if self.user {
            let _ = capture(sudo("pkill").args(["-KILL", "-u", USER]));
            let _ = capture(sudo("dscl").args([".", "-delete", &format!("/Users/{USER}")]));
            let _ = capture(sudo("rm").arg("-rf").arg(&self.home));
        }
        let _ = capture(sudo("rm").arg("-rf").arg(&self.shared));
    }
}

/// The token `pfctl -E` prints (`Token : 1234…`), which `pfctl -X` releases.
fn pf_token(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let value = line.trim().strip_prefix("Token")?.trim_start().strip_prefix(':')?.trim();
        (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())).then(|| value.to_owned())
    })
}

/// The first user id from 600 up that `dscl . -list /Users UniqueID` does not list.
fn free_uid(listing: &str) -> u32 {
    let used: BTreeSet<u32> =
        listing.lines().filter_map(|l| l.split_whitespace().last()).filter_map(|n| n.parse().ok()).collect();
    (600..).find(|uid| !used.contains(uid)).unwrap_or(600)
}

fn preflight(request: &Request<'_>) -> Result<()> {
    checked(Command::new("sudo").args(["-n", "true"])).context(
        "verify-install for macOS packages needs passwordless sudo (as on GitHub's macOS runners): it creates a \
         standard test user and a pf rule",
    )?;
    let taken = capture(Command::new("dscl").args([".", "-read", &format!("/Users/{USER}")]))?.status.success();
    ensure!(
        !taken && !Path::new("/Users").join(USER).exists(),
        "the user {USER} or /Users/{USER} exists already; remove it (`sudo dscl . -delete /Users/{USER}`, `sudo rm -rf \
         /Users/{USER}`) or run on a fresh runner"
    );
    if request.artifact == Artifact::Dmg {
        let workflow = runner_home()?.join(WORKFLOW);
        for path in [Path::new(APP), Path::new(CLI_LINK), &workflow] {
            ensure!(
                !exists(path),
                "{} exists; verify-install installs Lighter on a Mac without it, so V6 can tell what the package left",
                path.display()
            );
        }
    }
    Ok(())
}

/// The example plugin (`plugins/example-jsonl-minify`), built for V2's Wasm conversion. Its
/// `rust-toolchain.toml` picks the toolchain, so the outer cargo's settings are dropped.
fn build_plugin(request: &Request<'_>) -> Result<PathBuf> {
    let source = request.workspace.root.join("plugins/example-jsonl-minify");
    let target = request.scratch.join("plugin-target");
    let tool = |program: &str| {
        let mut command = Command::new(program);
        command.current_dir(&source);
        for var in [
            "RUSTUP_TOOLCHAIN",
            "CARGO_TARGET_DIR",
            "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
            "CARGO_BUILD_TARGET",
            "RUSTC",
            "RUSTC_WRAPPER",
        ] {
            command.env_remove(var);
        }
        command
    };
    checked(tool("rustup").args(["target", "add", "wasm32-wasip2"]))?;
    checked(
        tool("cargo")
            .args(["build", "--release", "--locked", "--quiet", "--target", "wasm32-wasip2"])
            .env("CARGO_TARGET_DIR", &target),
    )?;
    let wasm = target.join("wasm32-wasip2/release/example_jsonl_minify.wasm");
    ensure!(wasm.is_file(), "building the example plugin wrote no {}", wasm.display());
    Ok(wasm)
}

// ---------------------------------------------------------------------------------------------
// DMG (M1)

/// A mounted disk image, detached on drop.
struct Mount(PathBuf);

impl Mount {
    fn attach(image: &Path, point: &Path) -> Result<Mount> {
        std::fs::create_dir_all(point)?;
        checked(
            Command::new("hdiutil")
                .args(["attach", "-nobrowse", "-readonly", "-noautoopen", "-mountpoint"])
                .arg(point)
                .arg(image),
        )?;
        Ok(Mount(point.to_path_buf()))
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        let _ = capture(Command::new("hdiutil").arg("detach").arg(&self.0).arg("-quiet"));
    }
}

/// Copies the `Lighter.app` of `image` to /Applications, replacing what is there, the way a
/// drag from the disk image does.
fn install_from(image: &Path, scratch: &Path, env: &mut Env) -> Result<()> {
    let mount = Mount::attach(image, &scratch.join("mount"))?;
    let app = mount.0.join("Lighter.app");
    ensure!(app.is_dir(), "{} holds no Lighter.app", image.display());
    if exists(Path::new(APP)) {
        checked(Command::new("rm").args(["-rf", APP]))?;
    }
    if !env.installed.iter().any(|p| p == Path::new(APP)) {
        env.installed.push(PathBuf::from(APP));
    }
    checked(Command::new("ditto").arg(&app).arg(APP))?;
    Ok(())
}

fn bundle_version() -> Result<String> {
    let plist = plist::Value::from_file(Path::new(APP).join("Contents/Info.plist"))?;
    plist
        .as_dictionary()
        .and_then(|d| d.get("CFBundleShortVersionString"))
        .and_then(plist::Value::as_string)
        .map(str::to_owned)
        .context("Info.plist has no CFBundleShortVersionString")
}

fn dmg(request: &Request<'_>, report: &mut Report, env: &mut Env, plugin: &Path) -> Result<()> {
    let runner_workflow = runner_home()?.join(WORKFLOW);
    let before = report.step(Step::V0, |log| {
        for note in &env.notes {
            log.detail(note.clone());
        }
        let tree = env.home_tree()?;
        log.detail(format!("{} paths in {}", tree.len(), env.home.display()));
        let dump = checked(Command::new(LSREGISTER).arg("-dump"))?;
        ensure!(!registered(&dump, APP), "Launch Services already lists {APP}");
        for path in [Path::new(APP), Path::new(CLI_LINK), &runner_workflow] {
            log.detail(format!("{}: absent", path.display()));
        }
        Ok(tree)
    })?;

    report.step(Step::V1, |log| {
        let mount = Mount::attach(&request.file, &request.scratch.join("mount"))?;
        let link = std::fs::read_link(mount.0.join("Applications")).context("the image has no Applications link")?;
        ensure!(link == Path::new("/Applications"), "the image's Applications link points to {}", link.display());
        drop(mount);
        install_from(&request.file, request.scratch, env)?;
        log.detail(format!("ditto Lighter.app from the image to {APP}"));
        let mark =
            format!("0083;{:x};Safari;", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs());
        checked(Command::new("find").arg(APP).args([
            "-exec",
            "xattr",
            "-w",
            "com.apple.quarantine",
            &mark,
            "{}",
            "+",
        ]))?;
        let assessment = capture(Command::new("spctl").args(["-a", "-t", "exec", "-vv", APP]))?;
        let verdict = String::from_utf8_lossy(&assessment.stderr).trim().replace('\n', " ");
        ensure!(
            !assessment.status.success(),
            "Gatekeeper accepted the ad-hoc signed app ({verdict}); is assessment disabled on this runner (`spctl \
             --status`)?"
        );
        log.detail(format!("spctl rejects the quarantined app, as expected: {verdict}"));
        checked(Command::new("xattr").args(["-dr", "com.apple.quarantine", APP]))?;
        log.detail("xattr -dr com.apple.quarantine (the Terminal path of §4.2.4)");
        checked(Command::new("codesign").args(["--verify", "--deep", "--strict", "--verbose=2", APP]))?;
        log.detail("codesign --verify --deep --strict: valid");
        for line in check_signatures(Path::new(APP))? {
            log.detail(line);
        }
        Ok(())
    })?;

    let lighter = Path::new(APP).join("Contents/MacOS/lighter");
    report.step(Step::V2, |log| run_offline(request, env, &lighter, plugin, log))?;

    report.step(Step::V3, |log| {
        checked(Command::new(LSREGISTER).args(["-f", APP]))?;
        let dump = checked(Command::new(LSREGISTER).arg("-dump"))?;
        ensure!(registered(&dump, APP), "lsregister -dump does not list {APP} as {MACOS_BUNDLE_ID}");
        ensure!(
            dump.contains("makeLighter") || dump.contains("Make Lighter"),
            "lsregister -dump lists {MACOS_BUNDLE_ID} without its NSServices entry (Make Lighter)"
        );
        log.detail(format!("lsregister -dump lists {MACOS_BUNDLE_ID} at {APP} with its Make Lighter service"));

        // The Quick Action for the runner, whose files uninstall.sh removes in V5.
        env.installed.push(runner_workflow.clone());
        checked(Command::new(&lighter).args(["shell", "install"]))?;
        let status = checked(Command::new(&lighter).args(["shell", "status"]))?;
        ensure!(
            status.contains("installed (") && status.contains("Lighter.app declares Make Lighter"),
            "lighter shell status: {}",
            status.trim()
        );
        log.detail(format!("lighter shell status: {}", status.trim().replace('\n', "; ")));
        let command = workflow_command(&std::fs::read(runner_workflow.join("Contents/document.wflow"))?)?;
        ensure!(command.contains(&lighter.to_string_lossy().into_owned()), "the Quick Action runs {command}");
        let work = request.scratch.join("entry");
        let fixture = png_fixture(request)?;
        let copies = request.fixtures.copy_to(&work)?;
        let input = copies.iter().find(|p| p.file_name() == Some(OsStr::new(&fixture.name))).context("PNG copy")?;
        checked(Command::new("/bin/sh").arg("-c").arg(&command).arg("sh").arg(input))?;
        log.detail(format!("Quick Action command: {}", wait_for_result(&work, fixture, || Ok(()))?));

        // What the app's "Install Command Line Tool…" creates: a link that resolves to the bundle.
        checked(sudo("mkdir").args(["-p", "/usr/local/bin"]))?;
        env.installed.push(PathBuf::from(CLI_LINK));
        checked(sudo("ln").arg("-s").arg(&lighter).arg(CLI_LINK))?;
        let through_link = request.scratch.join("link");
        let copies = request.fixtures.copy_to(&through_link)?;
        let pdf = request.fixtures.files.iter().position(|f| f.format == Format::Pdf).context("a PDF fixture")?;
        let stdout = checked(Command::new(CLI_LINK).args(["--json", "--fail-on-error"]).arg(&copies[pdf]))?;
        let record = file_record(&stdout)?;
        ensure!(record["status"] == "done", "{CLI_LINK} on {}: {record}", request.fixtures.files[pdf].name);
        log.detail(format!("{CLI_LINK} -> {}: converts a PDF through the bundled qpdf", lighter.display()));
        Ok(())
    })?;

    match &request.previous {
        None => report.skip(Step::V4, "no --previous"),
        Some((previous, old)) => report.step(Step::V4, |log| {
            install_from(previous, request.scratch, env)?;
            ensure!(bundle_version()? == old.to_string(), "{APP} is not {old} after installing {}", previous.display());
            install_from(&request.file, request.scratch, env)?;
            let now = bundle_version()?;
            ensure!(now == request.version.to_string(), "{APP} is {now} after the upgrade");
            check_version(&checked(Command::new(&lighter).arg("--version"))?, &request.version)?;
            log.detail(format!("{old} replaced by {now}; one {APP}"));
            Ok(())
        })?,
    }

    report.step(Step::V5, |log| {
        let out = checked(Command::new("/bin/sh").arg(Path::new(APP).join("Contents/Resources/uninstall.sh")))?;
        for line in out.lines().filter(|l| !l.trim().is_empty()) {
            log.detail(format!("uninstall.sh: {line}"));
        }
        for path in [Path::new(APP), Path::new(CLI_LINK), &runner_workflow] {
            ensure!(!exists(path), "uninstall.sh left {}", path.display());
        }
        Ok(())
    })?;

    report.step(Step::V6, |log| {
        let dump = checked(Command::new(LSREGISTER).arg("-dump"))?;
        ensure!(!registered(&dump, APP), "Launch Services still lists {APP}");
        log.detail(format!("Launch Services no longer lists {APP}"));
        check_leftovers(env, &before, log)
    })
}

/// Whether `lsregister -dump` holds a bundle record for `path` with Lighter's identifier.
fn registered(dump: &str, path: &str) -> bool {
    dump.split("\n----").any(|record| {
        record.lines().any(|l| l.trim_start().starts_with("path:") && l.contains(path))
            && record.contains(MACOS_BUNDLE_ID)
    })
}

// ---------------------------------------------------------------------------------------------
// CLI tarball (M2)

fn tarball(request: &Request<'_>, report: &mut Report, env: &mut Env, plugin: &Path) -> Result<()> {
    let folder = env.home.join("lighter");
    let lighter = folder.join("lighter");
    let before = report.step(Step::V0, |log| {
        for note in &env.notes {
            log.detail(note.clone());
        }
        let tree = env.home_tree()?;
        log.detail(format!("{} paths in {}", tree.len(), env.home.display()));
        ensure!(!env.user_has(WORKFLOW), "{USER} has a Quick Action already");
        Ok(tree)
    })?;

    report.step(Step::V1, |log| {
        let name = request.artifact.file_name(&request.version);
        let staged = env.stage(&request.file, &name)?;
        let download = env.home.join("Downloads").join(&name);
        checked(env.user("/bin/mkdir").arg("-p").arg(env.home.join("Downloads")))?;
        let url = format!("file://{}", staged.display());
        checked(env.user("/usr/bin/curl").args(["-sS", "-L", "-o"]).arg(&download).arg(&url))?;
        let mark = capture(env.user("/usr/bin/xattr").args(["-p", "com.apple.quarantine"]).arg(&download))?;
        ensure!(!mark.status.success(), "/usr/bin/curl marked the download with com.apple.quarantine");
        log.detail("/usr/bin/curl -L -o: the download carries no com.apple.quarantine (as the README says)");
        extract(env, &download, &folder)?;
        checked(env.user("/bin/rm").arg(&download))?;
        log.detail(format!("tar -xf into {}", folder.display()));
        env.share(&folder)?;
        let channel = std::fs::read_to_string(folder.join("channel"))?;
        ensure!(channel.trim() == "tar", "channel says {:?}", channel.trim());
        ensure!(folder.join("README.txt").is_file(), "no README.txt");
        let quarantined = checked(env.user("/usr/bin/xattr").arg("-lr").arg(&folder))?;
        ensure!(!quarantined.contains("com.apple.quarantine"), "extracted files carry com.apple.quarantine");
        for line in check_signatures(&folder)? {
            log.detail(line);
        }
        Ok(())
    })?;

    report.step(Step::V2, |log| run_offline(request, env, &lighter, plugin, log))?;

    report.step(Step::V3, |log| {
        checked(env.user(&lighter).args(["shell", "install"]))?;
        let status = checked(env.user(&lighter).args(["shell", "status"]))?;
        ensure!(status.contains("installed ("), "lighter shell status: {}", status.trim());
        log.detail(format!("lighter shell status: {}", status.trim().replace('\n', "; ")));
        let document = checked(sudo("cat").arg(env.home.join(WORKFLOW).join("Contents/document.wflow")))?;
        let command = workflow_command(document.as_bytes())?;
        ensure!(command.contains(&lighter.to_string_lossy().into_owned()), "the Quick Action runs {command}");
        let fixture = png_fixture(request)?;
        let staged = env.stage(&fixture.path, &fixture.name)?;
        let work = env.home.join("verify").join("entry");
        let input = env.give(&[staged], &work)?.remove(0);
        checked(env.user("/bin/sh").arg("-c").arg(&command).arg("sh").arg(&input))?;
        log.detail(format!("Quick Action command: {}", wait_for_result(&work, fixture, || env.share(&work))?));
        Ok(())
    })?;

    match &request.previous {
        None => report.skip(Step::V4, "no --previous"),
        Some((previous, old)) => report.step(Step::V4, |log| {
            let old_archive = env.stage(previous, &request.artifact.file_name(old))?;
            let new_archive = env.stage(&request.file, &request.artifact.file_name(&request.version))?;
            for (archive, version) in [(&old_archive, old), (&new_archive, &request.version)] {
                checked(env.user("/bin/rm").arg("-rf").arg(&folder))?;
                extract(env, archive, &folder)?;
                checked(env.user(&lighter).args(["shell", "install"]))?;
                check_version(&checked(env.user(&lighter).arg("--version"))?, version)?;
            }
            let document = checked(sudo("cat").arg(env.home.join(WORKFLOW).join("Contents/document.wflow")))?;
            let command = workflow_command(document.as_bytes())?;
            ensure!(command.contains(&lighter.to_string_lossy().into_owned()), "the Quick Action runs {command}");
            log.detail(format!(
                "{old} in {} replaced by {}; the Quick Action runs the new one",
                folder.display(),
                request.version
            ));
            Ok(())
        })?,
    }

    report.step(Step::V5, |log| {
        let out = checked(env.user(&lighter).args(["shell", "uninstall"]))?;
        log.detail(format!("lighter shell uninstall: {}", out.trim()));
        checked(env.user("/bin/rm").arg("-rf").arg(&folder))?;
        ensure!(!env.user_has(WORKFLOW), "lighter shell uninstall left ~{USER}/{WORKFLOW}");
        log.detail(format!("rm -rf {}", folder.display()));
        Ok(())
    })?;

    report.step(Step::V6, |log| check_leftovers(env, &before, log))
}

/// Extracts a tarball into `folder` as the test user, the way the README says.
fn extract(env: &Env, archive: &Path, folder: &Path) -> Result<()> {
    checked(env.user("/bin/mkdir").arg("-p").arg(folder))?;
    checked(env.user("/usr/bin/tar").arg("-xf").arg(archive).arg("-C").arg(folder).args(["--strip-components", "1"]))
        .map(drop)
}

// ---------------------------------------------------------------------------------------------
// Shared steps

/// V2 as the test user, under the pf rule: the version, the fixtures, a Wasm plugin through
/// Wasmtime's JIT (which needs the entitlements), and `lighter-app --self-test` when installed.
fn run_offline(request: &Request<'_>, env: &Env, lighter: &Path, plugin: &Path, log: &mut StepLog) -> Result<()> {
    let version = checked(env.user(lighter).arg("--version"))?;
    check_version(&version, &request.version)?;
    log.detail(format!("lighter --version: {}", version.trim()));

    let staged = request.fixtures.copy_to(&env.shared.join("fixtures"))?;
    checked(Command::new("chmod").args(["-R", "a+rX"]).arg(env.shared.join("fixtures")))?;
    let work = env.home.join("verify").join("fixtures");
    let inputs = env.give(&staged, &work)?;
    let stdout = checked(env.user(lighter).args(["--json", "--fail-on-error"]).args(&inputs))?;
    env.share(&work)?;
    for line in check_conversion(&request.fixtures, &work, &stdout)? {
        log.detail(line);
    }

    let plugins = env.home.join("Library/Application Support/Lighter/plugins");
    let wasm = env.stage(plugin, "jsonl.wasm")?;
    env.give(&[wasm], &plugins)?;
    let sample = env.shared.join("records.jsonl");
    std::fs::write(&sample, jsonl_sample())?;
    checked(Command::new("chmod").arg("644").arg(&sample))?;
    let work = env.home.join("verify").join("plugin");
    let input = env.give(std::slice::from_ref(&sample), &work)?.remove(0);
    let stdout = checked(env.user(lighter).args(["--json", "--fail-on-error"]).arg(&input))?;
    env.share(&work)?;
    let record = file_record(&stdout)?;
    let output = record["output"].as_str().context("the plugin conversion wrote no output")?;
    let written = work.join(Path::new(output).file_name().context("an output without a file name")?);
    log.detail(check_plugin_output(&record, &std::fs::read(&sample)?, &std::fs::read(&written)?)?);

    let out = checked(env.user(lighter.with_file_name("lighter-app")).arg("--self-test"))?;
    log.detail(format!("lighter-app --self-test: {}", out.trim().replace('\n', "; ")));
    Ok(())
}

/// One JSON-lines file the example plugin makes smaller: spaced-out records.
fn jsonl_sample() -> String {
    (1..=200)
        .map(|i| format!("{{ \"id\" : {i} ,  \"name\" : \"record {i}\" , \"tags\" : [ \"a\" , \"b\" ] }}\n"))
        .collect()
}

/// Checks the plugin's result: done by the `jsonl` codec, smaller, and the same JSON values
/// line by line.
fn check_plugin_output(record: &serde_json::Value, input: &[u8], output: &[u8]) -> Result<String> {
    ensure!(record["status"] == "done", "the Wasm plugin conversion: {record}");
    ensure!(
        record["codec"] == "jsonl",
        "records.jsonl was compressed by {} instead of the Wasm plugin",
        record["codec"]
    );
    ensure!(
        output.len() < input.len(),
        "the plugin's output ({} bytes) is not smaller than {}",
        output.len(),
        input.len()
    );
    let values = |bytes: &[u8]| -> Result<Vec<serde_json::Value>> {
        String::from_utf8_lossy(bytes)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).with_context(|| format!("not JSON: {l}")))
            .collect()
    };
    ensure!(values(input)? == values(output)?, "the plugin changed the records' values");
    Ok(format!("Wasm plugin (jsonl): {} -> {} bytes, same records", input.len(), output.len()))
}

/// The `type: file` record of a one-file `--json` run.
fn file_record(stdout: &str) -> Result<serde_json::Value> {
    stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v["type"] == "file")
        .with_context(|| format!("no file record in: {}", stdout.trim()))
}

fn png_fixture<'a>(request: &'a Request<'_>) -> Result<&'a Fixture> {
    request.fixtures.files.iter().find(|f| f.format == Format::Png).context("no PNG fixture")
}

/// Waits until `dir` holds a smaller, complete file of the fixture's format: the result of a
/// context-menu batch, which may finish after the command that started it returned.
fn wait_for_result(dir: &Path, fixture: &Fixture, prepare: impl Fn() -> Result<()>) -> Result<String> {
    let started = Instant::now();
    loop {
        prepare()?;
        for entry in std::fs::read_dir(dir)?.flatten() {
            let bytes = std::fs::read(entry.path()).unwrap_or_default();
            if (bytes.len() as u64) < fixture.size && Format::of(&bytes) == Some(fixture.format) {
                return Ok(format!(
                    "{} -> {} ({} bytes)",
                    fixture.name,
                    entry.file_name().to_string_lossy(),
                    bytes.len()
                ));
            }
        }
        ensure!(
            started.elapsed() < ENTRY_WAIT,
            "no smaller {} appeared in {} within {} s",
            fixture.name,
            dir.display(),
            ENTRY_WAIT.as_secs()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// The shell command of a Quick Action's "Run Shell Script" action (`document.wflow`).
fn workflow_command(document: &[u8]) -> Result<String> {
    let value = plist::Value::from_reader_xml(document).context("document.wflow is not a property list")?;
    value
        .as_dictionary()
        .and_then(|d| d.get("actions"))
        .and_then(plist::Value::as_array)
        .into_iter()
        .flatten()
        .find_map(|action| {
            action
                .as_dictionary()?
                .get("action")?
                .as_dictionary()?
                .get("ActionParameters")?
                .as_dictionary()?
                .get("COMMAND_STRING")?
                .as_string()
                .map(str::to_owned)
        })
        .context("document.wflow has no Run Shell Script command")
}

/// codesign's view of every Mach-O file below `root`, for both architectures: an ad-hoc
/// signature with the hardened runtime, and the JIT entitlements on `lighter` and
/// `lighter-app` only.
fn check_signatures(root: &Path) -> Result<Vec<String>> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)?.flatten() {
            let kind = entry.file_type()?;
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() && signature::is_mach_o(&entry.path()) {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    ensure!(!files.is_empty(), "{} holds no Mach-O files", root.display());
    let mut names = Vec::new();
    for file in &files {
        let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
        for arch in ["arm64", "x86_64"] {
            let shown = capture(Command::new("codesign").args(["-dv", "--verbose=4", "--arch", arch]).arg(file))?;
            let text = String::from_utf8_lossy(&shown.stderr);
            ensure!(shown.status.success(), "codesign -dv --arch {arch} {}: {}", file.display(), text.trim());
            let (adhoc, runtime) = codesign_facts(&text);
            ensure!(
                adhoc && runtime,
                "{} ({arch}): not ad hoc with the hardened runtime:\n{}",
                file.display(),
                text.trim()
            );
            let entitlements = checked(
                Command::new("codesign").args(["-d", "--entitlements", "-", "--xml", "--arch", arch]).arg(file),
            )?;
            let jit = entitlements.contains("com.apple.security.cs.allow-jit");
            ensure!(
                jit == ENTITLED.contains(&name.as_str()),
                "{} ({arch}): {}",
                file.display(),
                if jit {
                    "carries entitlements; only lighter and lighter-app may"
                } else {
                    "lacks the JIT entitlements"
                }
            );
        }
        names.push(name);
    }
    Ok(vec![format!(
        "codesign: Signature=adhoc and the runtime flag on both slices of {}; JIT entitlements on {} only",
        names.join(", "),
        ENTITLED.join(" and ")
    )])
}

/// `(Signature=adhoc, runtime flag)` from `codesign -dv --verbose=4`.
fn codesign_facts(text: &str) -> (bool, bool) {
    let adhoc = text.lines().any(|l| l.trim() == "Signature=adhoc");
    let runtime = text
        .lines()
        .filter(|l| l.starts_with("CodeDirectory"))
        .filter_map(|l| l.split_once("flags=").map(|(_, rest)| rest))
        .any(|flags| flags.split(['(', ')', ',']).any(|f| f.trim() == "runtime"));
    (adhoc, runtime)
}

/// V6 for the test user's home: what is new since V0, apart from the data Lighter keeps, the
/// Trash (where Lighter moves originals) and files macOS writes for any new user.
fn check_leftovers(env: &Env, before: &BTreeSet<String>, log: &mut StepLog) -> Result<()> {
    checked(env.user("/bin/rm").arg("-rf").arg(env.home.join("verify")))?;
    let after = env.home_tree()?;
    let (left, other) = leftovers(before, &after);
    for path in [Path::new(APP), Path::new(CLI_LINK)] {
        ensure!(!exists(path), "{} remains", path.display());
    }
    ensure!(!env.user_has(WORKFLOW), "~{USER}/{WORKFLOW} remains");
    ensure!(left.is_empty(), "left in ~{USER}: {}", left.join(", "));
    let kept: Vec<&str> = KEPT.iter().copied().filter(|k| after.contains(*k)).collect();
    log.detail(format!("kept, as allowed: {}", if kept.is_empty() { "nothing".to_owned() } else { kept.join(", ") }));
    if !other.is_empty() {
        let shown: Vec<&str> = other.iter().take(8).map(String::as_str).collect();
        log.detail(format!(
            "{} files macOS created for the new user (not Lighter's), e.g. {}",
            other.len(),
            shown.join(", ")
        ));
    }
    Ok(())
}

/// New paths that name Lighter (leftovers), and the other new paths, outside the kept data and
/// the Trash.
fn leftovers(before: &BTreeSet<String>, after: &BTreeSet<String>) -> (Vec<String>, Vec<String>) {
    let mut left = Vec::new();
    let mut other = Vec::new();
    for path in after.difference(before) {
        let allowed = KEPT.iter().any(|k| path == k || path.starts_with(&format!("{k}/")))
            || path == ".Trash"
            || path.starts_with(".Trash/");
        if allowed {
            continue;
        }
        let lower = path.to_ascii_lowercase();
        if lower.contains("lighter") {
            left.push(path.clone());
        } else {
            other.push(path.clone());
        }
    }
    (left, other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pf_tokens_and_free_uids_are_parsed() {
        assert_eq!(
            pf_token("No ALTQ support in kernel\npf enabled\nToken : 13469152817390208431\n").as_deref(),
            Some("13469152817390208431")
        );
        assert_eq!(pf_token("pf enabled\n"), None);
        assert_eq!(free_uid("_www 70\nrunner 501\nlightertest 600\nother 601\n"), 602);
        assert_eq!(free_uid("root 0\n"), 600);
    }

    #[test]
    fn launch_services_records_are_matched_by_path_and_identifier() {
        let dump = "\
bundle id:                  Lighter (0x1234)
path:                       /Applications/Lighter.app
identifier:                 io.github.lighter-app.lighter
--------------------------------------------------------------------------------
bundle id:                  Other (0x99)
path:                       /Applications/Other.app
identifier:                 com.example.other
";
        assert!(registered(dump, "/Applications/Lighter.app"));
        assert!(!registered(dump, "/Applications/Other.app"));
        assert!(!registered("path: /Applications/Lighter.app\n", "/Applications/Lighter.app"));
    }

    #[test]
    fn codesign_output_shows_adhoc_and_runtime() {
        let signed = "Executable=/Applications/Lighter.app/Contents/MacOS/lighter\n\
                      CodeDirectory v=20500 size=1234 flags=0x10002(adhoc,runtime) hashes=30+7 location=embedded\n\
                      Signature=adhoc\n";
        assert_eq!(codesign_facts(signed), (true, true));
        let linker = "CodeDirectory v=20400 size=1 flags=0x20002(adhoc,linker-signed) hashes=1+0\nSignature=adhoc\n";
        assert_eq!(codesign_facts(linker), (true, false));
    }

    #[test]
    fn the_quick_action_command_is_read_from_the_workflow() {
        let document = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>actions</key><array><dict><key>action</key><dict>
<key>ActionParameters</key><dict><key>COMMAND_STRING</key>
<string>'/Users/lightertest/lighter/lighter' --from-shell &quot;$@&quot;</string></dict>
</dict></dict></array></dict></plist>"#;
        assert_eq!(
            workflow_command(document.as_bytes()).unwrap(),
            "'/Users/lightertest/lighter/lighter' --from-shell \"$@\""
        );
        assert!(workflow_command(b"<plist version=\"1.0\"><dict/></plist>").is_err());
    }

    #[test]
    fn leftovers_are_lighter_named_paths_outside_the_kept_data() {
        let before: BTreeSet<String> = ["Library", "Library/Caches"].map(String::from).into();
        let after: BTreeSet<String> = [
            "Library",
            "Library/Caches",
            "Library/Caches/Lighter",
            "Library/Caches/Lighter/plugins/jsonl.cwasm",
            "Library/Application Support/Lighter/plugins/jsonl.wasm",
            "Library/Preferences/com.apple.finder.plist",
            "Library/Services/Make Lighter.workflow",
            ".Trash/photo.png",
            ".CFUserTextEncoding",
        ]
        .map(String::from)
        .into();
        let (left, other) = leftovers(&before, &after);
        assert_eq!(left, ["Library/Services/Make Lighter.workflow"]);
        assert_eq!(other, [".CFUserTextEncoding", "Library/Preferences/com.apple.finder.plist"]);
    }

    #[test]
    fn the_plugin_check_wants_the_same_records_smaller() {
        let input = jsonl_sample();
        let minified: String = input
            .lines()
            .map(|l| serde_json::to_string(&serde_json::from_str::<serde_json::Value>(l).unwrap()).unwrap() + "\n")
            .collect();
        let record = serde_json::json!({ "type": "file", "status": "done", "codec": "jsonl" });
        let line = check_plugin_output(&record, input.as_bytes(), minified.as_bytes()).unwrap();
        assert!(line.starts_with("Wasm plugin (jsonl): "), "{line}");
        let builtin = serde_json::json!({ "type": "file", "status": "done", "codec": "json" });
        assert!(check_plugin_output(&builtin, input.as_bytes(), minified.as_bytes()).is_err());
        let changed = minified.replacen("record 1\"", "record one\"", 1);
        assert!(check_plugin_output(&record, input.as_bytes(), changed.as_bytes()).is_err());
        assert_eq!(
            file_record("{\"type\":\"file\",\"status\":\"done\"}\n{\"type\":\"summary\"}\n").unwrap()["status"],
            "done"
        );
    }
}
