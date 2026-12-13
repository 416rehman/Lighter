//! `verify-install` for the tarball, `.deb`, `.rpm` and AppImage:
//! every step runs in a fresh container of each supported distribution
//! without a network, as its users install it. The lint and the desktop-file
//! checks run once in a networked helper container, the `lighter-serve` unit and the AppImage's
//! FUSE mount on the machine itself.
//!
//! A step that fails on one image fails the step, and that image drops out; the others go on,
//! so one run shows every distribution's result.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use super::container::{As, Container, Engine, HOME, code_text, quote};
use crate::package::archive::{Entry, MODE_FILE};
use crate::package::{Arch, Artifact, LINUX_APP_ID, LINUX_PACKAGE, Version};
use crate::verify::{self, Report, Request, Status, Step};

/// How a distribution installs packages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Manager {
    Apt,
    Dnf,
    Zypper,
    /// Plain `rpm`, for distributions without dnf or zypper.
    Rpm,
    Pacman,
}

#[derive(Debug)]
struct Image {
    reference: &'static str,
    manager: Manager,
    arm64: bool,
}

/// the matrix.
const IMAGES: [Image; 13] = [
    Image { reference: "docker.io/library/almalinux:8", manager: Manager::Dnf, arm64: true },
    Image { reference: "docker.io/library/almalinux:10", manager: Manager::Dnf, arm64: true },
    Image { reference: "docker.io/library/debian:10", manager: Manager::Apt, arm64: true },
    Image { reference: "docker.io/library/debian:12", manager: Manager::Apt, arm64: true },
    Image { reference: "docker.io/library/debian:13", manager: Manager::Apt, arm64: true },
    Image { reference: "docker.io/library/ubuntu:20.04", manager: Manager::Apt, arm64: true },
    Image { reference: "docker.io/library/ubuntu:24.04", manager: Manager::Apt, arm64: true },
    Image { reference: "docker.io/library/ubuntu:26.04", manager: Manager::Apt, arm64: true },
    Image { reference: "docker.io/library/fedora:latest", manager: Manager::Dnf, arm64: true },
    Image { reference: "docker.io/opensuse/leap:16.0", manager: Manager::Zypper, arm64: true },
    Image { reference: "docker.io/opensuse/tumbleweed:latest", manager: Manager::Zypper, arm64: true },
    Image { reference: "docker.io/library/archlinux:latest", manager: Manager::Pacman, arm64: false },
    Image { reference: "docker.io/library/amazonlinux:2023", manager: Manager::Dnf, arm64: true },
];
/// Where `lintian` and the desktop-file and AppStream validators run.
const DEBIAN_HELPER: &str = "docker.io/library/debian:stable";
/// Where `rpmlint` runs.
const FEDORA_HELPER: &str = "docker.io/library/fedora:latest";
/// The image of the networked `lighter-app --self-test` run for the tarball and AppImage.
const DESKTOP_HELPER: &str = "docker.io/library/ubuntu:24.04";
/// The tarball's and AppImage's install folder in the verification user's home.
const APPS: &str = "/home/lighter-verify/Applications";
/// Verification files (packages, fixtures, outputs): outside the user's home, ignored by V6.
const WORK: &str = "/lighter-verify";
/// How long `lighter-app --self-test` may take.
const SELF_TEST_SECONDS: u32 = 180;
/// What the deb's and rpm's package managers keep about installed packages: V6 ignores them.
const PACKAGE_STATE: [&str; 17] = [
    "/var/lib/dpkg",
    "/var/lib/apt",
    "/var/cache/apt",
    "/var/cache/debconf",
    "/var/log",
    "/var/lib/rpm",
    "/var/lib/rpm-state",
    "/usr/lib/sysimage/rpm",
    "/usr/lib/sysimage/libdnf5",
    "/var/lib/dnf",
    "/var/cache/dnf",
    "/var/cache/libdnf5",
    "/var/lib/zypp",
    "/var/cache/zypp",
    "/var/lib/alternatives",
    "/run",
    "/var/tmp",
];
/// What a user's own Lighter keeps after an uninstall (settings, cache, history), by design.
const USER_DATA: [&str; 3] = [".config/lighter", ".cache/lighter", ".local/share/lighter"];

/// The package being verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Tar,
    Deb,
    Rpm,
    AppImage,
}

impl Kind {
    fn of(artifact: Artifact) -> Result<(Kind, Arch)> {
        Ok(match artifact {
            Artifact::LinuxTarball(arch) => (Kind::Tar, arch),
            Artifact::Deb(arch) => (Kind::Deb, arch),
            Artifact::Rpm(arch) => (Kind::Rpm, arch),
            Artifact::AppImage(arch) => (Kind::AppImage, arch),
            other => bail!("package-linux does not verify {}", other.row()),
        })
    }

    fn system(self) -> bool {
        matches!(self, Kind::Deb | Kind::Rpm)
    }
}

/// One image (and install command) of the matrix.
struct Run<'e> {
    label: String,
    image: &'static Image,
    manager: Manager,
    container: Option<Container<'e>>,
    baseline: BTreeSet<String>,
    failed: bool,
    /// What `dpkg -L` / `rpm -ql` listed after V1.
    installed: Vec<String>,
    /// This run's folder in the verification scratch.
    work: PathBuf,
}

impl<'e> Run<'e> {
    fn container(&self) -> Result<&Container<'e>> {
        self.container.as_ref().context("the container is gone")
    }
}

/// Everything a step needs besides its run.
struct Plan<'a> {
    request: &'a Request<'a>,
    engine: Engine,
    kind: Kind,
    arch: Arch,
    platform: String,
    /// The package's file name.
    file: String,
}

