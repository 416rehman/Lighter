//! Starting `lighter --from-list <file> --mode <mode>` when no instance is running: the CLI of
//! the same installation, fully detached from Nautilus (own session, no inherited descriptors,
//! never a zombie).

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use lighter_ipc::Mode;

/// The CLI's file name.
pub(crate) const CLI: &str = "lighter";

/// The CLI belonging to the installation the extension was loaded from, else the first
/// `lighter` on `PATH`.
pub(crate) fn find_cli(module: Option<&Path>, path_var: Option<&OsStr>) -> Option<PathBuf> {
    let installed = module.and_then(Path::parent).and_then(install_prefix).map(|prefix| prefix.join("bin").join(CLI));
    let on_path =
        path_var.into_iter().flat_map(std::env::split_paths).filter(|dir| dir.is_absolute()).map(|dir| dir.join(CLI));
    installed.into_iter().chain(on_path).find(|candidate| is_executable(candidate))
}

/// `<prefix>` of an extension directory `<prefix>/<libdir>/nautilus/extensions-<api>`, where
/// `<libdir>` is `lib`, `lib64`, `lib32` or a multiarch `lib/<triplet>` (Debian, Ubuntu).
pub(crate) fn install_prefix(extension_dir: &Path) -> Option<&Path> {
    let name = |path: &Path| path.file_name().and_then(OsStr::to_str).map(str::to_owned);
    if !name(extension_dir)?.starts_with("extensions-") {
        return None;
    }
    let nautilus = extension_dir.parent()?;
    if name(nautilus)? != "nautilus" {
        return None;
    }
    let libdir = nautilus.parent()?;
    let is_lib = |path: &Path| name(path).is_some_and(|n| n == "lib" || n == "lib64" || n == "lib32");
    if is_lib(libdir) {
        return libdir.parent();
    }
    let lib = libdir.parent()?;
    if is_lib(lib) { lib.parent() } else { None }
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// `--from-list <list> --mode <mode>` (plus `--shell-action <action>` when set).
pub(crate) fn arguments(list: &Path, mode: Mode, action: Option<&str>) -> Vec<OsString> {
    let mut args = vec!["--from-list".into(), list.as_os_str().to_owned(), "--mode".into(), mode.as_str().into()];
    if let Some(slug) = action {
        args.push("--shell-action".into());
        args.push(slug.into());
    }
    args
}

/// Starts `program` with `args`, detached: stdin, stdout and stderr on `/dev/null`, working
/// directory `/` (so no mount stays busy), a new session, every signal at its default action,
/// and every other descriptor closed at exec. Returns once the program has been executed; an
/// exec failure (missing file, no permission) is returned as the error.
///
/// The process is started as a grandchild: the intermediate child forks and exits at once and
/// is reaped here, so the program is re-parented to the session's subreaper (or init), which
/// reaps it. Nautilus never waits for its children, so a direct child would linger as a zombie.
pub(crate) fn spawn_detached(program: &Path, args: &[OsString]) -> io::Result<()> {
    // Read before fork: the hook below may only make async-signal-safe calls.
    let fd_limit = descriptor_limit();
    let last_signal = libc::SIGRTMAX();
    let mut command = Command::new(program);
    command.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).current_dir("/");
    // SAFETY: the hook runs in the forked child before exec and makes only async-signal-safe
    // calls (setsid, fork, _exit, sigaction, close_range/fcntl); it allocates nothing and takes
    // no locks.
    unsafe { command.pre_exec(move || detach(fd_limit, last_signal)) };
    // After an exec failure the standard library asserts that it can reap the child, which
    // panics when the host ignores SIGCHLD. That is still just a launch that failed.
    let mut intermediate = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| command.spawn()))
        .unwrap_or_else(|_| Err(io::Error::other("the system refused to start it")))?;
    // `spawn` returns only once the program has been executed (the standard library waits for
    // its close-on-exec error pipe to close), so the launch has happened. Reaping the
    // intermediate child is housekeeping: when the host ignores SIGCHLD the kernel has already
    // reaped it and `wait` fails with ECHILD, which must not report a running batch as failed
    // (the caller would delete the list the batch is about to read).
    let _ = intermediate.wait();
    Ok(())
}

