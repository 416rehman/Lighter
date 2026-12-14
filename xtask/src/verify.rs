//! `cargo xtask verify-install`: installs
//! one artifact the way its users do, runs it offline, uninstalls it and checks what is left,
//! then writes a V0-V6 report to `packages/<ver>/verify/<artifact>.<mode>.json`.
//!
//! This module is the dispatcher and the parts every platform shares: argument checks, the
//! report, the conversion fixtures and the checks on their outputs. Each packaging workstream
//! implements the steps for its artifacts in `package_<os>::verify`.

use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use crate::package::{Artifact, Layout, Scratch, Version};
use crate::ui;
use crate::workspace::{Os, Workspace};

/// Every step a report must account for.
pub const STEPS: [Step; 7] = [Step::V0, Step::V1, Step::V2, Step::V3, Step::V4, Step::V5, Step::V6];

#[derive(Debug, clap::Args)]
pub struct Args {
    /// The package to verify, with its release file name
    #[arg(long, value_name = "FILE")]
    pub artifact: PathBuf,
    /// Install for the current user or for every user [default: how the artifact installs]
    #[arg(long, value_enum)]
    pub mode: Option<Mode>,
    /// An older release of the same package to upgrade from (V4)
    #[arg(long, value_name = "FILE")]
    pub previous: Option<PathBuf>,
    /// The conversion fixtures [default: xtask/fixtures]
    #[arg(long, value_name = "DIR")]
    pub fixtures: Option<PathBuf>,
}

/// Who the install is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// A standard user, for that user only.
    User,
    /// An administrator or root, for every user.
    Machine,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::User => "user",
            Mode::Machine => "machine",
        }
    }
}

/// The modes an artifact installs in, the first being its default.
pub fn modes(artifact: Artifact) -> &'static [Mode] {
    match artifact {
        Artifact::Msi(_) => &[Mode::User, Mode::Machine],
        Artifact::MachineTransform(_) | Artifact::Deb(_) | Artifact::Rpm(_) => &[Mode::Machine],
        Artifact::PortableZip(_)
        | Artifact::Dmg
        | Artifact::MacOsTarball
        | Artifact::LinuxTarball(_)
        | Artifact::AppImage(_)
        | Artifact::OciImage(_) => &[Mode::User],
        Artifact::OfflineBundle(_) | Artifact::Source | Artifact::ThirdPartySource => &[],
    }
}

/// What a `package_<os>::verify` body gets.
#[derive(Debug)]
pub struct Request<'a> {
    pub workspace: &'a Workspace,
    pub artifact: Artifact,
    pub version: Version,
    /// The package, as an absolute path without Windows' `\\?\` prefix.
    pub file: PathBuf,
    pub mode: Mode,
    /// V4's starting point: an older release of the same artifact.
    pub previous: Option<(PathBuf, Version)>,
    pub fixtures: Fixtures,
    /// Empty scratch space, removed after a passing run.
    pub scratch: &'a Path,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum Step {
    V0,
    V1,
    V2,
    V3,
    V4,
    V5,
    V6,
}