impl Plan<'_> {
    /// The shell words that run `lighter` as installed.
    fn lighter(&self) -> String {
        match self.kind {
            Kind::Deb | Kind::Rpm => "lighter".to_owned(),
            Kind::Tar => format!("{APPS}/{}/lighter", tar_dir(&self.file)),
            Kind::AppImage => format!("{APPS}/{} lighter", self.file),
        }
    }

    /// The shell words that run the desktop app.
    fn lighter_app(&self) -> String {
        match self.kind {
            Kind::Deb | Kind::Rpm => "lighter-app".to_owned(),
            Kind::Tar => format!("{APPS}/{}/lighter-app", tar_dir(&self.file)),
            Kind::AppImage => format!("{APPS}/{}", self.file),
        }
    }

    /// Containers have no FUSE: the AppImage runtime extracts itself instead.
    fn env(&self) -> Vec<(&'static str, &'static str)> {
        if self.kind == Kind::AppImage { vec![("APPIMAGE_EXTRACT_AND_RUN", "1")] } else { Vec::new() }
    }

    fn user(&self, container: &Container<'_>, script: &str) -> Result<String> {
        container.checked(As::User, &self.env(), script)
    }

    /// the install command, run as root in the folder holding `file`.
    fn install_command(manager: Manager, file: &str) -> String {
        match manager {
            Manager::Apt => format!("apt-get install -y --no-install-recommends ./{file}"),
            Manager::Dnf => format!("dnf install -y --disablerepo='*' --setopt=install_weak_deps=False ./{file}"),
            Manager::Zypper => format!("zypper --non-interactive --no-refresh install --allow-unsigned-rpm ./{file}"),
            Manager::Rpm => format!("rpm -i --nosignature ./{file}"),
            Manager::Pacman => unreachable!("pacman installs no Lighter package"),
        }
    }

    fn remove_command(manager: Manager) -> String {
        match manager {
            Manager::Apt => format!("apt-get purge -y {LINUX_PACKAGE}"),
            Manager::Dnf => format!("dnf remove -y --disablerepo='*' {LINUX_PACKAGE}"),
            Manager::Zypper => format!("zypper --non-interactive --no-refresh rm {LINUX_PACKAGE}"),
            Manager::Rpm => format!("rpm -e {LINUX_PACKAGE}"),
            Manager::Pacman => unreachable!("pacman installs no Lighter package"),
        }
    }

    /// Installs `file` (already in [`WORK`]) the way the package's users do.
    fn install(&self, container: &Container<'_>, manager: Manager, file: &str, log: &mut Vec<String>) -> Result<()> {
        match self.kind {
            Kind::Deb | Kind::Rpm => {
                let command = Self::install_command(manager, file);
                let out = container.sh(&format!("cd {WORK} && {command}"))?;
                log.push(format!("{command}: {}", last_line(&out)));
            }
            Kind::Tar => {
                let has_xz = container.has("tar")? && container.has("xz")?;
                if has_xz {
                    self.user(container, &format!("mkdir -p {APPS} && tar -xJf {WORK}/{file} -C {APPS}"))?;
                    log.push(format!("tar -xJf {file} -C ~/Applications"));
                } else {
                    // Minimal images without xz: unpacked here, as a file manager would.
                    let entries = unpack_tar(&self.request.file)?;
                    container.put(APPS, entries, As::User)?;
                    log.push(format!("{file} unpacked into ~/Applications (the image has no tar/xz)"));
                }
            }
            Kind::AppImage => {
                self.user(
                    container,
                    &format!("mkdir -p {APPS} && cp {WORK}/{file} {APPS}/ && chmod +x {APPS}/{file}"),
                )?;
                log.push(format!("copied to ~/Applications/{file} and made executable"));
            }
        }
        Ok(())
    }

    /// Removes what [`Plan::install`] installed.
    fn uninstall(&self, container: &Container<'_>, manager: Manager, file: &str, log: &mut Vec<String>) -> Result<()> {
        match self.kind {
            Kind::Deb | Kind::Rpm => {
                let command = Self::remove_command(manager);
                let out = container.sh(&command)?;
                log.push(format!("{command}: {}", last_line(&out)));
            }
            Kind::Tar => {
                let dir = format!("{APPS}/{}", tar_dir(file));
                let out = self.user(container, &format!("{dir}/lighter shell uninstall"))?;
                log.push(format!("lighter shell uninstall: {}", first_line(&out)));
                self.user(container, &format!("rm -r {dir}"))?;
                log.push(format!("rm -r ~/Applications/{}", tar_dir(file)));
            }
            Kind::AppImage => {
                let out = self.user(container, &format!("{APPS}/{file} lighter shell uninstall"))?;
                log.push(format!("lighter shell uninstall: {}", first_line(&out)));
                self.user(container, &format!("rm {APPS}/{file}"))?;
                log.push(format!("rm ~/Applications/{file}"));
            }
        }
        Ok(())
    }
}

/// `lighter-1.0.0-linux-x86_64` for `lighter-1.0.0-linux-x86_64.tar.xz`.
fn tar_dir(file: &str) -> &str {
    file.strip_suffix(".tar.xz").unwrap_or(file)
}

fn first_line(text: &str) -> &str {
    text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("")
}

fn last_line(text: &str) -> &str {
    text.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("done")
}

/// The tarball's entries, read here (for images without xz).
fn unpack_tar(file: &Path) -> Result<Vec<Entry>> {
    let reader = lzma_rust2::XzReader::new(std::io::BufReader::new(std::fs::File::open(file)?), true);
    let mut tar = tar::Archive::new(reader);
    let mut out = Vec::new();
    for entry in tar.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_string_lossy().trim_end_matches('/').to_owned();
        match entry.header().entry_type() {
            tar::EntryType::Directory => out.push(Entry::dir(path)),
            tar::EntryType::Symlink => {
                let target = entry.link_name()?.context("a link without a target")?.to_string_lossy().into_owned();
                out.push(Entry::symlink(path, target));
            }
            _ => {
                let mode = entry.header().mode()?;
                let mut data = Vec::new();
                std::io::Read::read_to_end(&mut entry, &mut data)?;
                out.push(Entry::bytes(path, data, mode));
            }
        }
    }
    Ok(out)
}

pub fn verify(request: &Request<'_>, report: &mut Report) -> Result<()> {
    let (kind, arch) = Kind::of(request.artifact)?;
    let engine = Engine::detect()?;
    let file = request.file.file_name().context("the package has no file name")?.to_string_lossy().into_owned();
    let plan = Plan { request, engine, kind, arch, platform: format!("linux/{}", arch.debian()), file };
    let mut runs: Vec<Run<'_>> = Vec::new();
    for image in IMAGES.iter().filter(|i| arch == Arch::X86_64 || i.arm64) {
        let managers: Vec<Manager> = match (kind, image.manager) {
            (Kind::Deb, Manager::Apt) => vec![Manager::Apt],
            (Kind::Rpm, Manager::Dnf | Manager::Zypper) if image.reference.ends_with("fedora:latest") => {
                vec![Manager::Dnf, Manager::Rpm]
            }
            (Kind::Rpm, Manager::Dnf | Manager::Zypper) => vec![image.manager],
            (Kind::Tar | Kind::AppImage, manager) => vec![manager],
            _ => Vec::new(),
        };
        for manager in managers {
            let short = image.reference.rsplit('/').next().unwrap_or(image.reference);
            let label = if manager == Manager::Rpm { format!("{short} (rpm -i)") } else { short.to_owned() };
            let work = request.scratch.join(label.replace([':', ' ', '(', ')'], "_"));
            runs.push(Run {
                label,
                image,
                manager,
                container: None,
                baseline: BTreeSet::new(),
                failed: false,
                installed: Vec::new(),
                work,
            });
        }
    }

    // A single installed copy, archive and extracted tools take over 700 MiB of writable
    // storage. Finish each batch and drop its containers before starting the next.
    for (index, batch) in runs.chunks_mut(2).enumerate() {
        let mut result = Report::new(request);
        verify_batch(&plan, &mut result, batch, index == 0);
        for run in batch {
            run.container = None;
        }
        for record in result.steps {
            if let Some(existing) = report.steps.iter_mut().find(|r| r.step == record.step) {
                existing.seconds += record.seconds;
                existing.details.extend(record.details);
                if record.status == Status::Failed || existing.status == Status::Skipped {
                    existing.status = record.status;
                    existing.reason = record.reason;
                    existing.error = match (existing.error.take(), record.error) {
                        (Some(a), Some(b)) => Some(format!("{a}; {b}")),
                        (a, b) => a.or(b),
                    };
                }
            } else {
                report.steps.push(record);
            }
        }
    }
    Ok(())
}