/// Runs in the forked child. The intermediate process leaves right after forking; the
/// grandchild returns to the standard library, which execs the program and reports an exec
/// failure back through its close-on-exec pipe.
fn detach(fd_limit: libc::c_int, last_signal: libc::c_int) -> io::Result<()> {
    // SAFETY: setsid has no preconditions; this child is not a process group leader.
    if unsafe { libc::setsid() } == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fork in a single-threaded child (only the forking thread was copied).
    match unsafe { libc::fork() } {
        -1 => Err(io::Error::last_os_error()),
        0 => {
            default_signal_actions(last_signal);
            close_on_exec_from(3, fd_limit);
            Ok(())
        }
        // SAFETY: _exit is async-signal-safe and skips atexit handlers inherited from Nautilus.
        _ => unsafe { libc::_exit(0) },
    }
}

/// Puts every signal back to its default action. Caught signals are reset by exec anyway, but
/// ignored ones are inherited, and the batch must not take them over from Nautilus's own
/// ancestry: with SIGCHLD ignored, every worker process it waits for would vanish without an
/// exit status; with SIGHUP or SIGTERM ignored, logging out would not stop it.
fn default_signal_actions(last_signal: libc::c_int) {
    // SAFETY: an all-zero sigaction is SIG_DFL with an empty mask and no flags.
    let default: libc::sigaction = unsafe { std::mem::zeroed() };
    for signal in 1..=last_signal {
        // SAFETY: sigaction is async-signal-safe. SIGKILL, SIGSTOP and the C library's
        // internal signals are refused with EINVAL, which leaves them as they are.
        unsafe { libc::sigaction(signal, &default, std::ptr::null_mut()) };
    }
}

/// Soft `RLIMIT_NOFILE`, capped, for the fallback descriptor sweep.
fn descriptor_limit() -> libc::c_int {
    const CAP: libc::rlim_t = 1 << 20;
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: `limit` is a valid out pointer.
    let soft = if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } == 0 { limit.rlim_cur } else { 4096 };
    soft.min(CAP) as libc::c_int
}

/// Marks every descriptor from `first` up close-on-exec: Nautilus and its libraries may hold
/// descriptors without `FD_CLOEXEC`, and the batch must not keep them open. Marking instead of
/// closing keeps the standard library's exec-error pipe working until the exec.
fn close_on_exec_from(first: libc::c_int, limit: libc::c_int) {
    const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;
    // SAFETY: close_range only changes descriptor flags here (Linux 5.11+).
    let marked =
        unsafe { libc::syscall(libc::SYS_close_range, first as libc::c_uint, libc::c_uint::MAX, CLOSE_RANGE_CLOEXEC) };
    if marked != 0 {
        mark_each_close_on_exec(first, limit);
    }
}