impl Step {
    pub fn title(self) -> &'static str {
        match self {
            Step::V0 => "snapshot",
            Step::V1 => "install",
            Step::V2 => "run offline",
            Step::V3 => "integrate",
            Step::V4 => "upgrade",
            Step::V5 => "uninstall",
            Step::V6 => "leftovers",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Passed,
    Failed,
    /// Not applicable to this artifact or run; the reason says why.
    Skipped,
}

#[derive(Debug, Serialize)]
pub struct StepRecord {
    pub step: Step,
    pub title: &'static str,
    pub status: Status,
    pub seconds: f64,
    pub details: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Lines a step records for the report.
#[derive(Debug, Default)]
pub struct StepLog {
    details: Vec<String>,
}

impl StepLog {
    pub fn detail(&mut self, line: impl Into<String>) {
        self.details.push(line.into());
    }
}

/// The V0-V6 report of one run.
#[derive(Debug, Serialize)]
pub struct Report {
    pub artifact: String,
    pub version: String,
    pub mode: Mode,
    pub host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous: Option<String>,
    pub steps: Vec<StepRecord>,
    pub passed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Report {
    pub fn new(request: &Request<'_>) -> Report {
        Report {
            artifact: request.artifact.file_name(&request.version),
            version: request.version.to_string(),
            mode: request.mode,
            host: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            previous: request
                .previous
                .as_ref()
                .map(|(p, _)| p.file_name().unwrap_or_default().to_string_lossy().into_owned()),
            steps: Vec::new(),
            passed: false,
            error: None,
        }
    }

    /// Runs one step, recording its time, details and outcome; the body's error is returned
    /// so the caller stops there.
    pub fn step<T>(&mut self, step: Step, body: impl FnOnce(&mut StepLog) -> Result<T>) -> Result<T> {
        ui::status(&format!("{step:?}"), step.title());
        let started = Instant::now();
        let mut log = StepLog::default();
        let result = body(&mut log);
        let (status, error) = match &result {
            Ok(_) => (Status::Passed, None),
            Err(e) => (Status::Failed, Some(format!("{e:#}"))),
        };
        self.record(StepRecord {
            step,
            title: step.title(),
            status,
            seconds: started.elapsed().as_secs_f64(),
            details: log.details,
            reason: None,
            error,
        });
        result.with_context(|| format!("{step:?} ({})", step.title()))
    }

    /// Records a step that does not apply, with the reason (for example V4 without
    /// `--previous`, or V3 for the OCI image).
    pub fn skip(&mut self, step: Step, reason: impl Into<String>) {
        let reason = reason.into();
        ui::note(format!("{step:?} ({}) skipped: {reason}", step.title()));
        self.record(StepRecord {
            step,
            title: step.title(),
            status: Status::Skipped,
            seconds: 0.0,
            details: Vec::new(),
            reason: Some(reason),
            error: None,
        });
    }

    fn record(&mut self, record: StepRecord) {
        self.steps.retain(|r| r.step != record.step);
        self.steps.push(record);
        self.steps.sort_by_key(|r| r.step);
    }

    /// Settles the outcome: the body's result, and every step accounted for.
    fn conclude(&mut self, result: Result<()>) -> Result<()> {
        let missing: Vec<String> =
            STEPS.iter().filter(|s| !self.steps.iter().any(|r| r.step == **s)).map(|s| format!("{s:?}")).collect();
        let failed: Vec<String> =
            self.steps.iter().filter(|r| r.status == Status::Failed).map(|r| format!("{:?}", r.step)).collect();
        let outcome = match result {
            Err(e) => Err(e),
            Ok(()) if !failed.is_empty() => Err(anyhow::anyhow!("failed: {}", failed.join(", "))),
            Ok(()) if !missing.is_empty() => {
                Err(anyhow::anyhow!("the verification did not run or skip {}", missing.join(", ")))
            }
            Ok(()) => Ok(()),
        };
        self.passed = outcome.is_ok();
        self.error = outcome.as_ref().err().map(|e| format!("{e:#}"));
        outcome
    }

    fn print(&self) {
        let mut table = ui::Table::new(&[("step", false), ("", false), ("result", false), ("time", true)]);
        for record in &self.steps {
            let result = match record.status {
                Status::Passed => "passed".to_owned(),
                Status::Failed => format!("FAILED: {}", record.error.as_deref().unwrap_or_default()),
                Status::Skipped => format!("skipped: {}", record.reason.as_deref().unwrap_or_default()),
            };
            table.row(vec![
                format!("{:?}", record.step),
                record.title.to_owned(),
                result,
                format!("{:.1} s", record.seconds),
            ]);
        }
        table.print();
    }
}

/// The absolute path of a package file. Not `canonicalize`, whose `\\?\` paths on Windows
/// msiexec and the shell refuse.
fn existing_file(path: &Path) -> Result<PathBuf> {
    ensure!(path.is_file(), "{} is not a file", path.display());
    Ok(std::path::absolute(path)?)
}

pub fn run(workspace: &Workspace, args: &Args) -> Result<()> {
    let file = existing_file(&args.artifact)?;
    let (artifact, version) = identify(&file)?;
    let installs = modes(artifact);
    ensure!(
        !installs.is_empty(),
        "{} is not installable; verify-install takes one of the packages (docs/DISTRIBUTION.md §2.3)",
        artifact.file_name(&version)
    );
    let mode = args.mode.unwrap_or(installs[0]);
    ensure!(
        installs.contains(&mode),
        "{} installs {}, not --mode {}",
        artifact.file_name(&version),
        installs.iter().map(|m| format!("--mode {}", m.as_str())).collect::<Vec<_>>().join(" or "),
        mode.as_str()
    );
    let os = artifact.os().context("an installable package belongs to one OS")?;
    let host = workspace.host.os()?;
    ensure!(
        host == os,
        "{} is verified on {os:?}, and this is {host:?}; CI runs it on the runners listed in docs/DISTRIBUTION.md §5.5",
        artifact.file_name(&version)
    );
    let previous = match &args.previous {
        Some(path) => {
            let path = existing_file(path)?;
            let (kind, old) = identify(&path)?;
            ensure!(
                kind == artifact,
                "--previous must be the same package as --artifact, not {}",
                kind.file_name(&old)
            );
            ensure!(old < version, "--previous ({old}) must be older than --artifact ({version})");
            Some((path, old))
        }
        None => None,
    };
    let fixtures = Fixtures::load(&args.fixtures.clone().unwrap_or_else(|| workspace.root.join("xtask/fixtures")))?;
    let scratch = Scratch::create(workspace, "verify-install")?;
    let request = Request { workspace, artifact, version, file, mode, previous, fixtures, scratch: scratch.path() };
    let mut report = Report::new(&request);
    ui::status("Verifying", format!("{} ({} install)", report.artifact, mode.as_str()));
    let result = match (os, artifact) {
        (Os::Windows, _) => crate::package_windows::verify(&request, &mut report),
        (Os::MacOs, _) => crate::package_macos::verify(&request, &mut report),
        (Os::Linux, Artifact::OciImage(_)) => crate::package_oci::verify(&request, &mut report),
        (Os::Linux, _) => crate::package_linux::verify(&request, &mut report),
    };
    if report.steps.is_empty() && result.is_err() {
        // Nothing ran, so there is nothing to report or inspect; the error says why.
        scratch.finish()?;
        return result;
    }
    let outcome = report.conclude(result);
    let dir = Layout::at(&workspace.target_dir, version).verify();
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(format!("{}.{}.json", report.artifact, mode.as_str()));
    std::fs::write(&path, serde_json::to_string_pretty(&report)? + "\n")
        .with_context(|| format!("writing {}", path.display()))?;
    report.print();
    ui::status("Report", ui::path(&path));
    outcome?;
    scratch.finish()
}

fn identify(file: &Path) -> Result<(Artifact, Version)> {
    let name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    Artifact::parse(&name)
        .with_context(|| format!("{name} is not a release file name (docs/DISTRIBUTION.md §2.3); verify-install needs the name to know the package"))
}

/// `lighter --version` must print the version being verified (V2).
pub fn check_version(output: &str, version: &Version) -> Result<()> {
    let want = version.to_string();
    ensure!(
        output.split_whitespace().any(|word| word == want || word.trim_start_matches('v') == want),
        "`lighter --version` printed {:?}, expected {want}",
        output.trim()
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Fixtures

/// A conversion fixture's format, recognised by its content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Format {
    Png,
    Jpeg,
    Mp4,
    Pdf,
}

impl Format {
    /// The format of `bytes` when they hold a complete file of one of the four kinds.
    pub fn of(bytes: &[u8]) -> Option<Format> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            (bytes.len() >= 12 && &bytes[bytes.len() - 8..bytes.len() - 4] == b"IEND").then_some(Format::Png)
        } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
            bytes.ends_with(&[0xff, 0xd9]).then_some(Format::Jpeg)
        } else if bytes.starts_with(b"%PDF-") {
            let tail = &bytes[bytes.len().saturating_sub(1024)..];
            tail.windows(5).any(|w| w == b"%%EOF").then_some(Format::Pdf)
        } else if bytes.get(4..8) == Some(b"ftyp".as_slice()) {
            mp4_boxes(bytes)
                .is_some_and(|boxes| boxes.contains(b"moov") && boxes.contains(b"mdat"))
                .then_some(Format::Mp4)
        } else {
            None
        }
    }
}

/// The top-level box types of an ISO media file, if the boxes tile the file exactly.
fn mp4_boxes(bytes: &[u8]) -> Option<Vec<[u8; 4]>> {
    let mut at = 0usize;
    let mut out = Vec::new();
    while at < bytes.len() {
        let size = u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?) as u64;
        let kind: [u8; 4] = bytes.get(at + 4..at + 8)?.try_into().ok()?;
        let size = match size {
            0 => (bytes.len() - at) as u64,
            1 => u64::from_be_bytes(bytes.get(at + 8..at + 16)?.try_into().ok()?),
            n => n,
        };
        if size < 8 {
            return None;
        }
        out.push(kind);
        at = at.checked_add(usize::try_from(size).ok()?)?;
    }
    (at == bytes.len()).then_some(out)
}