fn verify_batch<'e>(plan: &'e Plan<'_>, report: &mut Report, runs: &mut [Run<'e>], shared: bool) {
    let (kind, arch) = (plan.kind, plan.arch);
    each(report, Step::V0, runs, |run, log| start(plan, run, log), Vec::new());
    each(
        report,
        Step::V1,
        runs,
        |run, log| {
            let container = run.container()?;
            plan.install(container, run.manager, &plan.file, log)?;
            if plan.kind.system() {
                let list = match run.manager {
                    Manager::Apt => container.sh(&format!("dpkg -L {LINUX_PACKAGE}"))?,
                    _ => container.sh(&format!("rpm -ql {LINUX_PACKAGE}"))?,
                };
                run.installed = list.lines().map(str::trim).filter(|l| l.starts_with('/')).map(String::from).collect();
                log.push(format!("{} paths installed", run.installed.len()));
            }
            Ok(())
        },
        Vec::new(),
    );
    let host_v2: Vec<Extra<'_>> = if shared && kind == Kind::AppImage && host_arch() == Some(arch) {
        vec![("host (FUSE)", Box::new(|log: &mut Vec<String>| host_appimage(plan, log)))]
    } else {
        Vec::new()
    };
    each(report, Step::V2, runs, |run, log| run_offline(plan, run, log), host_v2);
    let mut extras: Vec<Extra<'_>> = Vec::new();
    if shared {
        extras.push(("lint", Box::new(|log: &mut Vec<String>| lint(plan, log))));
        extras.push(("self-test", Box::new(|log: &mut Vec<String>| desktop_self_test(plan, log))));
        if kind == Kind::Deb && host_arch() == Some(arch) {
            extras.push(("host (systemd)", Box::new(|log: &mut Vec<String>| host_service(plan, log))));
        }
    }
    each(report, Step::V3, runs, |run, log| integrate(plan, run, log), extras);
    if shared {
        validate_entries(plan, report, runs);
    }
    match &plan.request.previous {
        Some((previous, old)) => {
            each(report, Step::V4, runs, |run, log| upgrade(plan, run, previous, old, log), Vec::new())
        }
        None => report.skip(Step::V4, "no --previous package given"),
    }
    each(
        report,
        Step::V5,
        runs,
        |run, log| {
            let container = run.container()?;
            plan.uninstall(container, run.manager, &plan.file, log)
        },
        Vec::new(),
    );
    each(report, Step::V6, runs, |run, log| leftovers(plan, run, log), Vec::new());
}

/// A check that runs once per verification, beside the per-image runs of a step.
type Extra<'a> = (&'static str, Box<dyn FnOnce(&mut Vec<String>) -> Result<()> + Send + 'a>);

/// Runs `body` for every image still in the run, all at once, plus `extras`, and records one
/// step: passed when every one passed.
fn each<'e, F>(report: &mut Report, step: Step, runs: &mut [Run<'e>], body: F, extras: Vec<Extra<'_>>)
where
    F: Fn(&mut Run<'e>, &mut Vec<String>) -> Result<()> + Sync,
{
    if runs.iter().all(|r| r.failed) {
        report.skip(step, "every image failed an earlier step");
        return;
    }
    let body = &body;
    let results: Vec<(String, Vec<String>, Result<()>)> = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for run in runs.iter_mut().filter(|r| !r.failed) {
            handles.push(scope.spawn(move || {
                let mut log = Vec::new();
                let started = Instant::now();
                let result = body(run, &mut log);
                if result.is_err() {
                    run.failed = true;
                    // A failed image's container is not needed again.
                    run.container = None;
                }
                log.push(format!("{:.0} s", started.elapsed().as_secs_f64()));
                (run.label.clone(), log, result)
            }));
        }
        for (label, extra) in extras {
            handles.push(scope.spawn(move || {
                let mut log = Vec::new();
                let result = extra(&mut log);
                (label.to_owned(), log, result)
            }));
        }
        handles
            .into_iter()
            .map(|h| {
                h.join().unwrap_or_else(|_| ("?".to_owned(), Vec::new(), Err(anyhow::anyhow!("a check panicked"))))
            })
            .collect()
    });
    let _ = report.step(step, |log| {
        let mut failed = Vec::new();
        for (label, lines, result) in results {
            for line in lines {
                log.detail(format!("{label}: {line}"));
            }
            if let Err(e) = result {
                log.detail(format!("{label}: FAILED: {e:#}"));
                failed.push(label);
            }
        }
        ensure!(failed.is_empty(), "failed on {}", failed.join(", "));
        Ok(())
    });
}

/// V0: a fresh container with the verification user, the package and the fixtures, and the
/// file system's state before the install.
fn start<'e>(plan: &'e Plan<'_>, run: &mut Run<'e>, log: &mut Vec<String>) -> Result<()> {
    std::fs::create_dir_all(&run.work)?;
    let container = plan.engine.start(run.image.reference, &plan.platform, false)?;
    container.sh(&format!("mkdir -p {HOME} {WORK} && chown 1000:1000 {HOME} && chmod 1777 {WORK}"))?;
    container.put(WORK, vec![Entry::file(plan.file.clone(), &plan.request.file, MODE_FILE)], As::Root)?;
    let about = container.sh(". /etc/os-release; echo \"$PRETTY_NAME\"; (ldd --version 2>&1 || true) | head -n 1")?;
    log.push(format!("{} ({})", about.lines().next().unwrap_or("?"), about.lines().nth(1).unwrap_or("?").trim()));
    run.baseline = container.diff()?;
    run.container = Some(container);
    Ok(())
}

/// V2: the version, the fixture conversions and the app's self-test, without a network.
fn run_offline(plan: &Plan<'_>, run: &mut Run<'_>, log: &mut Vec<String>) -> Result<()> {
    let container = run.container()?;
    let version = plan.user(container, &format!("{} --version", plan.lighter()))?;
    verify::check_version(&version, &plan.request.version)?;
    log.push(format!("lighter --version: {}", version.trim()));
    let work = run.work.join("v2");
    let lines = verify::convert_fixtures(&plan.request.fixtures, &work, |inputs| {
        let entries = inputs
            .iter()
            .map(|p| Entry::file(p.file_name().unwrap_or_default().to_string_lossy().into_owned(), p, MODE_FILE))
            .collect();
        container.put(&format!("{WORK}/v2"), entries, As::User)?;
        let names: Vec<String> =
            inputs.iter().map(|p| quote(&p.file_name().unwrap_or_default().to_string_lossy())).collect();
        let out = container.run(
            As::User,
            &plan.env(),
            &format!("cd {WORK}/v2 && {} --json --fail-on-error {}", plan.lighter(), names.join(" ")),
        )?;
        ensure!(out.success(), "lighter --json --fail-on-error exited {}:\n{}", code_text(out.code), out.tail());
        container.get(&format!("{WORK}/v2"), &run.work)?;
        Ok(out.stdout)
    })?;
    log.extend(lines);
    self_test(plan, container, log)
}

