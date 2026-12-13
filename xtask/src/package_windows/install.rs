//! The Windows half of `verify-install`:
//! V0-V6 for the MSI per user and per machine (with or without the `.mst`) and for the portable
//! zip.
//!
//! Per-user runs happen as a standard user: the current one when this prompt is not elevated,
//! else a temporary local account `lightertest` whose commands run as one-shot scheduled tasks.
//! Per-machine runs need an elevated prompt. Every command, for either account, goes through the
//! same PowerShell wrapper (`Start-Process` with redirected output and a time limit). Whatever a
//! run installs it removes again, and V6 compares the registry, certificate stores, packages, key
//! stores, PATH and install roots with the V0 snapshot.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

use super::{plain, powershell};
use crate::package::{AUMID, Artifact, LOCAL_CERTIFICATE_NAME, MSI_UPGRADE_CODE, PUBLISHER, SPARSE_PACKAGE, Version};
use crate::verify::{self, Mode, Report, Request, Step, StepLog};

/// The first Windows 11 build: the top-level menu needs the sparse package from here on.
const WINDOWS_11_BUILD: u32 = 22000;
/// The fallback `lighter shell install` records when Windows refuses a per-user registration
/// signed by a certificate in `CurrentUser\TrustedPeople` (CERT_E_UNTRUSTEDROOT).
const UNTRUSTED_ROOT: &str = "0x800B0109";
const TEST_USER: &str = "lightertest";
const MENU_TOP_LEVEL: &str = "top-level context menu";
const MENU_CLASSIC: &str = "classic context menu";
const INSTALL_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const SELF_TEST_TIMEOUT: Duration = Duration::from_secs(120);
/// Registry entries Windows itself keeps about programs that ran (display names of executables).
const WINDOWS_CACHES: [&str; 1] = [r"\MuiCache"];

pub fn verify(request: &Request<'_>, report: &mut Report) -> Result<()> {
    ensure!(cfg!(windows), "Windows packages are verified on Windows");
    let host = Host::probe()?;
    let (kind, msi, transform) = match request.artifact {
        Artifact::Msi(_) => (Kind::Msi, request.file.clone(), None),
        Artifact::MachineTransform(arch) => {
            let msi = request.file.with_file_name(Artifact::Msi(arch).file_name(&request.version));
            ensure!(
                msi.is_file(),
                "{} must lie next to {}, which it transforms",
                msi.display(),
                request.file.display()
            );
            (Kind::Msi, msi, Some(request.file.clone()))
        }
        Artifact::PortableZip(_) => (Kind::Zip, request.file.clone(), None),
        other => bail!("{} is not a Windows package", other.file_name(&request.version)),
    };
    if request.mode == Mode::Machine && !host.elevated {
        bail!(
            "--mode machine installs for every account and needs an elevated prompt (Run as administrator); CI runs it \
             on administrator runners"
        );
    }
    let work = request.scratch.join("work");
    std::fs::create_dir_all(&work)?;
    let actor = if request.mode == Mode::User && host.elevated {
        Actor::test_user(&work)?
    } else {
        Actor::Current { work: work.clone() }
    };
    let mut run = Run { request, host, kind, msi, transform, actor, work, install_dir: None };
    let result = run.steps(report);
    let removed = run.actor.remove();
    result.and(removed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Msi,
    Zip,
}

struct Host {
    build: u32,
    elevated: bool,
}

impl Host {
    fn probe() -> Result<Host> {
        let out = powershell(
            "(Get-ItemProperty 'HKLM:\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion').CurrentBuildNumber\n\
             ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(\
             [Security.Principal.WindowsBuiltInRole]::Administrator)",
            &[],
        )?;
        let mut lines = out.lines().map(str::trim);
        let build = lines.next().and_then(|b| b.parse().ok()).context("reading the Windows build number")?;
        let elevated = lines.next() == Some("True");
        Ok(Host { build, elevated })
    }
}

struct Run<'a> {
    request: &'a Request<'a>,
    host: Host,
    kind: Kind,
    msi: PathBuf,
    transform: Option<PathBuf>,
    actor: Actor,
    /// A folder the actor can write: copies of the package, fixtures, logs.
    work: PathBuf,
    install_dir: Option<PathBuf>,
}

