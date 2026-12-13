//! macOS: Seatbelt. Workers call `sandbox_init` with a deny-default
//! profile on themselves; tools are started through `/usr/bin/sandbox-exec` with a profile that
//! allows reading their inputs and the system, writing their scratch directories, and nothing
//! else. XNU does not enforce `RLIMIT_AS`, so memory caps are enforced by the watchdog polling
//! resident memory ([`resident_bytes`]).

use std::ffi::{CStr, CString, OsString, c_char, c_int, c_void};
use std::io;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::process::{Role, SpawnSpec, existing_paths};
use super::unix::{apply_rlimits, rlimits};

const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// Workers keep only the pipes they inherited: every file, network, IPC and process operation
/// is denied once this profile is applied.
const WORKER_PROFILE: &str = "(version 1)\n(deny default)\n(allow signal (target self))\n(allow sysctl-read)\n";

const SYSTEM_READ: [&str; 6] =
    ["/usr/lib", "/usr/share", "/System", "/Library/Apple", "/private/var/db/dyld", "/private/var/db/timezone"];
const DEVICES: [&str; 4] = ["/dev/null", "/dev/zero", "/dev/random", "/dev/urandom"];

unsafe extern "C" {
    fn sandbox_init(profile: *const c_char, flags: u64, errorbuf: *mut *mut c_char) -> c_int;
    fn sandbox_free_error(errorbuf: *mut c_char);
}

pub(super) fn command(spec: &SpawnSpec<'_>) -> io::Result<Command> {
    let limits = rlimits(spec);
    let mut command = match spec.role {
        Role::Worker => {
            let mut command = Command::new(spec.program);
            command.args(spec.args);
            command
        }
        Role::Tool { hardware } => {
            let (profile, params) = tool_profile(spec, hardware);
            let mut command = Command::new(SANDBOX_EXEC);
            command.arg("-p").arg(profile);
            for (name, value) in params {
                let mut define = OsString::from(format!("{name}="));
                define.push(value.as_os_str());
                command.arg("-D").arg(define);
            }
            command.arg(spec.program).args(spec.args);
            command
        }
    };
    // SAFETY: setrlimit is async-signal-safe and the values were prepared above.
    unsafe { command.pre_exec(move || apply_rlimits(&limits)) };
    Ok(command)
}

/// Seatbelt profile plus `-D` parameters; paths travel as parameters so they never need escaping.
fn tool_profile(spec: &SpawnSpec<'_>, hardware: bool) -> (String, Vec<(String, PathBuf)>) {
    let mut params: Vec<(String, PathBuf)> = Vec::new();
    let mut read_rules = String::new();
    let mut add = |prefix: &str, path: &Path, rules: &mut String| {
        let name = format!("{prefix}_{}", params.len());
        let filter = if path.is_dir() { "subpath" } else { "literal" };
        rules.push_str(&format!(" ({filter} (param \"{name}\"))"));
        params.push((name, path.to_path_buf()));
    };
    let program = existing_paths([spec.program]);
    let program_dir = existing_paths(spec.program.parent());
    for path in existing_paths(SYSTEM_READ.iter().map(Path::new)).iter().chain(&program_dir).chain(&program) {
        add("READ", path, &mut read_rules);
    }
    for path in existing_paths(spec.read_paths.iter().map(PathBuf::as_path)) {
        add("READ", &path, &mut read_rules);
    }
    let mut write_rules = String::new();
    for path in existing_paths(spec.write_dirs.iter().map(PathBuf::as_path)) {
        add("WRITE", &path, &mut write_rules);
    }
    let mut exec_rule = String::new();
    for path in &program {
        add("EXEC", path, &mut exec_rule);
    }

    let mut profile = String::from("(version 1)\n(deny default)\n");
    profile.push_str(&format!("(allow process-exec{exec_rule})\n"));
    profile.push_str("(allow signal (target self))\n(allow sysctl-read)\n(allow file-read-metadata)\n");
    profile.push_str(&format!("(allow file-read*{read_rules})\n"));
    let devices: String = DEVICES.iter().map(|d| format!(" (literal \"{d}\")")).collect();
    profile.push_str(&format!("(allow file-read* file-write-data{devices})\n"));
    if !write_rules.is_empty() {
        profile.push_str(&format!("(allow file-read* file-write*{write_rules})\n"));
    }
    if hardware {
        // VideoToolbox talks to the media and GPU services over Mach and IOKit.
        profile.push_str(
            "(allow iokit-open)\n(allow mach-lookup)\n(allow ipc-posix-shm*)\n(allow user-preference-read)\n",
        );
    }
    (profile, params)
}

/// Applies the worker profile to the running process.
pub(crate) fn lockdown_worker() -> Result<Vec<String>, String> {
    let profile = CString::new(WORKER_PROFILE).map_err(|e| e.to_string())?;
    let mut error: *mut c_char = std::ptr::null_mut();
    // SAFETY: a NUL-terminated profile and a valid out-pointer; flags 0 selects a profile string.
    let status = unsafe { sandbox_init(profile.as_ptr(), 0, &mut error) };
    if status != 0 {
        let message = if error.is_null() {
            "unknown error".to_owned()
        } else {
            // SAFETY: sandbox_init returned a NUL-terminated message that we free after copying.
            let text = unsafe { CStr::from_ptr(error) }.to_string_lossy().into_owned();
            // SAFETY: `error` came from sandbox_init.
            unsafe { sandbox_free_error(error) };
            text
        };
        return Err(format!("sandbox_init failed: {message}"));
    }
    Ok(vec!["seatbelt".into(), "no-files".into(), "no-network".into()])
}

/// Resident memory of a process (`proc_pidinfo` task info).
pub(super) fn resident_bytes(pid: i32) -> Option<u64> {
    // SAFETY: proc_taskinfo is plain data.
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_taskinfo>() as c_int;
    // SAFETY: the buffer is a live proc_taskinfo of the size passed.
    let written = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTASKINFO, 0, (&raw mut info).cast::<c_void>(), size) };
    (written == size).then_some(info.pti_resident_size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn tool_profile_confines_paths() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.mp4");
        std::fs::write(&input, b"x").unwrap();
        let read = vec![input.clone()];
        let write = vec![dir.path().to_path_buf()];
        let spec = SpawnSpec {
            program: Path::new("/bin/cat"),
            args: &[],
            role: Role::Tool { hardware: false },
            memory_limit: 0,
            cpu_limit: Duration::from_secs(1),
            read_paths: &read,
            write_dirs: &write,
            cwd: None,
            pipe_stdin: false,
            threads: 1,
        };
        let (profile, params) = tool_profile(&spec, false);
        assert!(profile.starts_with("(version 1)\n(deny default)"));
        assert!(!profile.contains("network"));
        assert!(params.iter().any(|(n, p)| n.starts_with("WRITE") && *p == dir.path().canonicalize().unwrap()));
        assert!(params.iter().any(|(n, p)| n.starts_with("READ") && *p == input.canonicalize().unwrap()));
    }

    #[test]
    fn resident_memory_of_self_is_readable() {
        // SAFETY: getpid has no preconditions.
        assert!(resident_bytes(unsafe { libc::getpid() }).unwrap() > 0);
    }
}