/// `lighter-app --self-test`: one offscreen frame, or "no GPU", and exit 0.
fn self_test(plan: &Plan<'_>, container: &Container<'_>, log: &mut Vec<String>) -> Result<()> {
    let out = container.run(
        As::User,
        &plan.env(),
        &format!("timeout {SELF_TEST_SECONDS} {} --self-test", plan.lighter_app()),
    )?;
    ensure!(
        out.success(),
        "lighter-app --self-test exited {}{}:\n{}",
        code_text(out.code),
        if out.code == Some(124) { format!(" (still running after {SELF_TEST_SECONDS} s)") } else { String::new() },
        out.tail()
    );
    log.push(format!("lighter-app --self-test: {}", last_line(&format!("{}\n{}", out.stdout, out.stderr))));
    Ok(())
}

/// The installed files a system package must have, besides what its package manager lists.
fn system_files(plan: &Plan<'_>, manager: Manager) -> Vec<String> {
    let id = LINUX_APP_ID;
    let mut files: Vec<String> = [
        "/usr/bin/lighter",
        "/usr/bin/lighter-app",
        "/usr/lib/lighter/lighter",
        "/usr/lib/lighter/lighter-app",
        "/usr/lib/lighter/lighter-worker",
        "/usr/lib/lighter/lighter-worker-gpl",
        "/usr/lib/lighter/tools/ffmpeg/ffmpeg",
        "/usr/lib/lighter/tools/ffmpeg/ffprobe",
        "/usr/lib/lighter/tools/qpdf/qpdf",
        "/usr/lib/lighter/libnautilus-lighter.so",
    ]
    .map(String::from)
    .into();
    files.extend(super::layout::UNITS.map(|u| format!("/{u}")));
    for relative in [
        format!("applications/{id}.desktop"),
        format!("metainfo/{id}.metainfo.xml"),
        format!("icons/hicolor/scalable/apps/{id}.svg"),
        format!("icons/hicolor/symbolic/apps/{id}-symbolic.svg"),
        format!("kio/servicemenus/{id}.desktop"),
        format!("nemo/actions/{id}.nemo_action"),
        format!("file-manager/actions/{id}.desktop"),
        format!("contractor/{id}.contract"),
    ] {
        files.push(format!("/usr/share/{relative}"));
    }
    files.push(format!("/{}", super::layout::AUTOSTART));
    let libdir = match (plan.kind, manager) {
        (Kind::Deb, _) => format!("/usr/lib/{}", plan.arch.multiarch()),
        _ => "/usr/lib64".to_owned(),
    };
    for dir in ["extensions-4", "extensions-3.0"] {
        files.push(format!("{libdir}/nautilus/{dir}/libnautilus-lighter.so"));
    }
    files.push(match plan.kind {
        Kind::Deb => format!("/usr/share/doc/{LINUX_PACKAGE}/copyright"),
        _ => format!("/usr/share/licenses/{LINUX_PACKAGE}/THIRD_PARTY_NOTICES.txt"),
    });
    files
}

/// The `lighter shell status` labels of the entries every install provides.
const STATUS_ENTRIES: [&str; 7] =
    ["Dolphin", "Nemo", "PCManFM-Qt", "elementary Files", "App menu", "App icon", "Menu icon"];

/// V3: the files and entries in place, `lighter shell status` agreeing, and Dolphin's command
/// line converting a file.
fn integrate(plan: &Plan<'_>, run: &mut Run<'_>, log: &mut Vec<String>) -> Result<()> {
    let container = run.container()?;
    let lighter = plan.lighter();
    let kio = if plan.kind.system() {
        let files = system_files(plan, run.manager);
        let script: Vec<String> = files.iter().map(|f| format!("test -e {f} || echo {f}")).collect();
        let missing = container.sh(&script.join("; "))?;
        ensure!(
            missing.trim().is_empty(),
            "missing after the install: {}",
            missing.split_whitespace().collect::<Vec<_>>().join(", ")
        );
        log.push(format!("{} files and links in place (Nautilus links resolve)", files.len()));
        let listed: Vec<String> =
            run.installed.iter().map(|f| format!("test -e {} -o -L {0} || echo {0}", quote(f))).collect();
        let missing = container.sh(&listed.join("; "))?;
        ensure!(missing.trim().is_empty(), "listed by the package manager but missing: {}", missing.trim());
        let channel = container.sh("cat /usr/lib/lighter/channel")?;
        let want = if plan.kind == Kind::Deb { "deb" } else { "rpm" };
        ensure!(channel.trim() == want, "/usr/lib/lighter/channel says {:?}, expected {want}", channel.trim());
        format!("/usr/share/kio/servicemenus/{LINUX_APP_ID}.desktop")
    } else {
        let out = plan.user(container, &format!("{lighter} shell install"))?;
        log.push(format!("lighter shell install: {}", first_line(&out)));
        format!("{HOME}/.local/share/kio/servicemenus/{LINUX_APP_ID}.desktop")
    };
    let status = plan.user(container, &format!("{lighter} shell status"))?;
    let want = if plan.kind.system() { "system-wide (" } else { "installed (" };
    for label in STATUS_ENTRIES {
        let line = status
            .lines()
            .find(|l| l.starts_with(label) && l[label.len()..].starts_with(' '))
            .with_context(|| format!("`lighter shell status` has no {label} line:\n{status}"))?;
        ensure!(line.contains(want), "`lighter shell status`: {}", line.trim());
    }
    if plan.kind.system() {
        let line = status.lines().find(|l| l.starts_with("Nautilus")).unwrap_or_default();
        ensure!(line.contains("system-wide extension"), "`lighter shell status`: {}", line.trim());
    }
    log.push(format!("lighter shell status: {} entries {}", STATUS_ENTRIES.len(), want.trim_end_matches(" (")));
    if plan.kind == Kind::AppImage {
        let entry = container.sh(&format!("grep '^Exec=' {HOME}/.local/share/applications/{LINUX_APP_ID}.desktop"))?;
        ensure!(
            entry.contains(&format!("{APPS}/{}", plan.file)),
            "the app menu entry does not run the AppImage: {}",
            entry.trim()
        );
    }
    dolphin(plan, container, &kio, log)
}