#[derive(Debug, Clone)]
pub struct Fixture {
    pub name: String,
    pub format: Format,
    pub path: PathBuf,
    pub size: u64,
}

/// The four files V2 converts: one PNG, one JPEG, one MP4 (through ffmpeg) and one PDF (through
/// qpdf), each a valid file that Lighter makes smaller.
#[derive(Debug, Clone)]
pub struct Fixtures {
    pub dir: PathBuf,
    pub files: Vec<Fixture>,
}

/// Committed fixtures stay small.
pub const MAX_FIXTURE_BYTES: u64 = 64 * 1024;

impl Fixtures {
    pub fn load(dir: &Path) -> Result<Fixtures> {
        let mut files = Vec::new();
        let entries = std::fs::read_dir(dir).with_context(|| format!("reading the fixtures in {}", dir.display()))?;
        let mut paths: Vec<PathBuf> =
            entries.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.is_file()).collect();
        paths.sort();
        for path in paths {
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            if name.ends_with(".md") {
                continue;
            }
            let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            let format = Format::of(&bytes)
                .with_context(|| format!("{} is not a complete PNG, JPEG, MP4 or PDF", path.display()))?;
            files.push(Fixture { name, format, path, size: bytes.len() as u64 });
        }
        for format in [Format::Png, Format::Jpeg, Format::Mp4, Format::Pdf] {
            ensure!(files.iter().any(|f| f.format == format), "{} has no {format:?} fixture", dir.display());
        }
        Ok(Fixtures { dir: dir.to_path_buf(), files })
    }

    /// Copies the fixtures into `dir` (a fresh folder the converted files can be written to).
    pub fn copy_to(&self, dir: &Path) -> Result<Vec<PathBuf>> {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        self.files
            .iter()
            .map(|f| {
                let to = dir.join(&f.name);
                std::fs::copy(&f.path, &to)
                    .with_context(|| format!("copying {} to {}", f.path.display(), to.display()))?;
                Ok(to)
            })
            .collect()
    }
}