impl Run<'_> {
    fn steps(&mut self, report: &mut Report) -> Result<()> {
        let before = report.step(Step::V0, |log| self.snapshot_before(log))?;
        let installed = report.step(Step::V1, |log| self.install(log));
        let mut results = Vec::new();
        if let Err(e) = installed {
            for step in [Step::V2, Step::V3, Step::V4] {
                report.skip(step, "V1 failed");
            }
            results.push(Err(e));
        } else {
            results.push(report.step(Step::V2, |log| self.run_offline(log)));
            results.push(report.step(Step::V3, |log| self.integrate(log, &before)));
            match self.request.previous.clone() {
                Some((previous, old)) => results.push(report.step(Step::V4, |log| self.upgrade(log, &previous, &old))),
                None => report.skip(Step::V4, "no --previous release to upgrade from"),
            }
        }
        results.push(report.step(Step::V5, |log| self.uninstall(log)));
        results.push(report.step(Step::V6, |log| self.leftovers(log, &before)));
        results.into_iter().collect::<Result<Vec<()>>>().map(drop)
    }

    // -----------------------------------------------------------------------------------------
    // V0

    fn snapshot_before(&mut self, log: &mut StepLog) -> Result<Snapshot> {
        let snapshot = self.probe(true, "v0")?;
        log.detail(format!(
            "Windows build {}, {} prompt, as {}",
            self.host.build,
            if self.host.elevated { "elevated" } else { "standard" },
            self.actor.describe()
        ));
        log.detail(snapshot.summary());
        let present: Vec<String> = snapshot
            .files
            .iter()
            .filter(|f| !is_user_data(f, &snapshot))
            .cloned()
            .chain(snapshot.products.iter().map(|p| format!("installed product {p}")))
            .chain(snapshot.packages.iter().map(|p| format!("package {p}")))
            .chain(snapshot.certificates.iter().filter(|c| is_ours(c)).map(|c| format!("certificate {c}")))
            .collect();
        ensure!(
            present.is_empty(),
            "Lighter is already on this PC, so the run would not start from scratch:\n  {}",
            present.join("\n  ")
        );
        Ok(snapshot)
    }

    /// The registry (exported only when `exports`), certificate stores, packages, key stores,
    /// PATH, install roots and products, for the actor and the machine.
    fn probe(&self, exports: bool, phase: &str) -> Result<Snapshot> {
        let user_dir = self.work.join(format!("probe-{phase}"));
        let machine_dir = self.request.scratch.join(format!("probe-{phase}-machine"));
        for dir in [&user_dir, &machine_dir] {
            std::fs::create_dir_all(dir)?;
        }
        let exports = if exports { "1" } else { "0" };
        let mut snapshot = Snapshot::default();
        let user = self.actor.powershell(
            USER_PROBE,
            &[
                ("LIGHTER_PROBE_DIR", plain(&user_dir).display().to_string()),
                ("LIGHTER_PROBE_EXPORTS", exports.to_owned()),
                ("LIGHTER_UPGRADE_CODE", MSI_UPGRADE_CODE.to_owned()),
            ],
        )?;
        snapshot.read(&user)?;
        let machine = powershell(
            MACHINE_PROBE,
            &[
                ("LIGHTER_PROBE_DIR", plain(&machine_dir).as_os_str()),
                ("LIGHTER_PROBE_EXPORTS", OsStr::new(exports)),
                ("LIGHTER_UPGRADE_CODE", OsStr::new(MSI_UPGRADE_CODE)),
            ],
        )?;
        snapshot.read(&machine)?;
        Ok(snapshot)
    }

    // -----------------------------------------------------------------------------------------
    // V1

    fn install(&mut self, log: &mut StepLog) -> Result<()> {
        match self.kind {
            Kind::Msi => self.install_msi(log),
            Kind::Zip => self.extract_zip(log),
        }
    }

    fn install_msi(&mut self, log: &mut StepLog) -> Result<()> {
        let msi = self.actor.readable(&self.msi)?;
        let mut properties = String::new();
        match (self.request.mode, &self.transform) {
            (Mode::Machine, Some(mst)) => {
                let mst = self.actor.readable(mst)?;
                write!(properties, " TRANSFORMS=\"{}\"", mst.display())?;
            }
            (Mode::Machine, None) => properties.push_str(" ALLUSERS=1"),
            (Mode::User, _) => {}
        }
        let msi_log = self.work.join("install.log");
        let line = format!("/i \"{}\" /qn /l*v \"{}\"{properties}", msi.display(), plain(&msi_log).display());
        log.detail(format!("msiexec {line}"));
        let out = self.actor.run("msiexec.exe", &line, None, &[], INSTALL_TIMEOUT)?;
        ensure!(out.code == Some(0), "msiexec /i {} (log: {})", msiexec_result(out.code), msi_log.display());

        let now = self.probe(false, "v1")?;
        let version = self.request.version.msi()?;
        let products: Vec<&String> = now.products.iter().collect();
        let assignment = if self.request.mode == Mode::Machine { "1" } else { "0" };
        ensure!(
            products.len() == 1 && products[0].ends_with(&format!("|{assignment}|{version}")),
            "expected one {} installation of Lighter {version}, found {products:?}",
            if assignment == "1" { "per-machine" } else { "per-user" }
        );
        let expected = match self.request.mode {
            Mode::User => Path::new(&now.local_app_data).join(r"Programs\Lighter"),
            Mode::Machine => Path::new(&now.program_files).join("Lighter"),
        };
        ensure!(expected.join("lighter.exe").is_file(), "{} holds no lighter.exe", expected.display());
        let msi_text = read_log(&msi_log)?;
        let all_users = msi_property(&msi_text, "ALLUSERS").unwrap_or_default();
        match self.request.mode {
            Mode::User => {
                ensure!(all_users.is_empty(), "the per-user install ran with ALLUSERS={all_users}");
                log.detail(format!(
                    "installed for {} only, without elevation, to {}",
                    self.actor.describe(),
                    expected.display()
                ));
            }
            Mode::Machine => {
                ensure!(all_users == "1", "the per-machine install ran with ALLUSERS={all_users:?}");
                log.detail(format!("installed for every account to {}", expected.display()));
            }
        }
        log.detail(format!("product {}", products[0]));
        self.install_dir = Some(expected);
        Ok(())
    }

    fn extract_zip(&mut self, log: &mut StepLog) -> Result<()> {
        let zip = self.actor.readable(&self.msi)?;
        let name = self.msi.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        let dir = self.work.join(&name);
        self.actor.powershell(
            "$ErrorActionPreference = 'Stop'\nExpand-Archive -LiteralPath $env:LIGHTER_ZIP -DestinationPath $env:LIGHTER_DIR -Force",
            &[("LIGHTER_ZIP", zip.display().to_string()), ("LIGHTER_DIR", plain(&dir).display().to_string())],
        )?;
        ensure!(dir.join("lighter.exe").is_file(), "the zip holds no lighter.exe at its root");
        ensure!(dir.join(super::portable::README).is_file(), "the zip holds no {}", super::portable::README);
        let channel = std::fs::read_to_string(dir.join(crate::package::CHANNEL_FILE)).unwrap_or_default();
        ensure!(channel.trim() == "zip", "the channel file says {:?}, not zip", channel.trim());
        log.detail(format!("extracted by {} to {}", self.actor.describe(), dir.display()));
        self.install_dir = Some(dir);
        Ok(())
    }

    fn dir(&self) -> Result<&Path> {
        self.install_dir.as_deref().context("nothing was installed")
    }

    // -----------------------------------------------------------------------------------------
    // V2

    fn run_offline(&mut self, log: &mut StepLog) -> Result<()> {
        let dir = self.dir()?.to_path_buf();
        let firewall = if self.host.elevated {
            Some(Firewall::block(&dir, &self.request.scratch.join("firewall.json"))?)
        } else {
            log.detail("outbound network not blocked: firewall rules need an elevated prompt (CI blocks it)");
            None
        };
        let result = self.run_offline_checks(log, &dir);
        match firewall {
            Some(firewall) => result.and(firewall.restore()),
            None => result,
        }
    }

    fn run_offline_checks(&self, log: &mut StepLog, dir: &Path) -> Result<()> {
        let mut env = self.isolated_env("v2")?;
        let lighter = match self.kind {
            Kind::Msi => {
                if let Some(path) = self.registry_path()? {
                    env.push(("PATH", path));
                }
                let found = self.actor.run("where.exe", "lighter", None, &env, COMMAND_TIMEOUT)?;
                let first = found.stdout.lines().next().unwrap_or_default().trim().to_owned();
                ensure!(
                    found.code == Some(0) && same_path(Path::new(&first), &dir.join("lighter.exe")),
                    "PATH from the registry finds {first:?} for `lighter`, not {}",
                    dir.join("lighter.exe").display()
                );
                log.detail(format!("PATH from the registry finds {first}"));
                "lighter.exe".to_owned()
            }
            Kind::Zip => plain(&dir.join("lighter.exe")).display().to_string(),
        };
        let version = self.actor.run(&lighter, "--version", None, &env, COMMAND_TIMEOUT)?;
        ensure!(version.code == Some(0), "lighter --version {}: {}", exit_text(version.code), version.stderr.trim());
        verify::check_version(&version.stdout, &self.request.version)?;
        log.detail(format!("lighter --version: {}", version.stdout.trim()));

        let fixtures = self.work.join("v2-fixtures");
        let lines = verify::convert_fixtures(&self.request.fixtures, &fixtures, |inputs| {
            let mut args = vec!["--json".to_owned(), "--fail-on-error".to_owned()];
            args.extend(inputs.iter().map(|p| plain(p).display().to_string()));
            let out = self.actor.run(&lighter, &command_line(&args), None, &env, COMMAND_TIMEOUT)?;
            ensure!(
                out.code == Some(0),
                "lighter --json --fail-on-error {}: {}",
                exit_text(out.code),
                out.stderr.trim()
            );
            Ok(out.stdout)
        })?;
        for line in lines {
            log.detail(line);
        }
        self.self_test(log, dir, &env)
    }

    /// `lighter-app --self-test` renders one offscreen frame, or reports that there is no GPU,
    /// and exits 0 (W9). A build without the flag would open its window instead, so the flag is
    /// looked for in the executable before anything runs.
    fn self_test(&self, log: &mut StepLog, dir: &Path, env: &[(&str, String)]) -> Result<()> {
        let app = dir.join("lighter-app.exe");
        let bytes = std::fs::read(&app).with_context(|| format!("reading {}", app.display()))?;
        ensure!(
            bytes.windows(b"--self-test".len()).any(|w| w == b"--self-test"),
            "{} has no --self-test, so the app could not be checked without opening its window",
            app.display()
        );
        let out = self.actor.run(&plain(&app).display().to_string(), "--self-test", None, env, SELF_TEST_TIMEOUT)?;
        ensure!(out.code == Some(0), "lighter-app --self-test {}: {}", exit_text(out.code), out.stderr.trim());
        log.detail(format!("lighter-app --self-test: {}", out.stdout.lines().next().unwrap_or("exit 0").trim()));
        Ok(())
    }

    /// Lighter's own folders for the commands under test, inside the work folder, so the person's
    /// settings neither change the results nor see the test.
    fn isolated_env(&self, name: &str) -> Result<Vec<(&'static str, String)>> {
        let home = self.work.join(format!("{name}-home"));
        let mut env = Vec::new();
        for (key, sub) in
            [("LIGHTER_CONFIG_DIR", "config"), ("LIGHTER_DATA_DIR", "data"), ("LIGHTER_CACHE_DIR", "cache")]
        {
            std::fs::create_dir_all(home.join(sub))?;
            env.push((key, plain(&home.join(sub)).display().to_string()));
        }
        Ok(env)
    }

    /// PATH as a new logon gets it (machine, then user), for the current account; a test account's
    /// task already starts with it.
    fn registry_path(&self) -> Result<Option<String>> {
        if matches!(self.actor, Actor::TestUser(_)) {
            return Ok(None);
        }
        let out = powershell(
            "$m = (Get-Item 'HKLM:\\SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Environment').GetValue('Path')\n\
             $u = (Get-Item 'HKCU:\\Environment').GetValue('Path')\n\
             (@($m, $u) | Where-Object { $_ }) -join ';'",
            &[],
        )?;
        Ok(Some(out.trim().to_owned()))
    }

    // -----------------------------------------------------------------------------------------
    // V3

    fn integrate(&mut self, log: &mut StepLog, before: &Snapshot) -> Result<()> {
        let dir = self.dir()?.to_path_buf();
        let lighter = plain(&dir.join("lighter.exe")).display().to_string();
        if self.kind == Kind::Zip {
            let out = self.actor.run(&lighter, "shell install", Some(&dir), &[], COMMAND_TIMEOUT)?;
            ensure!(
                out.code == Some(1) && out.stderr.contains("portable edition"),
                "portable registration must be refused"
            );
            let status = self.status(&lighter)?;
            ensure!(status.menu == "not installed", "unexpected menu: {}", status.menu);
            let now = self.probe(false, "v3")?;
            ensure!(
                now.packages == before.packages && now.certificates == before.certificates,
                "portable app changed shell integration"
            );
            log.detail("Portable edition left Explorer unchanged");
            return Ok(());
        }
        let status = self.status(&lighter)?;
        for line in &status.lines {
            log.detail(format!("status: {line}"));
        }
        let now = self.probe(false, "v3")?;
        self.check_menu(log, &status, before, &now, &dir)?;
        self.check_install_record(log, &dir)?;
        if self.request.mode == Mode::Machine {
            self.check_users_writable_refused(log, &dir)?;
        }
        self.run_verb(log, &dir)
    }

    fn status(&self, lighter: &str) -> Result<Status> {
        let out = self.actor.run(lighter, "shell status", None, &[], COMMAND_TIMEOUT)?;
        ensure!(out.code == Some(0), "lighter shell status {}: {}", exit_text(out.code), out.stderr.trim());
        Ok(Status::parse(&out.stdout))
    }

    fn check_menu(
        &self,
        log: &mut StepLog,
        status: &Status,
        before: &Snapshot,
        now: &Snapshot,
        dir: &Path,
    ) -> Result<()> {
        let added_certs: Vec<&String> =
            now.certificates.difference(&before.certificates).filter(|c| is_ours(c)).collect();
        let new_keys: Vec<&String> = now.keys.difference(&before.keys).collect();
        ensure!(new_keys.is_empty(), "new private keys appeared: {new_keys:?}");
        let in_store = |store: &str| added_certs.iter().filter(|c| c.starts_with(&format!("{store}|"))).count();
        let marker_store = match self.request.mode {
            Mode::User => r"CurrentUser\TrustedPeople",
            Mode::Machine => r"LocalMachine\TrustedPeople",
        };
        let package = now.packages.iter().find(|p| p.contains(&format!("|{SPARSE_PACKAGE}_")));
        let machine = self.request.mode == Mode::Machine;

        if self.host.build >= WINDOWS_11_BUILD && status.menu == MENU_TOP_LEVEL {
            let (family, version, location) = status.package.clone().context("the status names no package")?;
            ensure!(family.starts_with(SPARSE_PACKAGE), "the status names package {family}");
            let msix = self.request.version.msix()?;
            ensure!(version == msix, "the registered package is version {version}, not {msix}");
            ensure!(
                same_path(Path::new(&location), dir),
                "the package's external location is {location}, not {}",
                dir.display()
            );
            ensure!(
                added_certs.len() == 1 && in_store(marker_store) == 1,
                "expected exactly one {LOCAL_CERTIFICATE_NAME:?} certificate, in {marker_store}; found {added_certs:?}"
            );
            ensure!(package.is_some(), "Get-AppxPackage does not list {SPARSE_PACKAGE} for {}", self.actor.describe());
            if machine {
                ensure!(
                    now.packages.iter().any(|p| p.starts_with("provisioned|") && p.contains(SPARSE_PACKAGE)),
                    "{SPARSE_PACKAGE} is not provisioned for every account"
                );
            }
            log.detail(format!(
                "top-level menu through {family} {version} at {location}; certificate in {marker_store}"
            ));
        } else {
            let fallback = status.fallback.join("; ");
            if self.host.build >= WINDOWS_11_BUILD {
                // Windows refuses a per-user registration whose signer is trusted only in the
                // user's own TrustedPeople store on some builds; the classic menu is the
                // documented fallback. Every other reason is a failure.
                ensure!(
                    !machine && status.menu == MENU_CLASSIC && fallback.contains(UNTRUSTED_ROOT),
                    "expected the top-level menu on Windows build {}; the status says {:?}{}",
                    self.host.build,
                    status.menu,
                    if fallback.is_empty() { String::new() } else { format!(" because {fallback}") }
                );
                log.detail(format!(
                    "Windows build {} refused the per-user package registration ({UNTRUSTED_ROOT}), so Make Lighter is in \
                     the classic menu, as documented",
                    self.host.build
                ));
            } else {
                ensure!(
                    status.menu == MENU_CLASSIC,
                    "expected the classic menu on Windows build {}; the status says {:?}",
                    self.host.build,
                    status.menu
                );
            }
            ensure!(added_certs.is_empty(), "the classic menu needs no certificate, yet these remain: {added_certs:?}");
            ensure!(package.is_none(), "a package is registered although the menu is classic: {package:?}");
            let wanted = if machine { "files and folders for every account" } else { "files and folders" };
            ensure!(
                status.classic.iter().any(|c| c == wanted),
                "the classic verbs are not registered ({:?})",
                status.classic
            );
        }
        let publisher = format!("|CN={PUBLISHER}|");
        let in_my: Vec<&&String> =
            added_certs.iter().filter(|c| c.contains(r"\My|") && c.contains(&publisher)).collect();
        ensure!(in_my.is_empty(), "a certificate with the publisher subject is in a My store: {in_my:?}");
        Ok(())
    }

    /// `HKMU\Software\Lighter\Install` and the installer's Start Menu shortcut.
    fn check_install_record(&self, log: &mut StepLog, dir: &Path) -> Result<()> {
        let machine = self.request.mode == Mode::Machine;
        let out = self.actor.powershell(
            RECORD_PROBE,
            &[(
                "LIGHTER_KEY",
                if machine { r"HKLM:\Software\Lighter\Install" } else { r"HKCU:\Software\Lighter\Install" }.to_owned(),
            )],
        )?;
        let value = |name: &str| {
            out.lines().find_map(|l| l.strip_prefix(&format!("{name}\t"))).map(str::trim).unwrap_or_default().to_owned()
        };
        let channel = if self.transform.is_some() { "gpo" } else { "msi" };
        let scope = if machine { "machine" } else { "user" };
        ensure!(same_path(Path::new(&value("Dir")), dir), "Install\\Dir is {:?}, not {}", value("Dir"), dir.display());
        ensure!(value("Scope") == scope, "Install\\Scope is {:?}, not {scope}", value("Scope"));
        ensure!(value("Channel") == channel, "Install\\Channel is {:?}, not {channel}", value("Channel"));
        let version = self.request.version.msi()?;
        ensure!(value("Version") == version, "Install\\Version is {:?}, not {version}", value("Version"));
        log.detail(format!("Install record: Dir, Scope {scope}, Channel {channel}, Version {version}"));
        self.check_shortcut(log, dir, machine)
    }

    fn check_shortcut(&self, log: &mut StepLog, dir: &Path, machine: bool) -> Result<()> {
        let folder = if machine { "CommonPrograms" } else { "Programs" };
        let out = self.actor.powershell(SHORTCUT_PROBE, &[("LIGHTER_FOLDER", folder.to_owned())])?;
        let value = |name: &str| {
            out.lines().find_map(|l| l.strip_prefix(&format!("{name}\t"))).map(str::trim).unwrap_or_default()
        };
        ensure!(!value("Target").is_empty(), "there is no Lighter.lnk in the Start Menu ({folder})");
        ensure!(
            same_path(Path::new(value("Target")), &dir.join("lighter-app.exe")),
            "Lighter.lnk points to {:?}",
            value("Target")
        );
        ensure!(value("Aumid") == AUMID, "Lighter.lnk has AppUserModel.ID {:?}, not {AUMID}", value("Aumid"));
        log.detail(format!("Start Menu {}: lighter-app.exe, AppUserModel.ID {AUMID}", value("Shortcut")));
        Ok(())
    }

    /// `--all-users` provisions a DLL into every account's Explorer, so it must refuse a copy in a
    /// folder that `Users` can write.
    fn check_users_writable_refused(&self, log: &mut StepLog, dir: &Path) -> Result<()> {
        let copy = self.request.scratch.join("users-writable");
        std::fs::create_dir_all(&copy)?;
        for file in ["lighter.exe", "lighter_shell_ext.dll", crate::sign::windows::MSIX_NAME] {
            std::fs::copy(dir.join(file), copy.join(file)).with_context(|| format!("copying {file}"))?;
        }
        powershell(
            "$ErrorActionPreference = 'Stop'\n& icacls.exe $env:LIGHTER_DIR /grant '*S-1-5-32-545:(OI)(CI)M' | Out-Null\n\
             if ($LASTEXITCODE -ne 0) { throw 'icacls failed' }",
            &[("LIGHTER_DIR", plain(&copy).as_os_str())],
        )?;
        let out = self.actor.run(
            &plain(&copy.join("lighter.exe")).display().to_string(),
            "shell install --all-users --quiet",
            None,
            &[],
            COMMAND_TIMEOUT,
        );
        let provisioned = self.probe(false, "v3-refused")?;
        let _ = std::fs::remove_dir_all(&copy);
        let out = out?;
        ensure!(out.code == Some(1), "shell install --all-users from a Users-writable folder {}", exit_text(out.code));
        ensure!(
            !provisioned.packages.iter().any(|p| p.contains(&plain(&copy).display().to_string())),
            "a package from the Users-writable folder was registered"
        );
        log.detail(format!(
            "--all-users refused a Users-writable copy: {}",
            out.stderr.lines().next().unwrap_or_default().trim()
        ));
        Ok(())
    }

    /// The command line the menu entry starts, on fresh copies of the fixtures (`--json` and
    /// `--no-toast` added so the result can be read and the desktop stays quiet).
    fn run_verb(&self, log: &mut StepLog, dir: &Path) -> Result<()> {
        let env = self.isolated_env("v3")?;
        let copies = self.work.join("v3-verb");
        let list = self.work.join("v3-verb.list");
        let lines = verify::convert_fixtures(&self.request.fixtures, &copies, |inputs| {
            let text: String = inputs.iter().map(|p| format!("{}\n", plain(p).display())).collect();
            std::fs::write(&list, text)?;
            let args = [
                "--from-list".to_owned(),
                plain(&list).display().to_string(),
                "--mode".to_owned(),
                "instant".to_owned(),
                "--json".to_owned(),
                "--no-toast".to_owned(),
            ];
            let out = self.actor.run(
                &plain(&dir.join("lighter.exe")).display().to_string(),
                &command_line(&args),
                Some(dir),
                &env,
                COMMAND_TIMEOUT,
            )?;
            ensure!(out.code == Some(0), "lighter --from-list {}: {}", exit_text(out.code), out.stderr.trim());
            Ok(out.stdout)
        })?;
        log.detail("the menu's command line (--from-list <list> --mode instant):");
        for line in lines {
            log.detail(format!("  {line}"));
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // V4

    fn upgrade(&mut self, log: &mut StepLog, previous: &Path, old: &Version) -> Result<()> {
        let dir = self.dir()?.to_path_buf();
        match self.kind {
            Kind::Msi => {
                self.uninstall_msi(log)?;
                let mut properties = String::new();
                if self.request.mode == Mode::Machine {
                    properties.push_str(" ALLUSERS=1");
                }
                for (package, what) in
                    [(previous.to_path_buf(), old.to_string()), (self.msi.clone(), self.request.version.to_string())]
                {
                    let package = self.actor.readable(&package)?;
                    let msi_log = self.work.join(format!("upgrade-{what}.log"));
                    let line =
                        format!("/i \"{}\" /qn /l*v \"{}\"{properties}", package.display(), plain(&msi_log).display());
                    let out = self.actor.run("msiexec.exe", &line, None, &[], INSTALL_TIMEOUT)?;
                    ensure!(
                        out.code == Some(0),
                        "installing {what}: msiexec {} (log: {})",
                        msiexec_result(out.code),
                        msi_log.display()
                    );
                    log.detail(format!("installed {what}"));
                }
                let now = self.probe(false, "v4")?;
                let version = self.request.version.msi()?;
                ensure!(
                    now.products.len() == 1 && now.products.iter().all(|p| p.ends_with(&format!("|{version}"))),
                    "after the upgrade: {:?}",
                    now.products
                );
            }
            Kind::Zip => {
                for (zip, what) in
                    [(previous.to_path_buf(), old.to_string()), (self.msi.clone(), self.request.version.to_string())]
                {
                    let zip = self.actor.readable(&zip)?;
                    self.actor.powershell(
                        "$ErrorActionPreference = 'Stop'\nif (Test-Path -LiteralPath $env:LIGHTER_DIR) { Remove-Item -LiteralPath $env:LIGHTER_DIR -Recurse -Force }\n\
                         Expand-Archive -LiteralPath $env:LIGHTER_ZIP -DestinationPath $env:LIGHTER_DIR -Force",
                        &[("LIGHTER_ZIP", zip.display().to_string()), ("LIGHTER_DIR", plain(&dir).display().to_string())],
                    )?;
                    log.detail(format!("extracted portable version {what}"));
                }
                let status = self.status(&plain(&dir.join("lighter.exe")).display().to_string())?;
                ensure!(status.menu == "not installed", "unexpected menu: {}", status.menu);
                return Ok(());
            }
        }
        let status = self.status(&plain(&dir.join("lighter.exe")).display().to_string())?;
        let now = self.probe(false, "v4-status")?;
        let markers = now.certificates.iter().filter(|c| c.contains(&format!("|{LOCAL_CERTIFICATE_NAME}|"))).count();
        if status.menu == MENU_TOP_LEVEL {
            let (_, version, _) = status.package.clone().context("the status names no package")?;
            let msix = self.request.version.msix()?;
            ensure!(version == msix, "after the upgrade the package is {version}, not {msix}");
            ensure!(markers == 1, "after the upgrade {markers} marker certificates exist, not one");
            log.detail(format!("one installation at {}, package {version}, one certificate", self.request.version));
        } else {
            ensure!(markers == 0, "the classic menu after the upgrade, yet {markers} marker certificates exist");
            log.detail(format!("one installation at {}, classic menu, no certificate", self.request.version));
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // V5

    fn uninstall(&mut self, log: &mut StepLog) -> Result<()> {
        match self.kind {
            Kind::Msi => self.uninstall_msi(log),
            Kind::Zip => {
                let Some(dir) = self.install_dir.clone() else {
                    log.detail("nothing was extracted");
                    return Ok(());
                };
                self.actor.powershell(
                    "$ErrorActionPreference = 'Stop'\nRemove-Item -LiteralPath $env:LIGHTER_DIR -Recurse -Force",
                    &[("LIGHTER_DIR", plain(&dir).display().to_string())],
                )?;
                ensure!(!dir.exists(), "{} could not be deleted", dir.display());
                log.detail(format!("deleted {}", dir.display()));
                Ok(())
            }
        }
    }

    fn uninstall_msi(&self, log: &mut StepLog) -> Result<()> {
        let code = product_code(&self.msi)?;
        let installed = self.probe(false, "v5")?;
        if !installed.products.iter().any(|p| p.starts_with(&format!("{code}|"))) {
            log.detail(format!("{code} is not installed"));
            return Ok(());
        }
        let msi_log = self.work.join("uninstall.log");
        let line = format!("/x {code} /qn /l*v \"{}\"", plain(&msi_log).display());
        let out = self.actor.run("msiexec.exe", &line, None, &[], INSTALL_TIMEOUT)?;
        ensure!(out.code == Some(0), "msiexec /x {} (log: {})", msiexec_result(out.code), msi_log.display());
        log.detail(format!("msiexec {line}: exit 0"));
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // V6

    fn leftovers(&self, log: &mut StepLog, before: &Snapshot) -> Result<()> {
        let after = self.probe(true, "v6")?;
        let mut problems = Vec::new();
        let mut allowed = Vec::new();
        let mut compare =
            |what: &str, before: &BTreeSet<String>, after: &BTreeSet<String>, keep: &dyn Fn(&str) -> bool| {
                for added in after.difference(before) {
                    if keep(added) {
                        allowed.push(format!("{what} added: {added}"));
                    } else {
                        problems.push(format!("{what} added: {added}"));
                    }
                }
                for removed in before.difference(after) {
                    if keep(removed) {
                        allowed.push(format!("{what} gone: {removed}"));
                    } else {
                        problems.push(format!("{what} gone: {removed}"));
                    }
                }
            };
        compare("registry", &before.registry, &after.registry, &|e| WINDOWS_CACHES.iter().any(|c| e.contains(c)));
        compare("certificate", &before.certificates, &after.certificates, &|c| !is_ours(c));
        compare("package", &before.packages, &after.packages, &|_| false);
        compare("product", &before.products, &after.products, &|_| false);
        compare("private key", &before.keys, &after.keys, &|_| false);
        compare("file", &before.files, &after.files, &|f| is_user_data(f, &after));
        if before.user_path != after.user_path {
            problems.push(format!("the user PATH changed: {:?} -> {:?}", before.user_path, after.user_path));
        }
        if before.machine_path != after.machine_path {
            problems.push(format!("the system PATH changed: {:?} -> {:?}", before.machine_path, after.machine_path));
        }
        for line in &allowed {
            log.detail(format!("allowed: {line}"));
        }
        log.detail(after.summary());
        ensure!(problems.is_empty(), "left behind:\n  {}", problems.join("\n  "));
        log.detail(
            "nothing left behind: registry, certificate stores, packages, keys, PATH and install roots match V0",
        );
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Snapshots

/// What V0 and V6 compare. Sets of text lines, so differences print as they are.
#[derive(Debug, Default, Clone)]
struct Snapshot {
    /// Exported registry entries (`<key> <value line>`, or the key) that mention Lighter.
    registry: BTreeSet<String>,
    /// `<store>|<thumbprint>|<subject>|<friendly name>|<has private key>`
    certificates: BTreeSet<String>,
    /// `user|…`, `all|…` and `provisioned|…` package lines.
    packages: BTreeSet<String>,
    /// `<product code>|<assignment: 0 user, 1 machine>|<version>`
    products: BTreeSet<String>,
    /// Private key files in the user's and the machine's key stores.
    keys: BTreeSet<String>,
    /// Install roots, shortcuts and Lighter's data folders that exist.
    files: BTreeSet<String>,
    user_path: String,
    machine_path: String,
    local_app_data: String,
    app_data: String,
    program_files: String,
    /// Key stores this account cannot list.
    unreadable: BTreeSet<String>,
}

impl Snapshot {
    fn read(&mut self, probe: &str) -> Result<()> {
        for line in probe.lines() {
            let Some((kind, value)) = line.trim_end_matches('\r').split_once('\t') else { continue };
            let value = value.to_owned();
            match kind {
                "reg" => {
                    let bytes = std::fs::read(&value).with_context(|| format!("reading the export {value}"))?;
                    self.registry.extend(registry_entries(&bytes));
                }
                "cert" => {
                    self.certificates.insert(value);
                }
                "appx" => {
                    self.packages.insert(value);
                }
                "product" => {
                    self.products.insert(value);
                }
                "key" => {
                    self.keys.insert(value);
                }
                "file" => {
                    self.files.insert(value);
                }
                "unreadable" => {
                    self.unreadable.insert(value);
                }
                "path" => self.user_path = value,
                "machinepath" => self.machine_path = value,
                "localappdata" => self.local_app_data = value,
                "appdata" => self.app_data = value,
                "programfiles" => self.program_files = value,
                _ => {}
            }
        }
        Ok(())
    }

    fn summary(&self) -> String {
        format!(
            "{} Lighter registry entries, {} certificates, {} Lighter packages, {} products, {} key files{}",
            self.registry.len(),
            self.certificates.len(),
            self.packages.len(),
            self.products.len(),
            self.keys.len(),
            if self.unreadable.is_empty() {
                String::new()
            } else {
                format!(" ({} key stores need an elevated prompt to list)", self.unreadable.len())
            }
        )
    }
}

/// Lighter's own data folders, which may outlive it.
fn is_user_data(path: &str, snapshot: &Snapshot) -> bool {
    [&snapshot.local_app_data, &snapshot.app_data]
        .iter()
        .filter(|root| !root.is_empty())
        .any(|root| starts_with_path(Path::new(path), &Path::new(root).join("Lighter")))
}

/// A certificate Lighter could have made: the marker friendly name or the publisher subject.
fn is_ours(certificate: &str) -> bool {
    let fields: Vec<&str> = certificate.split('|').collect();
    fields.get(2).is_some_and(|s| *s == format!("CN={PUBLISHER}")) || fields.get(3) == Some(&LOCAL_CERTIFICATE_NAME)
}

/// The entries of a `reg export` file that mention Lighter, each as `<key> <value line>` (or the
/// key alone), continuation lines joined.
fn registry_entries(bytes: &[u8]) -> BTreeSet<String> {
    let text = if bytes.starts_with(&[0xff, 0xfe]) {
        let units: Vec<u16> = bytes[2..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    let mentions = |s: &str| s.to_ascii_lowercase().contains("lighter");
    let mut out = BTreeSet::new();
    let mut key = String::new();
    let mut entry = String::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if entry.is_empty() {
            entry.push_str(line);
        } else {
            entry.push_str(line.trim_start());
        }
        if entry.ends_with('\\') && !entry.starts_with('[') {
            entry.pop();
            continue;
        }
        let complete = std::mem::take(&mut entry);
        if let Some(name) = complete.strip_prefix('[').and_then(|k| k.strip_suffix(']')) {
            key = name.to_owned();
            if mentions(&key) {
                out.insert(key.clone());
            }
        } else if !complete.trim().is_empty()
            && !complete.starts_with("Windows Registry Editor")
            && (mentions(&key) || mentions(&complete))
        {
            out.insert(format!("{key} {complete}"));
        }
    }
    out
}

/// The user-scope probe, run as the account under test. Output: `<kind>\t<value>` lines.
const USER_PROBE: &str = r#"
$ErrorActionPreference = 'Stop'
$dir = $env:LIGHTER_PROBE_DIR
if ($env:LIGHTER_PROBE_EXPORTS -eq '1') {
    foreach ($key in 'HKCU\Software\Classes', 'HKCU\Software\Lighter', 'HKCU\Environment', 'HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall') {
        $file = Join-Path $dir (($key -replace '[\\ ]', '_') + '.reg')
        & cmd.exe /d /c "reg.exe export `"$key`" `"$file`" /y >nul 2>nul"
        if (Test-Path -LiteralPath $file) { "reg`t$file" }
    }
}
$local = [Environment]::GetFolderPath('LocalApplicationData')
$roaming = [Environment]::GetFolderPath('ApplicationData')
"localappdata`t$local"
"appdata`t$roaming"
"path`t" + (Get-Item 'HKCU:\Environment').GetValue('Path', '', 'DoNotExpandEnvironmentNames')
foreach ($store in 'TrustedPeople', 'My', 'Root') {
    Get-ChildItem -LiteralPath "Cert:\CurrentUser\$store" | ForEach-Object { "cert`tCurrentUser\$store|$($_.Thumbprint)|$($_.Subject)|$($_.FriendlyName)|$($_.HasPrivateKey)" }
}
Get-AppxPackage -Name 'Lighter*' | ForEach-Object { "appx`tuser|$($_.PackageFullName)|$($_.InstallLocation)" }
$installer = New-Object -ComObject WindowsInstaller.Installer
foreach ($code in @($installer.RelatedProducts($env:LIGHTER_UPGRADE_CODE))) {
    "product`t$code|" + $installer.ProductInfo($code, 'AssignmentType') + '|' + $installer.ProductInfo($code, 'VersionString')
}
$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
foreach ($keys in (Join-Path $roaming 'Microsoft\Crypto\Keys'), (Join-Path $roaming "Microsoft\Crypto\RSA\$sid")) {
    if (Test-Path -LiteralPath $keys) { Get-ChildItem -LiteralPath $keys -Force -File | ForEach-Object { "key`t$($_.FullName)" } }
}
foreach ($path in (Join-Path $local 'Programs\Lighter'), (Join-Path ([Environment]::GetFolderPath('Programs')) 'Lighter.lnk'),
        (Join-Path ([Environment]::GetFolderPath('DesktopDirectory')) 'Lighter.lnk'), (Join-Path $local 'Lighter'), (Join-Path $roaming 'Lighter')) {
    if (Test-Path -LiteralPath $path) { "file`t$path" }
}
"#;

/// The machine-scope probe, run by this process (some stores need an elevated prompt).
const MACHINE_PROBE: &str = r#"
$ErrorActionPreference = 'Stop'
$dir = $env:LIGHTER_PROBE_DIR
if ($env:LIGHTER_PROBE_EXPORTS -eq '1') {
    foreach ($key in 'HKLM\Software\Classes', 'HKLM\Software\Lighter', 'HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment', 'HKLM\Software\Microsoft\Windows\CurrentVersion\Uninstall') {
        $file = Join-Path $dir (($key -replace '[\\ ]', '_') + '.reg')
        & cmd.exe /d /c "reg.exe export `"$key`" `"$file`" /y >nul 2>nul"
        if (Test-Path -LiteralPath $file) { "reg`t$file" }
    }
}
"programfiles`t$env:ProgramW6432"
"machinepath`t" + (Get-Item 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Environment').GetValue('Path', '', 'DoNotExpandEnvironmentNames')
foreach ($store in 'TrustedPeople', 'My', 'Root') {
    Get-ChildItem -LiteralPath "Cert:\LocalMachine\$store" | ForEach-Object { "cert`tLocalMachine\$store|$($_.Thumbprint)|$($_.Subject)|$($_.FriendlyName)|$($_.HasPrivateKey)" }
}
$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if ($admin) {
    Get-AppxPackage -AllUsers -Name 'Lighter*' | ForEach-Object { "appx`tall|$($_.PackageFullName)|$($_.InstallLocation)" }
    Get-AppxProvisionedPackage -Online | Where-Object { $_.DisplayName -like 'Lighter*' } | ForEach-Object { "appx`tprovisioned|$($_.PackageName)" }
}
foreach ($keys in "$env:ProgramData\Microsoft\Crypto\Keys", "$env:ProgramData\Microsoft\Crypto\RSA\MachineKeys", "$env:ProgramData\Microsoft\Crypto\SystemKeys",
        "$env:SystemRoot\System32\config\systemprofile\AppData\Roaming\Microsoft\Crypto\Keys") {
    try { Get-ChildItem -LiteralPath $keys -Force -File -ErrorAction Stop | ForEach-Object { "key`t$($_.FullName)" } } catch { "unreadable`t$keys" }
}
foreach ($path in (Join-Path $env:ProgramW6432 'Lighter'), (Join-Path ([Environment]::GetFolderPath('CommonPrograms')) 'Lighter.lnk'),
        (Join-Path ([Environment]::GetFolderPath('CommonDesktopDirectory')) 'Lighter.lnk'), (Join-Path $env:ProgramData 'Lighter')) {
    if (Test-Path -LiteralPath $path) { "file`t$path" }
}
"#;

/// `Software\Lighter\Install` under the hive in `LIGHTER_KEY`.
const RECORD_PROBE: &str = r#"
$ErrorActionPreference = 'Stop'
$record = Get-ItemProperty -LiteralPath $env:LIGHTER_KEY
foreach ($name in 'Dir', 'Scope', 'Channel', 'Version') { "$name`t" + $record.$name }
"#;

/// The Start Menu shortcut in the known folder `LIGHTER_FOLDER`: target and AppUserModel.ID.
const SHORTCUT_PROBE: &str = r#"
$ErrorActionPreference = 'Stop'
$folder = [Environment]::GetFolderPath($env:LIGHTER_FOLDER)
$lnk = Join-Path $folder 'Lighter.lnk'
"Shortcut`t$lnk"
if (Test-Path -LiteralPath $lnk) {
    "Target`t" + (New-Object -ComObject WScript.Shell).CreateShortcut($lnk).TargetPath
    $item = (New-Object -ComObject Shell.Application).NameSpace($folder).ParseName('Lighter.lnk')
    "Aumid`t" + $item.ExtendedProperty('System.AppUserModel.ID')
}
"#;

// ---------------------------------------------------------------------------------------------
// `lighter shell status`

#[derive(Debug, Default)]
struct Status {
    lines: Vec<String>,
    menu: String,
    /// Family, version and external location of the registered package.
    package: Option<(String, String, String)>,
    fallback: Vec<String>,
    classic: Vec<String>,
}

impl Status {
    fn parse(text: &str) -> Status {
        let mut status = Status::default();
        for line in text.lines().map(str::trim_end).filter(|l| !l.is_empty()) {
            status.lines.push(line.to_owned());
            let (label, rest) = line.split_once(' ').map_or((line, ""), |(l, r)| (l, r.trim()));
            match label {
                "Menu" => status.menu = rest.to_owned(),
                "Package" if rest != "not registered" => {
                    let (identity, location) = rest.split_once(" \u{2192} ").unwrap_or((rest, ""));
                    let (family, version) = identity.split_once(' ').unwrap_or((identity, ""));
                    let version = version.split_whitespace().next().unwrap_or_default();
                    status.package = Some((family.to_owned(), version.to_owned(), location.to_owned()));
                }
                "Fallback" => status.fallback.push(rest.trim_start_matches("classic menu because ").to_owned()),
                "Classic" => status.classic.push(rest.to_owned()),
                _ => {}
            }
        }
        status
    }
}

// ---------------------------------------------------------------------------------------------
// Running commands as the account under test

/// What a command printed and how it ended (`None`: killed at the time limit).
struct Exec {
    code: Option<i64>,
    stdout: String,
    stderr: String,
}

enum Actor {
    /// This process's own account (not elevated for per-user runs); `work` holds the command
    /// files.
    Current {
        work: PathBuf,
    },
    TestUser(TestUser),
}

struct TestUser {
    sid: String,
    password: String,
    work: PathBuf,
}

/// A number for unique file and task names within one run.
fn next_number() -> u32 {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl Actor {
    /// Creates the standard account `lightertest`, which may write `work`.
    fn test_user(work: &Path) -> Result<Actor> {
        let password = format!("Lt-{}-9a!", crate::sign::random_hex(24));
        let sid = powershell(
            r#"
$ErrorActionPreference = 'Stop'
$name = $env:LIGHTER_TEST_USER
if (Get-LocalUser -Name $name -ErrorAction SilentlyContinue) { throw "The account $name already exists. Use a clean test machine." }
$password = ConvertTo-SecureString $env:LIGHTER_TEST_PASSWORD -AsPlainText -Force
$user = New-LocalUser -Name $name -Password $password -PasswordNeverExpires -AccountNeverExpires -Description 'Temporary account of cargo xtask verify-install'
try {
    Add-LocalGroupMember -SID 'S-1-5-32-545' -Member $user
    & icacls.exe $env:LIGHTER_WORK /grant "*$($user.SID.Value):(OI)(CI)M" | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "icacls could not give $name the work folder" }
} catch {
    Remove-LocalUser -SID $user.SID
    throw
}
$user.SID.Value
"#,
            &[
                ("LIGHTER_TEST_USER", OsStr::new(TEST_USER)),
                ("LIGHTER_TEST_PASSWORD", OsStr::new(&password)),
                ("LIGHTER_WORK", plain(work).as_os_str()),
            ],
        )
        .context("creating the standard account lightertest")?;
        Ok(Actor::TestUser(TestUser { sid: sid.trim().to_owned(), password, work: work.to_path_buf() }))
    }

    fn describe(&self) -> String {
        match self {
            Actor::Current { .. } => {
                std::env::var("USERNAME").map_or_else(|_| "this account".to_owned(), |u| format!("{u} (this account)"))
            }
            Actor::TestUser(_) => format!("the standard account {TEST_USER}"),
        }
    }

    /// `file`, where this account can read it: a copy in the work folder for the test account.
    fn readable(&self, file: &Path) -> Result<PathBuf> {
        match self {
            Actor::Current { .. } => Ok(plain(file)),
            Actor::TestUser(user) => {
                let copy = user.work.join(file.file_name().context("a package without a name")?);
                std::fs::copy(file, &copy).with_context(|| format!("copying {} for {TEST_USER}", file.display()))?;
                Ok(plain(&copy))
            }
        }
    }

    /// Runs `program` with the raw command-line tail `arguments`, waiting at most `timeout`
    /// (then the process tree is killed and `code` is `None`).
    fn run(
        &self,
        program: &str,
        arguments: &str,
        cwd: Option<&Path>,
        env: &[(&str, String)],
        timeout: Duration,
    ) -> Result<Exec> {
        let work = match self {
            Actor::Current { work } => work,
            Actor::TestUser(user) => &user.work,
        };
        let base = work.join(format!("command-{}", next_number()));
        let (out, err, code) = (base.with_extension("out"), base.with_extension("err"), base.with_extension("code"));
        let mut script = String::from("$ErrorActionPreference = 'Stop'\n");
        for (key, value) in env {
            writeln!(script, "$env:{key} = {}", quote(value))?;
        }
        writeln!(
            script,
            "$start = @{{ FilePath = {}; RedirectStandardOutput = {}; RedirectStandardError = {}; PassThru = $true; NoNewWindow = $true }}",
            quote(program),
            quote(&plain(&out).display().to_string()),
            quote(&plain(&err).display().to_string())
        )?;
        if !arguments.is_empty() {
            writeln!(script, "$start.ArgumentList = {}", quote(arguments))?;
        }
        if let Some(cwd) = cwd {
            writeln!(script, "$start.WorkingDirectory = {}", quote(&plain(cwd).display().to_string()))?;
        }
        writeln!(
            script,
            "$process = Start-Process @start\n$null = $process.Handle\n\
             if ($process.WaitForExit({})) {{ $code = [string]$process.ExitCode }} else {{\n\
             \x20   $ErrorActionPreference = 'Continue'; taskkill.exe /T /F /PID $process.Id *> $null; $code = 'timeout' }}\n\
             [IO.File]::WriteAllText({}, $code)",
            timeout.as_millis(),
            quote(&plain(&code).display().to_string())
        )?;
        match self {
            Actor::Current { .. } => {
                powershell(&script, &[])?;
            }
            Actor::TestUser(user) => user.run_task(&script, timeout + Duration::from_secs(120))?,
        }
        let read = |path: &Path| {
            let text = std::fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
            let _ = std::fs::remove_file(path);
            text
        };
        let code_text = read(&code);
        let exec = Exec { code: code_text.trim().parse().ok(), stdout: read(&out), stderr: read(&err) };
        ensure!(!code_text.is_empty(), "{program} did not report how it ended");
        Ok(exec)
    }

    /// Runs a PowerShell script as this account; returns its standard output.
    fn powershell(&self, script: &str, env: &[(&str, String)]) -> Result<String> {
        match self {
            Actor::Current { .. } => {
                let env: Vec<(&str, &OsStr)> = env.iter().map(|(k, v)| (*k, OsStr::new(v))).collect();
                powershell(script, &env)
            }
            Actor::TestUser(user) => {
                let file = user.work.join(format!("script-{}.ps1", next_number()));
                let mut text = String::from("\u{feff}");
                for (key, value) in env {
                    writeln!(text, "$env:{key} = {}", quote(value))?;
                }
                text.push_str(script);
                std::fs::write(&file, text)?;
                let args = format!(
                    "-NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"{}\"",
                    plain(&file).display()
                );
                let out = self.run("powershell.exe", &args, None, &[], COMMAND_TIMEOUT)?;
                let _ = std::fs::remove_file(&file);
                ensure!(
                    out.code == Some(0),
                    "a PowerShell script as {TEST_USER} {}: {}",
                    exit_text(out.code),
                    out.stderr.trim()
                );
                Ok(out.stdout)
            }
        }
    }

    /// Deletes the test account and its profile.
    fn remove(&self) -> Result<()> {
        let Actor::TestUser(user) = self else { return Ok(()) };
        powershell(
            r#"
$ErrorActionPreference = 'Stop'
Remove-LocalUser -SID $env:LIGHTER_TEST_SID
for ($i = 0; $i -lt 30; $i++) {
    $userProfile = Get-CimInstance Win32_UserProfile | Where-Object { $_.SID -eq $env:LIGHTER_TEST_SID }
    if (-not $userProfile) { break }
    try { $userProfile | Remove-CimInstance -ErrorAction Stop; break } catch { Start-Sleep -Seconds 2 }
}
if (Get-CimInstance Win32_UserProfile | Where-Object { $_.SID -eq $env:LIGHTER_TEST_SID }) { throw 'the profile of the test account is still loaded' }
"#,
            &[("LIGHTER_TEST_SID", OsStr::new(&user.sid))],
        )
        .context("removing the standard account lightertest")?;
        Ok(())
    }
}

impl TestUser {
    /// Runs `script` as the test account through a one-shot scheduled task (a fresh logon, with
    /// the account's profile and PATH), and waits for it.
    fn run_task(&self, script: &str, limit: Duration) -> Result<()> {
        let n = next_number();
        let file = self.work.join(format!("task-{n}.ps1"));
        let done = self.work.join(format!("task-{n}.done"));
        let wrapped = format!(
            "\u{feff}try {{\n{script}\n}} finally {{ [IO.File]::WriteAllText({}, 'done') }}\n",
            quote(&plain(&done).display().to_string())
        );
        std::fs::write(&file, wrapped)?;
        let result = powershell(
            r#"
$ErrorActionPreference = 'Stop'
$action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument ('-NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "' + $env:LIGHTER_TASK_FILE + '"')
$settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit (New-TimeSpan -Seconds ([int]$env:LIGHTER_TASK_SECONDS))
Register-ScheduledTask -TaskName $env:LIGHTER_TASK_NAME -Action $action -Settings $settings -User $env:LIGHTER_TEST_USER -Password $env:LIGHTER_TEST_PASSWORD -RunLevel Limited | Out-Null
try {
    Start-ScheduledTask -TaskName $env:LIGHTER_TASK_NAME
    $deadline = (Get-Date).AddSeconds([int]$env:LIGHTER_TASK_SECONDS)
    while (-not (Test-Path -LiteralPath $env:LIGHTER_TASK_DONE)) {
        if ((Get-Date) -gt $deadline) { throw 'the scheduled task did not finish in time' }
        Start-Sleep -Milliseconds 250
    }
} finally {
    Unregister-ScheduledTask -TaskName $env:LIGHTER_TASK_NAME -Confirm:$false
}
"#,
            &[
                ("LIGHTER_TASK_FILE", plain(&file).as_os_str()),
                ("LIGHTER_TASK_DONE", plain(&done).as_os_str()),
                ("LIGHTER_TASK_NAME", OsStr::new(&format!("Lighter verify-install {}-{n}", std::process::id()))),
                ("LIGHTER_TASK_SECONDS", OsStr::new(&limit.as_secs().to_string())),
                ("LIGHTER_TEST_USER", OsStr::new(TEST_USER)),
                ("LIGHTER_TEST_PASSWORD", OsStr::new(&self.password)),
            ],
        );
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_file(&done);
        result.map(drop).with_context(|| format!("running a command as {TEST_USER}"))
    }
}

/// Outbound block rules for every executable of the install, and the firewall profile
/// settings to restore afterwards.
struct Firewall {
    saved: PathBuf,
}

impl Firewall {
    const GROUP: &'static str = "Lighter verify-install";

    fn block(dir: &Path, saved: &Path) -> Result<Firewall> {
        powershell(
            r#"
$ErrorActionPreference = 'Stop'
if (Get-NetFirewallRule -Group $env:LIGHTER_GROUP -ErrorAction SilentlyContinue) { throw 'Existing verification firewall rules must be reviewed first' }
Get-NetFirewallProfile | Select-Object Name, @{ n = 'Enabled'; e = { [string]$_.Enabled } } |
    ConvertTo-Json | Set-Content -LiteralPath $env:LIGHTER_SAVED -Encoding UTF8
try {
    Set-NetFirewallProfile -All -Enabled True
    Get-ChildItem -LiteralPath $env:LIGHTER_DIR -Recurse -Filter *.exe | ForEach-Object {
        New-NetFirewallRule -DisplayName "$env:LIGHTER_GROUP $($_.Name)" -Group $env:LIGHTER_GROUP -Direction Outbound -Program $_.FullName -Action Block | Out-Null
    }
} catch {
    Remove-NetFirewallRule -Group $env:LIGHTER_GROUP -ErrorAction SilentlyContinue
    foreach ($saved in @(Get-Content -LiteralPath $env:LIGHTER_SAVED -Raw | ConvertFrom-Json)) {
        Set-NetFirewallProfile -Name $saved.Name -Enabled $saved.Enabled
    }
    throw
}
"#,
            &[
                ("LIGHTER_SAVED", plain(saved).as_os_str()),
                ("LIGHTER_DIR", plain(dir).as_os_str()),
                ("LIGHTER_GROUP", OsStr::new(Firewall::GROUP)),
            ],
        )
        .context("blocking outbound network for the installed programs")?;
        Ok(Firewall { saved: saved.to_path_buf() })
    }

    fn restore(self) -> Result<()> {
        powershell(
            r#"
$ErrorActionPreference = 'Stop'
Remove-NetFirewallRule -Group $env:LIGHTER_GROUP -ErrorAction SilentlyContinue
foreach ($saved in @(Get-Content -LiteralPath $env:LIGHTER_SAVED -Raw | ConvertFrom-Json)) {
    Set-NetFirewallProfile -Name $saved.Name -Enabled $saved.Enabled
}
"#,
            &[("LIGHTER_SAVED", plain(&self.saved).as_os_str()), ("LIGHTER_GROUP", OsStr::new(Firewall::GROUP))],
        )
        .context("removing the firewall rules")?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Helpers

/// A PowerShell single-quoted string.
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// Arguments as one Windows command line (the rules `CommandLineToArgvW` and Rust parse).
fn command_line(args: &[String]) -> String {
    let mut line = String::new();
    for arg in args {
        if !line.is_empty() {
            line.push(' ');
        }
        if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
            line.push_str(arg);
            continue;
        }
        line.push('"');
        let mut backslashes = 0;
        for c in arg.chars() {
            match c {
                '\\' => backslashes += 1,
                '"' => {
                    line.push_str(&"\\".repeat(backslashes * 2 + 1));
                    line.push('"');
                    backslashes = 0;
                }
                c => {
                    line.push_str(&"\\".repeat(backslashes));
                    line.push(c);
                    backslashes = 0;
                }
            }
        }
        line.push_str(&"\\".repeat(backslashes * 2));
        line.push('"');
    }
    line
}

fn same_path(a: &Path, b: &Path) -> bool {
    let normal = |p: &Path| plain(p).display().to_string().trim_end_matches('\\').to_lowercase();
    normal(a) == normal(b)
}

fn starts_with_path(path: &Path, root: &Path) -> bool {
    let (path, root) = (same_case(path), same_case(root));
    path == root || path.starts_with(&format!("{root}\\"))
}

fn same_case(path: &Path) -> String {
    plain(path).display().to_string().trim_end_matches('\\').to_lowercase()
}

fn exit_text(code: Option<i64>) -> String {
    match code {
        Some(code) => format!("exited {code}"),
        None => "did not finish in time".to_owned(),
    }
}

/// msiexec's exit codes that mean something to a reader (3010 means a restart is required).
fn msiexec_result(code: Option<i64>) -> String {
    let meaning = match code {
        Some(1602) => " (cancelled)",
        Some(1603) => " (fatal error during installation)",
        Some(1618) => " (another installation is in progress)",
        Some(1619) => " (the package could not be opened)",
        Some(1625) => " (forbidden by system policy)",
        Some(1638) => " (another version is already installed)",
        Some(1641) | Some(3010) => " (a restart is required, which counts as a failure)",
        _ => "",
    };
    format!("{}{meaning}", exit_text(code))
}

/// A property as the verbose log's last `Property(S):` line states it.
fn msi_property(log: &str, name: &str) -> Option<String> {
    let needle = format!("Property(S): {name} = ");
    log.lines().filter_map(|l| l.split_once(&needle).map(|(_, v)| v.trim().to_owned())).next_back()
}

/// A verbose msiexec log (UTF-16 with a byte-order mark, or ANSI).
fn read_log(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(if bytes.starts_with(&[0xff, 0xfe]) {
        let units: Vec<u16> = bytes[2..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

/// The MSI's ProductCode, from its Property table.
fn product_code(msi: &Path) -> Result<String> {
    let mut package = msi::open(msi).with_context(|| format!("opening {}", msi.display()))?;
    let rows = package.select_rows(msi::Select::table("Property")).context("reading the Property table")?;
    for row in rows {
        if row["Property"].as_str() == Some("ProductCode") {
            return row["Value"].as_str().map(str::to_owned).context("an empty ProductCode");
        }
    }
    bail!("{} has no ProductCode", msi.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_exports_keep_what_mentions_lighter() {
        let text = "Windows Registry Editor Version 5.00\r\n\r\n[HKEY_CURRENT_USER\\Software\\Classes\\CLSID\\{1}]\r\n@=\"x\"\r\n\r\n\
                    [HKEY_CURRENT_USER\\Software\\Classes\\CLSID\\{1}\\InprocServer32]\r\n@=\"C:\\\\Lighter\\\\lighter_shell_ext.dll\"\r\n\
                    \"Long\"=hex(2):43,00,\\\r\n  3a,00\r\n\r\n[HKEY_CURRENT_USER\\Software\\Lighter\\Install]\r\n\"Dir\"=\"C:\\\\x\\\\\"\r\n";
        let mut bytes = vec![0xff, 0xfe];
        bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        let entries = registry_entries(&bytes);
        let expected: BTreeSet<String> = [
            "HKEY_CURRENT_USER\\Software\\Classes\\CLSID\\{1}\\InprocServer32 @=\"C:\\\\Lighter\\\\lighter_shell_ext.dll\"",
            "HKEY_CURRENT_USER\\Software\\Lighter\\Install",
            "HKEY_CURRENT_USER\\Software\\Lighter\\Install \"Dir\"=\"C:\\\\x\\\\\"",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        assert_eq!(entries, expected);
    }

    #[test]
    fn status_lines_are_read() {
        let status = Status::parse(
            "Menu      classic context menu\nPackage   not registered\nFallback  classic menu because registering the \
             package failed: error 0x800B0109: untrusted\nClassic   files and folders\nWindows   build 26300\n",
        );
        assert_eq!(status.menu, MENU_CLASSIC);
        assert!(status.package.is_none());
        assert_eq!(status.fallback, ["registering the package failed: error 0x800B0109: untrusted"]);
        assert_eq!(status.classic, ["files and folders"]);
        let top = Status::parse(
            "Menu      top-level context menu\nPackage   Lighter.ShellExtension_abc 1.0.0.0 (development) \u{2192} C:\\L\\\n",
        );
        assert_eq!(
            top.package,
            Some(("Lighter.ShellExtension_abc".to_owned(), "1.0.0.0".to_owned(), "C:\\L\\".to_owned()))
        );
    }

    #[test]
    fn command_lines_quote_like_windows() {
        let args: Vec<String> = ["plain", "with space", "quote\"inside", "trailing\\", "dir with\\", ""]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        assert_eq!(command_line(&args), r#"plain "with space" "quote\"inside" trailing\ "dir with\\" """#);
        assert_eq!(quote("it's"), "'it''s'");
    }

    #[test]
    fn our_certificates_and_user_data_are_recognised() {
        assert!(is_ours(
            r"CurrentUser\TrustedPeople|AB|CN=The Lighter Authors|Lighter shell extension (this PC only)|False"
        ));
        assert!(is_ours(r"LocalMachine\My|AB|CN=The Lighter Authors||True"));
        assert!(!is_ours(r"CurrentUser\Root|AB|CN=Highlighter Root|Highlighter|False"));
        let snapshot = Snapshot { local_app_data: r"C:\Users\a\AppData\Local".into(), ..Snapshot::default() };
        assert!(is_user_data(r"C:\Users\a\AppData\Local\Lighter\shell", &snapshot));
        assert!(is_user_data(r"c:\users\a\appdata\local\lighter", &snapshot));
        assert!(!is_user_data(r"C:\Users\a\AppData\Local\LighterX", &snapshot));
        assert!(!is_user_data(r"C:\Users\a\AppData\Local\Programs\Lighter", &snapshot));
        assert!(same_path(Path::new(r"C:\Users\A\Programs\Lighter\"), Path::new(r"c:\users\a\programs\lighter")));
    }

    #[test]
    fn msi_logs_state_properties() {
        let log = "MSI (s) (1C:78) [09:30:24:424]: Property(S): ALLUSERS = 1\nProperty(S): MSIINSTALLPERUSER = 1\n";
        assert_eq!(msi_property(log, "ALLUSERS").as_deref(), Some("1"));
        assert_eq!(msi_property(log, "Privileged"), None);
        assert_eq!(msiexec_result(Some(3010)), "exited 3010 (a restart is required, which counts as a failure)");
    }
}