/// Runs the Dolphin service menu's `Exec` line on a copy of the PNG fixture, as Dolphin does.
fn dolphin(plan: &Plan<'_>, container: &Container<'_>, menu: &str, log: &mut Vec<String>) -> Result<()> {
    let exec = container.sh(&format!("grep -m1 '^Exec=' {menu}"))?;
    let exec = exec.trim().trim_start_matches("Exec=").replace("\\\\", "\\");
    ensure!(exec.contains("%F"), "the Dolphin entry's Exec has no %F: {exec}");
    let fixture =
        plan.request.fixtures.files.iter().find(|f| f.format == verify::Format::Png).context("no PNG fixture")?;
    let dir = format!("{WORK}/v3");
    container.put(&dir, vec![Entry::file(fixture.name.clone(), &fixture.path, MODE_FILE)], As::User)?;
    let list = format!("for f in {dir}/*; do printf '%s %s\\n' \"$(wc -c < \"$f\")\" \"${{f##*/}}\"; done");
    let before = container.sh(&list)?;
    let command = exec.replace("%F", &quote(&format!("{dir}/{}", fixture.name)));
    let out = container.run(As::User, &plan.env(), &command)?;
    ensure!(out.success(), "Dolphin's command `{command}` exited {}:\n{}", code_text(out.code), out.tail());
    let after = container.sh(&list)?;
    ensure!(before != after, "Dolphin's command `{command}` changed nothing in {dir}");
    log.push(format!(
        "Dolphin's Exec ({exec}) on {}: {}",
        fixture.name,
        after.split_whitespace().collect::<Vec<_>>().join(" ")
    ));
    Ok(())
}

/// V4: the previous release first, then this one over it, the way users upgrade.
fn upgrade(plan: &Plan<'_>, run: &mut Run<'_>, previous: &Path, old: &Version, log: &mut Vec<String>) -> Result<()> {
    let container = plan.engine.start(run.image.reference, &plan.platform, false)?;
    let old_file = previous.file_name().context("--previous has no file name")?.to_string_lossy().into_owned();
    container.sh(&format!("mkdir -p {HOME} {WORK} && chown 1000:1000 {HOME} && chmod 1777 {WORK}"))?;
    container.put(
        WORK,
        vec![
            Entry::file(old_file.clone(), previous, MODE_FILE),
            Entry::file(plan.file.clone(), &plan.request.file, MODE_FILE),
        ],
        As::Root,
    )?;
    let old_plan = Plan { file: old_file.clone(), ..plan.clone_for_upgrade() };
    old_plan.install(&container, run.manager, &old_file, log)?;
    let version = old_plan.user(&container, &format!("{} --version", old_plan.lighter()))?;
    verify::check_version(&version, old)?;
    if !plan.kind.system() {
        old_plan.user(&container, &format!("{} shell install", old_plan.lighter()))?;
    }
    plan.install(&container, run.manager, &plan.file, log)?;
    let version = plan.user(&container, &format!("{} --version", plan.lighter()))?;
    verify::check_version(&version, &plan.request.version)?;
    log.push(format!("{old} -> {}", version.trim()));
    if !plan.kind.system() {
        // The newer copy takes the entries over; the older one is deleted.
        plan.user(&container, &format!("{} shell install", plan.lighter()))?;
        match plan.kind {
            Kind::Tar => plan.user(&container, &format!("rm -r {APPS}/{}", tar_dir(&old_file)))?,
            _ => plan.user(&container, &format!("rm {APPS}/{old_file}"))?,
        };
        let entry = container.sh(&format!("grep '^Exec=' {HOME}/.local/share/applications/{LINUX_APP_ID}.desktop"))?;
        ensure!(
            entry.contains(&format!(
                "{APPS}/{}",
                match plan.kind {
                    Kind::Tar => tar_dir(&plan.file),
                    _ => &plan.file,
                }
            )),
            "after the upgrade the app menu entry runs {}",
            entry.trim()
        );
        log.push("the app menu entry runs the new copy".to_owned());
    } else {
        let missing = container.sh(&system_files(plan, run.manager)
            .iter()
            .map(|f| format!("test -e {f} || echo {f}"))
            .collect::<Vec<_>>()
            .join("; "))?;
        ensure!(missing.trim().is_empty(), "missing after the upgrade: {}", missing.trim());
    }
    plan.uninstall(&container, run.manager, &plan.file, log)?;
    Ok(())
}

impl<'a> Plan<'a> {
    fn clone_for_upgrade(&self) -> Plan<'a> {
        Plan {
            request: self.request,
            engine: self.engine.clone(),
            kind: self.kind,
            arch: self.arch,
            platform: self.platform.clone(),
            file: self.file.clone(),
        }
    }
}

/// V6: nothing left outside the package manager's records and the user's own settings.
fn leftovers(plan: &Plan<'_>, run: &mut Run<'_>, log: &mut Vec<String>) -> Result<()> {
    let container = run.container()?;
    let after = container.diff()?;
    let mut problems = Vec::new();
    let mut kept = Vec::new();
    for change in after.difference(&run.baseline) {
        let (op, path) = change.split_once(' ').unwrap_or(("?", change));
        if path == WORK || path.starts_with(&format!("{WORK}/")) || ignored(plan.kind, path) {
            continue;
        }
        let is_dir = container.run(As::Root, &[], &format!("test -d {}", quote(path)))?.success();
        match op {
            // A folder whose entries changed (and changed back).
            "C" if is_dir => {}
            "A" if is_dir => {
                let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
                if name.contains("lighter") {
                    problems.push(format!("folder {path}"));
                } else {
                    kept.push(path.to_owned());
                }
            }
            "A" => problems.push(format!("file {path}")),
            "C" => problems.push(format!("changed {path}")),
            _ => problems.push(format!("removed {path}")),
        }
    }
    if plan.kind.system() {
        let still: Vec<String> =
            run.installed.iter().map(|f| format!("test -d {0} || ! test -e {0} || echo {0}", quote(f))).collect();
        if !still.is_empty() {
            let out = container.sh(&still.join("; "))?;
            problems.extend(out.lines().filter(|l| !l.trim().is_empty()).map(|l| format!("still installed: {l}")));
        }
        if container.run(As::Root, &[], "test -e /usr/lib/lighter")?.success() {
            problems.push("/usr/lib/lighter is still there".to_owned());
        }
    }
    if !kept.is_empty() {
        log.push(format!("empty standard folders stay: {}", kept.join(", ")));
    }
    ensure!(problems.is_empty(), "left behind: {}", problems.join("; "));
    log.push("nothing left behind".to_owned());
    Ok(())
}

/// Changes V6 accepts: package manager records, and the user's own Lighter data.
fn ignored(kind: Kind, path: &str) -> bool {
    let under = |prefix: &str| path == prefix || path.starts_with(&format!("{prefix}/"));
    if kind.system() && PACKAGE_STATE.iter().any(|p| under(p)) {
        return true;
    }
    USER_DATA.iter().any(|d| {
        let full = format!("{HOME}/{d}");
        // The data folder itself, what is in it, and the folders created to hold it.
        under(&full) || full.starts_with(&format!("{path}/"))
    })
}

/// The architecture of this machine, when it is one Lighter ships for.
fn host_arch() -> Option<Arch> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    match std::env::consts::ARCH {
        "x86_64" => Some(Arch::X86_64),
        "aarch64" => Some(Arch::Aarch64),
        _ => None,
    }
}