/// Kernels before 5.11: one `fcntl` per possible descriptor below the limit.
fn mark_each_close_on_exec(first: libc::c_int, limit: libc::c_int) {
    for fd in first..limit {
        // SAFETY: fcntl on any integer is defined; unused descriptors fail with EBADF.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
                libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::time::{Duration, Instant};

    #[test]
    fn prefix_is_found_for_every_libdir_layout() {
        for (dir, prefix) in [
            ("/usr/lib/x86_64-linux-gnu/nautilus/extensions-4", "/usr"),
            ("/usr/lib64/nautilus/extensions-4", "/usr"),
            ("/usr/lib/nautilus/extensions-3.0", "/usr"),
            ("/usr/local/lib/aarch64-linux-gnu/nautilus/extensions-4", "/usr/local"),
            ("/opt/lighter/lib/nautilus/extensions-4", "/opt/lighter"),
        ] {
            assert_eq!(install_prefix(Path::new(dir)), Some(Path::new(prefix)), "{dir}");
        }
    }

    #[test]
    fn unknown_layouts_have_no_prefix() {
        for dir in [
            "/home/ana/src/lighter/target/release",
            "/usr/lib/x86_64-linux-gnu/nautilus",
            "/usr/lib/x86_64-linux-gnu/caja/extensions-2.0",
            "/usr/share/nautilus/extensions-4",
            "/nautilus/extensions-4",
        ] {
            assert_eq!(install_prefix(Path::new(dir)), None, "{dir}");
        }
    }

    fn executable(path: &Path) {
        std::fs::write(path, "#!/bin/sh\n").expect("write stub");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod stub");
    }

    #[test]
    fn installed_cli_wins_over_path_and_path_order_is_kept() {
        let root = tempfile::tempdir().expect("temp dir");
        let prefix = root.path().join("usr");
        let ext_dir = prefix.join("lib/x86_64-linux-gnu/nautilus/extensions-4");
        let (first, second) = (root.path().join("first"), root.path().join("second"));
        for dir in [&ext_dir, &prefix.join("bin"), &first, &second] {
            std::fs::create_dir_all(dir).expect("mkdir");
        }
        let module = ext_dir.join("libnautilus-lighter.so");
        let path_var = std::env::join_paths([&first, &second]).expect("PATH");

        // Not executable: skipped.
        std::fs::write(first.join(CLI), "").expect("write");
        executable(&second.join(CLI));
        assert_eq!(find_cli(Some(&module), Some(&path_var)), Some(second.join(CLI)));

        executable(&prefix.join("bin").join(CLI));
        assert_eq!(find_cli(Some(&module), Some(&path_var)), Some(prefix.join("bin").join(CLI)));
        assert_eq!(find_cli(None, Some(&path_var)), Some(second.join(CLI)));
        assert_eq!(find_cli(None, Some(OsStr::new("relative/bin"))), None);
        assert_eq!(find_cli(None, None), None);
    }

    #[test]
    fn arguments_follow_the_shell_contract() {
        let list = Path::new("/tmp/lighter-batch-0.list");
        for mode in Mode::ALL {
            let args = arguments(list, mode, None);
            assert_eq!(args, [OsString::from("--from-list"), list.into(), "--mode".into(), mode.as_str().into()]);
        }
        assert_eq!(
            arguments(list, Mode::Instant, Some("gif")),
            [
                OsString::from("--from-list"),
                list.into(),
                "--mode".into(),
                "instant".into(),
                "--shell-action".into(),
                "gif".into()
            ]
        );
    }

    fn wait_for(path: &Path) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(text) = std::fs::read_to_string(path)
                && text.ends_with("END\n")
            {
                return text;
            }
            assert!(Instant::now() < deadline, "the detached program did not report");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn spawned_program_is_detached() {
        let dir = tempfile::tempdir().expect("temp dir");
        let report = dir.path().join("report");
        let marker = dir.path().join("inheritable-marker");
        let stub = dir.path().join("stub");
        // Descriptors are read before the report redirection changes stdout. The listing also
        // shows the shell's own script and command-substitution descriptors.
        let script = r#"#!/bin/sh
std="$(readlink /proc/$$/fd/0):$(readlink /proc/$$/fd/1):$(readlink /proc/$$/fd/2)"
fds=$(for fd in /proc/$$/fd/*; do echo "fd:${fd##*/}:$(readlink "$fd")"; done)
{
  printf 'arg:%s\n' "$@"
  echo "cwd:$(pwd)"
  echo "ppid:$(cut -d' ' -f4 /proc/$$/stat)"
  echo "sid:$(cut -d' ' -f6 /proc/$$/stat)"
  echo "std:$std"
  echo "$fds"
  echo END
} > "REPORT.tmp"
mv "REPORT.tmp" "REPORT"
"#;
        std::fs::write(&stub, script.replace("REPORT", &report.display().to_string())).expect("write stub");
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod stub");

        // A descriptor without FD_CLOEXEC, as a C library inside Nautilus might hold one.
        let c_marker = CString::new(marker.as_os_str().as_bytes()).expect("path");
        // SAFETY: valid NUL-terminated path; the descriptor is closed below.
        let leaked = unsafe { libc::open(c_marker.as_ptr(), libc::O_CREAT | libc::O_WRONLY, 0o600) };
        assert!(leaked >= 3, "open marker");

        let args = [OsString::from("--from-list"), OsString::from("/tmp/a b.list"), "--mode".into(), "slab".into()];
        spawn_detached(&stub, &args).expect("spawn");
        // SAFETY: closing the descriptor opened above.
        unsafe { libc::close(leaked) };

        let text = wait_for(&report);
        let lines: Vec<&str> = text.lines().collect();
        let args: Vec<&str> = lines.iter().filter_map(|l| l.strip_prefix("arg:")).collect();
        assert_eq!(args, ["--from-list", "/tmp/a b.list", "--mode", "slab"]);
        assert!(lines.contains(&"cwd:/"), "{text}");

        let me = std::process::id().to_string();
        let ppid = lines.iter().find_map(|l| l.strip_prefix("ppid:")).expect("ppid");
        assert_ne!(ppid, me, "the program must not be our child");
        // SAFETY: getsid(0) has no preconditions.
        let our_sid = unsafe { libc::getsid(0) }.to_string();
        let sid = lines.iter().find_map(|l| l.strip_prefix("sid:")).expect("sid");
        assert_ne!(sid, our_sid, "the program must run in its own session");

        assert!(lines.contains(&"std:/dev/null:/dev/null:/dev/null"), "{text}");
        let fds: Vec<&str> = lines.iter().filter_map(|l| l.strip_prefix("fd:")).collect();
        assert!(fds.len() >= 3, "{text}");
        assert!(fds.iter().all(|fd| !fd.contains("inheritable-marker")), "descriptor leaked: {fds:?}");
        // No zombie is left behind: spawn_detached returned only after reaping the intermediate
        // child, and the program's parent is not us. (The single-threaded host test in
        // tests/nautilus_host.rs also checks that waitpid finds no child at all.)
    }

    /// A host whose ancestry ignores SIGCHLD and SIGHUP (a parent that ignores SIGCHLD,
    /// `nohup nautilus`) still reports the launch as done and an exec failure as an error, and
    /// the batch starts with default signal actions. Signal actions are process-wide, so the
    /// host side runs in a re-executed copy of this test binary.
    #[test]
    fn a_host_that_ignores_signals_still_launches_a_clean_batch() {
        const ROLE: &str = "LIGHTER_TEST_HOST_IGNORING_SIGNALS";
        const NAME: &str = "launch::tests::a_host_that_ignores_signals_still_launches_a_clean_batch";
        if let Some(stub) = std::env::var_os(ROLE) {
            // SAFETY: changes the signal actions of this re-executed test process only.
            unsafe {
                libc::signal(libc::SIGCHLD, libc::SIG_IGN);
                libc::signal(libc::SIGHUP, libc::SIG_IGN);
            }
            spawn_detached(Path::new(&stub), &[]).expect("launch from a host that ignores SIGCHLD");
            // An exec failure stays an error instead of a panic out of the standard library.
            let plain = Path::new(&stub).with_file_name("plain");
            std::fs::write(&plain, "data").expect("write");
            let error = spawn_detached(&plain, &[]).expect_err("a data file cannot be executed");
            assert_eq!(error.to_string(), "the system refused to start it");
            return;
        }

        let dir = tempfile::tempdir().expect("temp dir");
        let report = dir.path().join("report");
        let stub = dir.path().join("stub");
        let script = "#!/bin/sh\n{ grep '^SigIgn:' /proc/$$/status; echo END; } > \"REPORT.tmp\"\nmv \"REPORT.tmp\" \"REPORT\"\n";
        std::fs::write(&stub, script.replace("REPORT", &report.display().to_string())).expect("write stub");
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod stub");

        let host = Command::new(std::env::current_exe().expect("test binary"))
            .args([NAME, "--exact", "--test-threads=1", "--quiet"])
            .env(ROLE, &stub)
            .output()
            .expect("run the host process");
        assert!(
            host.status.success(),
            "the launch failed in a host that ignores SIGCHLD: {}{}",
            String::from_utf8_lossy(&host.stdout),
            String::from_utf8_lossy(&host.stderr)
        );

        let text = wait_for(&report);
        let mask = text.lines().find_map(|l| l.strip_prefix("SigIgn:")).expect("SigIgn line").trim();
        let mask = u64::from_str_radix(mask, 16).expect("hex mask");
        for signal in [libc::SIGCHLD, libc::SIGHUP] {
            assert_eq!(mask & (1 << (signal - 1)), 0, "signal {signal} is still ignored in the batch: {text}");
        }
    }

    fn is_close_on_exec(fd: libc::c_int) -> bool {
        // SAFETY: fcntl F_GETFD on an open descriptor.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert!(flags >= 0, "descriptor {fd} is not open");
        flags & libc::FD_CLOEXEC != 0
    }

    #[test]
    fn both_marking_paths_set_close_on_exec() {
        let dir = tempfile::tempdir().expect("temp dir");
        let c_path = CString::new(dir.path().join("f").as_os_str().as_bytes()).expect("path");
        for mark in [close_on_exec_from as fn(libc::c_int, libc::c_int), mark_each_close_on_exec] {
            // SAFETY: valid path; closed below.
            let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_CREAT | libc::O_WRONLY, 0o600) };
            assert!(fd >= 3);
            assert!(!is_close_on_exec(fd));
            mark(fd, fd + 1);
            assert!(is_close_on_exec(fd));
            // SAFETY: closing our own descriptor.
            unsafe { libc::close(fd) };
        }
    }

    #[test]
    fn exec_failures_are_reported() {
        let dir = tempfile::tempdir().expect("temp dir");
        let missing = dir.path().join("not-there");
        let error = spawn_detached(&missing, &[]).expect_err("missing program");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);

        let not_executable = dir.path().join("plain");
        std::fs::write(&not_executable, "data").expect("write");
        let error = spawn_detached(&not_executable, &[]).expect_err("not executable");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }
}
