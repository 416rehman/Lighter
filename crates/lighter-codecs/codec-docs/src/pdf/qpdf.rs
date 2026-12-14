//! The bundled qpdf, run in the sandbox: repair and decryption before parsing, structural
//! checking after writing, and re-applying the original encryption.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use lighter_plugin_sdk::host::{HostServices, ToolInvocation, ToolOutput, host};
use lighter_plugin_sdk::{CodecError, ProgressSink};

const MEMORY_LIMIT: u64 = 2 << 30;

pub(crate) fn available() -> bool {
    host().tool_path("qpdf").is_some()
}

fn run(
    args: Vec<OsString>,
    reads: &[&Path],
    write_dir: Option<&Path>,
    sink: &dyn ProgressSink,
) -> Result<ToolOutput, CodecError> {
    run_with(host().as_ref(), args, reads, write_dir, sink)
}

pub(super) fn run_with(
    services: &dyn HostServices,
    args: Vec<OsString>,
    reads: &[&Path],
    write_dir: Option<&Path>,
    sink: &dyn ProgressSink,
) -> Result<ToolOutput, CodecError> {
    let bytes: u64 = reads.iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum();
    let total = Duration::from_secs(120 + bytes / 1_000_000);
    let mut inv = ToolInvocation::new("qpdf").args(args);
    inv.read_paths = reads.iter().map(|p| p.to_path_buf()).collect();
    inv.write_dirs = write_dir.map(|d| vec![d.to_path_buf()]).unwrap_or_default();
    inv.memory_limit = Some(MEMORY_LIMIT);
    inv.stall_timeout = total;
    inv.total_timeout = Some(total);
    services.run_tool(&inv, sink, None)
}

fn arg(p: &Path) -> OsString {
    p.as_os_str().to_owned()
}

/// How the input is protected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Protection {
    None,
    /// Encrypted with an empty user password (permissions only): opens without asking.
    Encrypted,
    /// A password is needed to open it.
    Password,
}

fn classify_protection(exit_code: i32) -> Protection {
    match exit_code {
        0 => Protection::Password,
        3 => Protection::Encrypted,
        _ => Protection::None,
    }
}

pub(crate) fn protection(input: &Path, sink: &dyn ProgressSink) -> Result<Protection, CodecError> {
    let out = run(vec!["--requires-password".into(), arg(input)], &[input], None, sink)?;
    Ok(classify_protection(out.exit_code))
}

pub(crate) fn protection_with(
    host: &dyn HostServices,
    input: &Path,
    sink: &dyn ProgressSink,
) -> Result<Protection, CodecError> {
    let out = run_with(host, vec!["--requires-password".into(), arg(input)], &[input], None, sink)?;
    Ok(classify_protection(out.exit_code))
}

/// Repairs, decrypts and drops unused resources, leaving stream data untouched. `false` when
/// qpdf could not read the file at all.
pub(crate) fn prepare(input: &Path, output: &Path, sink: &dyn ProgressSink) -> Result<bool, CodecError> {
    let args: Vec<OsString> = vec![
        "--password=".into(),
        "--decrypt".into(),
        "--remove-unreferenced-resources=yes".into(),
        "--object-streams=disable".into(),
        "--compress-streams=n".into(),
        "--decode-level=none".into(),
        arg(input),
        arg(output),
    ];
    let out = run(args, &[input], output.parent(), sink)?;
    Ok(matches!(out.exit_code, 0 | 3) && output.is_file())
}

/// Structural check of a written file (exit 3 means warnings only). qpdf cannot decode
/// BrotliDecode, so errors that name only objects in `brotli` are not failures; the caller has
/// decoded those streams itself.
pub(crate) fn check(file: &Path, brotli: &HashSet<u32>, sink: &dyn ProgressSink) -> Result<bool, CodecError> {
    let out = run(vec!["--check".into(), arg(file)], &[file], None, sink)?;
    let report = String::from_utf8_lossy(&out.stderr);
    if out.exit_code != 0 {
        tracing::debug!(exit = out.exit_code, %report, "qpdf --check");
    }
    Ok(match out.exit_code {
        0 | 3 => true,
        2 if !brotli.is_empty() => only_brotli_errors(&report, brotli),
        _ => false,
    })
}

/// True when every problem line names an object in `brotli`.
fn only_brotli_errors(report: &str, brotli: &HashSet<u32>) -> bool {
    let mut problems = report.lines().filter(|l| l.starts_with("ERROR") || l.starts_with("WARNING")).peekable();
    problems.peek().is_some()
        && problems.all(|line| {
            line.split("object ")
                .nth(1)
                .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
                .and_then(|n| n.parse::<u32>().ok())
                .is_some_and(|n| brotli.contains(&n))
        })
}

/// Encrypts `ours` with the original's encryption parameters, keeping our stream data.
pub(crate) fn copy_encryption(
    original: &Path,
    ours: &Path,
    output: &Path,
    sink: &dyn ProgressSink,
) -> Result<bool, CodecError> {
    let mut copy = OsString::from("--copy-encryption=");
    copy.push(original.as_os_str());
    let args: Vec<OsString> = vec![
        copy,
        "--encryption-file-password=".into(),
        "--decode-level=none".into(),
        "--object-streams=preserve".into(),
        arg(ours),
        arg(output),
    ];
    let out = run(args, &[original, ours], output.parent(), sink)?;
    Ok(matches!(out.exit_code, 0 | 3) && output.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brotli_errors_are_recognised() {
        let brotli: HashSet<u32> = [6, 9].into_iter().collect();
        let report = "ERROR: page 1: content stream (content stream object 6 0): errors while decoding content stream\n\
                      qpdf: errors detected\n\
                      WARNING: out.pdf, stream object 9 0: unable to filter stream data\n";
        assert!(only_brotli_errors(report, &brotli));
        let other = format!("{report}ERROR: out.pdf (offset 812): expected endobj\n");
        assert!(!only_brotli_errors(&other, &brotli));
        let unknown = "ERROR: page 2: content stream (content stream object 7 0): errors while decoding\n";
        assert!(!only_brotli_errors(unknown, &brotli));
        assert!(!only_brotli_errors("qpdf: errors detected\n", &brotli));
    }
}