/// A networked helper container of `image` with `packages` installed.
fn helper<'e>(engine: &'e Engine, image: &str, platform: &str, setup: &str) -> Result<Container<'e>> {
    let container = engine.start(image, platform, true)?;
    container.sh(&format!("mkdir -p {HOME} {WORK} && chown 1000:1000 {HOME} && chmod 1777 {WORK}"))?;
    let out = container.run(As::Root, &[], setup)?;
    ensure!(out.success(), "setting up {image} failed:\n{}", out.tail());
    Ok(container)
}

fn native_platform() -> &'static str {
    if std::env::consts::ARCH == "aarch64" { "linux/arm64" } else { "linux/amd64" }
}

/// The package linters: `lintian --fail-on error` for the .deb, `rpmlint`
/// for the .rpm, with the overrides the package or the repository carries.
fn lint(plan: &Plan<'_>, log: &mut Vec<String>) -> Result<()> {
    let package = vec![Entry::file(plan.file.clone(), &plan.request.file, MODE_FILE)];
    match plan.kind {
        Kind::Deb => {
            let helper = helper(
                &plan.engine,
                DEBIAN_HELPER,
                native_platform(),
                "apt-get update -qq && apt-get install -y -qq --no-install-recommends lintian >/dev/null",
            )?;
            helper.put(WORK, package, As::Root)?;
            let out =
                helper.run(As::User, &[], &format!("lintian --fail-on error --display-info {WORK}/{}", plan.file))?;
            let tags: Vec<&str> = out.stdout.lines().filter(|l| l.as_bytes().get(1) == Some(&b':')).collect();
            log.push(format!(
                "lintian: {} finding(s){}",
                tags.len(),
                if tags.is_empty() { String::new() } else { format!(": {}", tags.join(" | ")) }
            ));
            ensure!(out.success(), "lintian --fail-on error exited {}:\n{}", code_text(out.code), out.tail());
        }
        Kind::Rpm => {
            let helper =
                helper(&plan.engine, FEDORA_HELPER, native_platform(), "dnf install -y -q rpmlint >/dev/null")?;
            let rc = plan.request.workspace.root.join("packaging/linux/rpm/lighter-app.rpmlintrc");
            let mut files = package;
            files.push(Entry::file("lighter-app.rpmlintrc", rc, MODE_FILE));
            helper.put(WORK, files, As::Root)?;
            let out =
                helper.run(As::User, &[], &format!("rpmlint -r {WORK}/lighter-app.rpmlintrc {WORK}/{}", plan.file))?;
            let lines: Vec<&str> = out.stdout.lines().filter(|l| l.contains(": W: ") || l.contains(": E: ")).collect();
            log.push(format!("rpmlint: {}", last_line(&out.stdout)));
            for line in &lines {
                log.push(format!("rpmlint: {line}"));
            }
            ensure!(
                out.success() && !lines.iter().any(|l| l.contains(": E: ")),
                "rpmlint found errors:\n{}",
                out.tail()
            );
        }
        Kind::Tar | Kind::AppImage => log.push("no package linter applies".to_owned()),
    }
    Ok(())
}

/// The entry files V3 validates: from the first image that installed them.
fn validate_entries(plan: &Plan<'_>, report: &mut Report, runs: &[Run<'_>]) {
    let Some(run) = runs.iter().find(|r| !r.failed && r.container.is_some()) else { return };
    let result = (|| -> Result<Vec<String>> {
        let container = run.container()?;
        let local = run.work.join("entries");
        let (desktop, metainfo) = if plan.kind.system() {
            (
                format!("/usr/share/applications/{LINUX_APP_ID}.desktop"),
                format!("/usr/share/metainfo/{LINUX_APP_ID}.metainfo.xml"),
            )
        } else {
            let metainfo = match plan.kind {
                Kind::Tar => format!("{APPS}/{}/share/metainfo/{LINUX_APP_ID}.metainfo.xml", tar_dir(&plan.file)),
                _ => String::new(),
            };
            (format!("{HOME}/.local/share/applications/{LINUX_APP_ID}.desktop"), metainfo)
        };
        let mut files = vec![desktop];
        if plan.kind.system() {
            files.push(format!("/{}", super::layout::AUTOSTART));
        }
        let mut entries = Vec::new();
        for path in &files {
            container.get(path, &local)?;
            let name = path.rsplit('/').next().unwrap_or(path).to_owned();
            entries.push(Entry::file(name.clone(), local.join(&name), MODE_FILE));
        }
        let metainfo_name = if metainfo.is_empty() {
            // The AppImage's metainfo is inside it; the tarball's share/ copy is the same file.
            let source =
                plan.request.workspace.root.join(format!("packaging/linux/share/metainfo/{LINUX_APP_ID}.metainfo.xml"));
            entries.push(Entry::file(format!("{LINUX_APP_ID}.metainfo.xml"), source, MODE_FILE));
            format!("{LINUX_APP_ID}.metainfo.xml")
        } else {
            container.get(&metainfo, &local)?;
            let name = metainfo.rsplit('/').next().unwrap_or(&metainfo).to_owned();
            entries.push(Entry::file(name.clone(), local.join(&name), MODE_FILE));
            name
        };
        let helper = helper(
            &plan.engine,
            DEBIAN_HELPER,
            native_platform(),
            "apt-get update -qq && apt-get install -y -qq --no-install-recommends desktop-file-utils appstream >/dev/null",
        )?;
        helper.put(WORK, entries, As::Root)?;
        let mut log = Vec::new();
        for path in &files {
            let name = path.rsplit('/').next().unwrap_or(path);
            let out = helper.run(As::User, &[], &format!("desktop-file-validate {WORK}/{name}"))?;
            ensure!(out.success() && out.stdout.trim().is_empty(), "desktop-file-validate {path}:\n{}", out.tail());
            log.push(format!("desktop-file-validate {path}: valid"));
        }
        let out =
            helper.run(As::User, &[], &format!("appstreamcli validate --no-net --pedantic {WORK}/{metainfo_name}"))?;
        ensure!(out.success(), "appstreamcli validate --no-net {metainfo_name}:\n{}", out.tail());
        log.push(format!("appstreamcli validate --no-net {metainfo_name}: {}", last_line(&out.stdout)));
        Ok(log)
    })();
    // Recorded as part of V3: the step is re-recorded with these lines appended.
    let previous = report_step_details(report, Step::V3);
    let _ = report.step(Step::V3, |log| {
        for line in previous.0 {
            log.detail(line);
        }
        match result {
            Ok(lines) => {
                for line in lines {
                    log.detail(format!("validate: {line}"));
                }
                match previous.1 {
                    Some(error) => Err(anyhow::anyhow!(error)),
                    None => Ok(()),
                }
            }
            Err(e) => {
                log.detail(format!("validate: FAILED: {e:#}"));
                Err(anyhow::anyhow!(match previous.1 {
                    Some(error) => format!("{error}; validate failed"),
                    None => "failed on validate".to_owned(),
                }))
            }
        }
    });
}

/// The details and error of a step already recorded (to extend it).
fn report_step_details(report: &Report, step: Step) -> (Vec<String>, Option<String>) {
    report.steps.iter().find(|r| r.step == step).map(|r| (r.details.clone(), r.error.clone())).unwrap_or_default()
}