/// Converts the fixtures and checks the results (V2). `convert` gets the copied fixtures' paths,
/// runs the installed `lighter --json --fail-on-error <paths>` however the platform needs to
/// (directly, in a container, as another user), and returns its standard output. Returns one
/// line per file for the report.
pub fn convert_fixtures(
    fixtures: &Fixtures,
    work: &Path,
    convert: impl FnOnce(&[PathBuf]) -> Result<String>,
) -> Result<Vec<String>> {
    let inputs = fixtures.copy_to(work)?;
    let stdout = convert(&inputs)?;
    check_conversion(fixtures, work, &stdout)
}

/// Checks `lighter --json` output for the fixtures copied to `work`: every fixture `done`,
/// smaller, and written as a complete file of the expected format.
pub fn check_conversion(fixtures: &Fixtures, work: &Path, stdout: &str) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    let mut seen = Vec::new();
    for line in stdout.lines().filter(|l| !l.trim().is_empty()) {
        let record: serde_json::Value =
            serde_json::from_str(line).with_context(|| format!("not a JSON record: {line}"))?;
        if record["type"] != "file" {
            continue;
        }
        let path = record["path"].as_str().unwrap_or_default();
        let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        let fixture = fixtures
            .files
            .iter()
            .find(|f| f.name == name)
            .with_context(|| format!("a record for {path}, which is not a fixture"))?;
        let status = record["status"].as_str().unwrap_or_default();
        ensure!(status == "done", "{name}: status {status} ({})", record["error"].as_str().unwrap_or("no error given"));
        let (before, after) =
            (record["bytes_before"].as_u64().unwrap_or(0), record["bytes_after"].as_u64().unwrap_or(0));
        ensure!(before == fixture.size, "{name}: bytes_before {before}, but the fixture has {} bytes", fixture.size);
        ensure!(after < before, "{name}: {after} bytes after, not smaller than {before}");
        let output = record["output"].as_str().with_context(|| format!("{name}: no output path"))?;
        let output_name = output.rsplit(['/', '\\']).next().unwrap_or(output);
        let written = work.join(output_name);
        let bytes =
            std::fs::read(&written).with_context(|| format!("{name}: reading the output {}", written.display()))?;
        ensure!(bytes.len() as u64 == after, "{name}: the output has {} bytes, the record says {after}", bytes.len());
        let format = Format::of(&bytes)
            .with_context(|| format!("{name}: {output_name} is not a complete PNG, JPEG, MP4 or PDF"))?;
        if record["format"].is_null() {
            ensure!(format == fixture.format, "{name}: became {format:?}, expected {:?}", fixture.format);
        }
        lines.push(format!("{name}: {before} -> {after} bytes ({output_name}, {format:?})"));
        seen.push(name.to_owned());
    }
    for fixture in &fixtures.files {
        ensure!(seen.contains(&fixture.name), "no record for {}", fixture.name);
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixtures() -> Fixtures {
        Fixtures::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures")).unwrap()
    }

    #[test]
    fn the_committed_fixtures_are_small_complete_and_one_of_each() {
        let fixtures = fixtures();
        assert_eq!(fixtures.files.len(), 4, "{:?}", fixtures.files);
        for fixture in &fixtures.files {
            assert!(fixture.size <= MAX_FIXTURE_BYTES, "{} is {} bytes", fixture.name, fixture.size);
        }
    }

    #[test]
    fn formats_need_complete_files() {
        let png = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/photo.png")).unwrap();
        assert_eq!(Format::of(&png), Some(Format::Png));
        assert_eq!(Format::of(&png[..png.len() - 1]), None);
        assert_eq!(Format::of(b"%PDF-1.7\n1 0 obj\n%%EOF\n"), Some(Format::Pdf));
        assert_eq!(Format::of(b"%PDF-1.7\n1 0 obj\n"), None);
        assert_eq!(Format::of(&[0xff, 0xd8, 0xff, 0xe0, 0xff, 0xd9]), Some(Format::Jpeg));
        let mut mp4 = Vec::new();
        for (kind, body) in [(b"ftyp", &b"isom"[..]), (b"moov", &[0u8; 4][..]), (b"mdat", &[1u8; 8][..])] {
            mp4.extend(((8 + body.len()) as u32).to_be_bytes());
            mp4.extend(kind);
            mp4.extend(body);
        }
        assert_eq!(Format::of(&mp4), Some(Format::Mp4));
        assert_eq!(Format::of(&mp4[..mp4.len() - 1]), None);
    }

    #[test]
    fn conversions_must_shrink_every_fixture() {
        let fixtures = fixtures();
        let work = crate::testutil::dir("verify-convert");
        let inputs = fixtures.copy_to(&work).unwrap();
        // A converter that "shrinks" each file by re-reading a smaller valid file of its kind.
        let mut stdout = String::new();
        for (fixture, input) in fixtures.files.iter().zip(&inputs) {
            let bytes = std::fs::read(input).unwrap();
            let smaller = match fixture.format {
                Format::Pdf => b"%PDF-1.4\n%%EOF\n".to_vec(),
                Format::Jpeg => vec![0xff, 0xd8, 0xff, 0xd9],
                _ => bytes.clone(),
            };
            let output = work.join(format!("{}.lighter", fixture.name));
            std::fs::write(&output, &smaller).unwrap();
            stdout.push_str(
                &serde_json::json!({
                    "type": "file", "path": input.display().to_string(), "status": "done", "format": null,
                    "bytes_before": bytes.len(), "bytes_after": smaller.len(), "output": output.display().to_string(),
                })
                .to_string(),
            );
            stdout.push('\n');
        }
        stdout.push_str("{\"type\":\"summary\"}\n");
        let err = check_conversion(&fixtures, &work, &stdout).unwrap_err().to_string();
        assert!(err.contains("not smaller"), "{err}");
        let only_small: String = stdout
            .lines()
            .filter(|l| l.contains(".pdf") || l.contains(".jpg") || l.contains("summary"))
            .map(|l| format!("{l}\n"))
            .collect();
        let err = check_conversion(&fixtures, &work, &only_small).unwrap_err().to_string();
        assert!(err.starts_with("no record for"), "{err}");
        std::fs::remove_dir_all(&work).unwrap();
    }

    #[test]
    fn versions_and_modes() {
        let version = Version::parse("1.2.0").unwrap();
        check_version("lighter 1.2.0\n", &version).unwrap();
        assert!(check_version("lighter 1.2.0-rc.1", &version).is_err());
        assert_eq!(modes(Artifact::Msi(crate::package::Arch::X86_64))[0], Mode::User);
        assert_eq!(modes(Artifact::Deb(crate::package::Arch::X86_64)), [Mode::Machine]);
        assert!(modes(Artifact::Source).is_empty());
    }

    #[test]
    fn a_report_accounts_for_every_step() {
        let mut report = Report {
            artifact: "Lighter-1.0.0-x64.msi".into(),
            version: "1.0.0".into(),
            mode: Mode::User,
            host: "windows-x86_64".into(),
            previous: None,
            steps: Vec::new(),
            passed: false,
            error: None,
        };
        report
            .step(Step::V0, |log| {
                log.detail("4 registry keys");
                Ok(())
            })
            .unwrap();
        report.skip(Step::V4, "no --previous");
        let err = report.conclude(Ok(())).unwrap_err().to_string();
        assert_eq!(err, "the verification did not run or skip V1, V2, V3, V5, V6");
        for step in [Step::V1, Step::V2, Step::V3, Step::V5, Step::V6] {
            report.step(step, |_| Ok(())).unwrap();
        }
        report.conclude(Ok(())).unwrap();
        assert!(report.passed);
        assert!(
            report
                .step(Step::V6, |_| -> Result<()> { Err(anyhow::anyhow!("%LOCALAPPDATA%\\Programs\\Lighter remains")) })
                .is_err()
        );
        assert!(report.conclude(Ok(())).is_err());
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["steps"][6]["status"], "failed");
        assert_eq!(json["steps"][4]["reason"], "no --previous");
    }
}