/// The networked run with the recommended libraries installed: `xvfb-run lighter-app
/// --self-test` on llvmpipe.
fn desktop_self_test(plan: &Plan<'_>, log: &mut Vec<String>) -> Result<()> {
    let package = vec![Entry::file(plan.file.clone(), &plan.request.file, MODE_FILE)];
    let (image, setup) = match plan.kind {
        Kind::Deb => (
            "docker.io/library/debian:13",
            format!("apt-get update -qq && apt-get install -y -qq {WORK}/{} xvfb xauth >/dev/null", plan.file),
        ),
        Kind::Rpm => (
            FEDORA_HELPER,
            format!("dnf install -y -q {WORK}/{} xorg-x11-server-Xvfb xorg-x11-xauth >/dev/null", plan.file),
        ),
        Kind::Tar | Kind::AppImage => (
            DESKTOP_HELPER,
            format!(
                "apt-get update -qq && apt-get install -y -qq libvulkan1 libegl1 libgl1 libwayland-client0 libxkbcommon0 \
             libxkbcommon-x11-0 libx11-6 libxcursor1 libxrandr2 libxi6 fontconfig mesa-vulkan-drivers xvfb xauth xz-utils >/dev/null \
             && mkdir -p {APPS} && {}",
                if plan.kind == Kind::Tar {
                    format!("tar -xJf {WORK}/{} -C {APPS}", plan.file)
                } else {
                    format!("cp {WORK}/{0} {APPS}/ && chmod +x {APPS}/{0}", plan.file)
                }
            ),
        ),
    };
    let container = plan.engine.start(image, &plan.platform, true)?;
    container.sh(&format!("mkdir -p {HOME} {WORK} && chown 1000:1000 {HOME} && chmod 1777 {WORK}"))?;
    container.put(WORK, package, As::Root)?;
    let out = container.run(As::Root, &[], &setup)?;
    ensure!(out.success(), "installing {} with its recommends failed:\n{}", plan.file, out.tail());
    container.sh(&format!("chown -R 1000:1000 {HOME}"))?;
    let out = container.run(
        As::User,
        &plan.env(),
        &format!("timeout {SELF_TEST_SECONDS} xvfb-run -a {} --self-test", plan.lighter_app()),
    )?;
    ensure!(
        out.success(),
        "xvfb-run lighter-app --self-test on {image} exited {}:\n{}",
        code_text(out.code),
        out.tail()
    );
    log.push(format!(
        "{image}: xvfb-run lighter-app --self-test: {}",
        last_line(&format!("{}\n{}", out.stdout, out.stderr))
    ));
    Ok(())
}

/// Runs a command on this machine and returns its standard output.
fn host(program: &str, args: &[&str]) -> Result<String> {
    let mut command = Command::new(program);
    command.args(args);
    crate::workspace::output(&mut command)
}

fn host_ok(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Whether this run must do the machine checks (CI) or may skip them with a note.
fn required_on_host() -> bool {
    std::env::var_os("CI").is_some_and(|v| !v.is_empty())
}

/// Skips a machine check with a note, or fails it in CI.
fn host_skip(log: &mut Vec<String>, reason: String) -> Result<()> {
    if required_on_host() {
        bail!("{reason} (CI must run this check)");
    }
    log.push(format!("skipped: {reason}"));
    Ok(())
}

/// The `.deb` on this machine: `lighter-serve` starts under systemd, answers on its port, and
/// stops; the package is purged again.
fn host_service(plan: &Plan<'_>, log: &mut Vec<String>) -> Result<()> {
    if !Path::new("/run/systemd/system").is_dir() {
        return host_skip(log, "systemd is not running this machine".to_owned());
    }
    for program in ["dpkg", "apt-get", "curl", "systemctl"] {
        if crate::package_linux::rpm::which(program).is_err() {
            return host_skip(log, format!("{program} is not on this machine"));
        }
    }
    if !host_ok("sudo", &["-n", "true"]) {
        return host_skip(log, "sudo needs a password here".to_owned());
    }
    if host_ok("dpkg", &["-s", LINUX_PACKAGE]) {
        return host_skip(log, format!("{LINUX_PACKAGE} is already installed on this machine; not replacing it"));
    }
    // The test purges its package and cleans the service's state afterwards. A manual
    // install or a previous service may own these paths even without a dpkg record.
    for path in [
        "/usr/bin/lighter",
        "/usr/bin/lighter-app",
        "/usr/lib/lighter",
        "/etc/lighter/serve.env",
        "/etc/systemd/system/lighter-serve.service",
        "/var/lib/lighter-serve",
        "/var/cache/lighter-serve",
        "/var/lib/private/lighter-serve",
        "/var/cache/private/lighter-serve",
    ] {
        if !host_ok("sudo", &["-n", "test", "!", "-e", path]) || Path::new(path).is_symlink() {
            return host_skip(log, format!("existing path {path} prevents a clean service test"));
        }
    }
    let file = plan.request.file.to_str().context("the package path is not UTF-8")?;
    host("sudo", &["-n", "apt-get", "install", "-y", "--no-remove", "--no-install-recommends", file])?;
    log.push("sudo apt-get install --no-remove --no-install-recommends ./".to_owned() + &plan.file);
    let result = (|| -> Result<()> {
        for unit in super::layout::UNITS.map(|u| format!("/{u}")) {
            if crate::package_linux::rpm::which("systemd-analyze").is_ok() {
                let out = Command::new("systemd-analyze").args(["verify", &unit]).output()?;
                let text = String::from_utf8_lossy(&out.stderr);
                let ours: Vec<&str> = text.lines().filter(|l| l.contains("lighter-serve")).collect();
                ensure!(out.status.success() && ours.is_empty(), "systemd-analyze verify {unit}:\n{text}");
                log.push(format!("systemd-analyze verify {unit}: clean"));
            }
        }
        ensure!(
            !host_ok("curl", &["-sf", "--max-time", "3", "-o", "/dev/null", "http://127.0.0.1:8080/"]),
            "something already answers on 127.0.0.1:8080; stop it first"
        );
        host("sudo", &["-n", "systemctl", "start", "lighter-serve"])?;
        log.push("sudo systemctl start lighter-serve".to_owned());
        let started = Instant::now();
        let body = loop {
            let out = Command::new("curl")
                .args(["-sf", "--max-time", "3", "http://127.0.0.1:8080/api/v1/schema"])
                .output()?;
            if out.status.success() {
                break out.stdout;
            }
            if started.elapsed() > Duration::from_secs(20) {
                let status = host("systemctl", &["status", "--no-pager", "lighter-serve"]).unwrap_or_default();
                bail!("http://127.0.0.1:8080/api/v1/schema did not answer within 20 s:\n{status}");
            }
            std::thread::sleep(Duration::from_millis(250));
        };
        let schema: serde_json::Value = serde_json::from_slice(&body).context("/api/v1/schema did not return JSON")?;
        ensure!(schema.is_object(), "/api/v1/schema returned {schema}");
        log.push(format!("curl -sf http://127.0.0.1:8080/api/v1/schema: {} bytes of JSON", body.len()));
        let pid = host("systemctl", &["show", "-p", "MainPID", "--value", "lighter-serve"])?;
        let user = host("ps", &["-o", "user=", "-p", pid.trim()])?;
        ensure!(user.trim() != "root", "lighter-serve runs as root");
        log.push(format!("runs as the dynamic user {}", user.trim()));
        Ok(())
    })();
    // Stop, clear the service's state and cache folders, and purge, whatever happened.
    let _ = host("sudo", &["-n", "systemctl", "stop", "lighter-serve"]);
    let clean = host("sudo", &["-n", "systemctl", "clean", "--what=state,cache", "lighter-serve"]);
    let purge = host("sudo", &["-n", "apt-get", "purge", "-y", LINUX_PACKAGE]);
    result?;
    clean?;
    purge?;
    ensure!(!Path::new("/usr/lib/lighter").exists(), "/usr/lib/lighter is still there after the purge");
    ensure!(!Path::new("/var/lib/private/lighter-serve").exists(), "/var/lib/private/lighter-serve is still there");
    log.push(format!("sudo systemctl stop lighter-serve; sudo apt-get purge {LINUX_PACKAGE}: clean"));
    Ok(())
}

/// The AppImage on this machine through FUSE, without a network when sudo allows a network
/// namespace: the version and the fixture conversions.
fn host_appimage(plan: &Plan<'_>, log: &mut Vec<String>) -> Result<()> {
    if !Path::new("/dev/fuse").exists() {
        return host_skip(log, "/dev/fuse is missing".to_owned());
    }
    if crate::package_linux::rpm::which("fusermount3").is_err()
        && crate::package_linux::rpm::which("fusermount").is_err()
    {
        return host_skip(log, "fusermount is not on this machine (fuse3)".to_owned());
    }
    let dir = plan.request.scratch.join("host-appimage");
    let home = dir.join("home");
    std::fs::create_dir_all(&home)?;
    let appimage = dir.join(&plan.file);
    std::fs::copy(&plan.request.file, &appimage)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&appimage, std::fs::Permissions::from_mode(0o755))?;
    }
    let isolated = host_ok("sudo", &["-n", "true"]) && crate::package_linux::rpm::which("unshare").is_ok();
    let user = host("id", &["-un"])?.trim().to_owned();
    let home_text = home.to_str().context("the scratch path is not UTF-8")?.to_owned();
    let run = |args: &[&str], cwd: &Path| -> Result<std::process::Output> {
        let mut command = if isolated {
            let mut c = Command::new("sudo");
            c.args(["-n", "unshare", "--net", "--", "sudo", "-n", "-u", &user, "env", &format!("HOME={home_text}")]);
            c.arg(&appimage);
            c
        } else {
            let mut c = Command::new(&appimage);
            c.env("HOME", &home);
            c
        };
        command.args(args).current_dir(cwd).stdin(Stdio::null());
        Ok(command.output()?)
    };
    let out = run(&["lighter", "--version"], &dir)?;
    ensure!(
        out.status.success(),
        "the AppImage did not start through FUSE: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let version = String::from_utf8_lossy(&out.stdout).into_owned();
    verify::check_version(&version, &plan.request.version)?;
    log.push(format!(
        "FUSE mount{}: lighter --version: {}",
        if isolated { ", no network (unshare --net)" } else { " (network not isolated: no passwordless sudo)" },
        version.trim()
    ));
    let work = dir.join("v2");
    let lines = verify::convert_fixtures(&plan.request.fixtures, &work, |inputs| {
        let mut args: Vec<String> = vec!["lighter".into(), "--json".into(), "--fail-on-error".into()];
        args.extend(inputs.iter().map(|p| p.to_string_lossy().into_owned()));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = run(&args, &work)?;
        ensure!(
            out.status.success(),
            "lighter --json through FUSE exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    })?;
    log.extend(lines);
    let mounts = host("cat", &["/proc/mounts"])?;
    ensure!(!mounts.contains(&plan.file) && !mounts.contains(".mount_Lighte"), "the AppImage is still mounted");
    log.push("unmounted after exit".to_owned());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_package_runs_on_its_images() {
        let count = |kind: Kind, arch: Arch| {
            IMAGES
                .iter()
                .filter(|i| arch == Arch::X86_64 || i.arm64)
                .filter(|i| match kind {
                    Kind::Deb => i.manager == Manager::Apt,
                    Kind::Rpm => matches!(i.manager, Manager::Dnf | Manager::Zypper),
                    Kind::Tar | Kind::AppImage => true,
                })
                .count()
        };
        assert_eq!(count(Kind::Deb, Arch::X86_64), 6);
        assert_eq!(count(Kind::Rpm, Arch::Aarch64), 6);
        assert_eq!(count(Kind::Tar, Arch::X86_64), 13);
        assert_eq!(count(Kind::AppImage, Arch::Aarch64), 12, "Arch Linux has no arm64 image");
    }

    #[test]
    fn install_commands_are_the_documented_ones() {
        assert_eq!(
            Plan::install_command(Manager::Apt, "lighter-app_1.0.0-1_amd64.deb"),
            "apt-get install -y --no-install-recommends ./lighter-app_1.0.0-1_amd64.deb"
        );
        assert_eq!(
            Plan::install_command(Manager::Dnf, "x.rpm"),
            "dnf install -y --disablerepo='*' --setopt=install_weak_deps=False ./x.rpm"
        );
        assert_eq!(
            Plan::install_command(Manager::Zypper, "x.rpm"),
            "zypper --non-interactive --no-refresh install --allow-unsigned-rpm ./x.rpm"
        );
        assert_eq!(Plan::install_command(Manager::Rpm, "x.rpm"), "rpm -i --nosignature ./x.rpm");
        assert_eq!(Plan::remove_command(Manager::Apt), "apt-get purge -y lighter-app");
        assert_eq!(Plan::remove_command(Manager::Zypper), "zypper --non-interactive --no-refresh rm lighter-app");
    }

    #[test]
    fn v6_ignores_package_records_and_user_data_only() {
        assert!(ignored(Kind::Deb, "/var/lib/dpkg/status"));
        assert!(!ignored(Kind::Tar, "/var/lib/dpkg/status"));
        assert!(ignored(Kind::Tar, "/home/lighter-verify/.config/lighter/settings.toml"));
        assert!(ignored(Kind::Tar, "/home/lighter-verify/.config"));
        assert!(ignored(Kind::AppImage, "/home/lighter-verify/.local"));
        assert!(!ignored(Kind::Tar, "/home/lighter-verify/.local/share/applications/x.desktop"));
        assert!(!ignored(Kind::Deb, "/usr/lib/lighter"));
        assert!(!ignored(Kind::Deb, "/var/lib/dpkg-other"));
    }

    #[test]
    fn tar_folders_drop_the_extension() {
        assert_eq!(tar_dir("lighter-1.0.0-linux-x86_64.tar.xz"), "lighter-1.0.0-linux-x86_64");
    }
}
