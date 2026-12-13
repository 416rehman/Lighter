//! Linux: `no_new_privs`, parent-death signal, rlimits, Landlock and seccomp-bpf
//!
//! Everything that allocates (Landlock rule set, BPF programs, rlimit values) is prepared in the
//! parent; the `pre_exec` hook that runs between `fork` and `exec` only issues syscalls.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::io;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, Once};

use landlock::{
    ABI, Access, AccessFs, AccessNet, RulesetAttr, RulesetCreated, RulesetCreatedAttr, Scope, path_beneath_rules,
};
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter, SeccompRule,
    TargetArch, sock_filter,
};

use super::process::{Role, SpawnSpec, existing_paths};
use super::unix::{apply_rlimits, rlimits};

/// Landlock ABI whose rights we know how to grant; older kernels get the subset they support.
const LANDLOCK_ABI: ABI = ABI::V6;

/// System locations a dynamically linked program needs to start (loader, libraries, locale
/// data, CPU topology for thread pools).
const SYSTEM_READ: [&str; 11] =
    ["/usr", "/lib", "/lib64", "/lib32", "/bin", "/etc", "/proc", "/sys", "/nix/store", "/opt", "/run/current-system"];
const DEVICES_READ: [&str; 3] = ["/dev/urandom", "/dev/random", "/dev/zero"];
const DEVICES_WRITE: [&str; 1] = ["/dev/null"];
/// GPU and media devices hardware encoders open (VA-API, NVENC/CUDA, V4L2 M2M).
const DEVICES_HARDWARE: [&str; 9] = [
    "/dev/dri",
    "/dev/nvidia0",
    "/dev/nvidia1",
    "/dev/nvidiactl",
    "/dev/nvidia-uvm",
    "/dev/nvidia-uvm-tools",
    "/dev/nvidia-modeset",
    "/dev/video10",
    "/dev/video11",
];

/// Installs the sandbox for a child about to be spawned from `command`.
pub(super) fn configure(command: &mut Command, spec: &SpawnSpec<'_>) -> io::Result<()> {
    // SAFETY: getpid has no preconditions.
    let parent = unsafe { libc::getpid() };
    let limits = rlimits(spec);
    let ruleset = Mutex::new(landlock_ruleset(spec)?);
    let filters = process_filters()?;
    let hook = move || -> io::Result<()> {
        // SAFETY: only async-signal-safe syscalls run between fork and exec.
        unsafe {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(io::Error::last_os_error());
            }
            // The parent may have exited before PDEATHSIG was armed.
            if libc::getppid() != parent {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        apply_rlimits(&limits)?;
        let ruleset = ruleset.lock().map(|mut r| r.take()).unwrap_or(None);
        if let Some(ruleset) = ruleset {
            ruleset.restrict_self().map_err(|_| io::Error::from_raw_os_error(libc::EPERM))?;
        }
        for filter in &filters {
            seccompiler::apply_filter(filter).map_err(|_| io::Error::from_raw_os_error(libc::EPERM))?;
        }
        Ok(())
    };
    // SAFETY: the hook only performs async-signal-safe operations (see above).
    unsafe { command.pre_exec(hook) };
    Ok(())
}

/// Read access to the program and the system, the request's inputs, and full access to its
/// scratch directories; everything else on the filesystem is denied. The rule set is built in
/// best-effort mode: kernels without Landlock enforce nothing here, while seccomp and rlimits
/// still apply.
fn landlock_ruleset(spec: &SpawnSpec<'_>) -> io::Result<Option<RulesetCreated>> {
    let abi = LANDLOCK_ABI;
    let read = AccessFs::from_read(abi);
    let all = AccessFs::from_all(abi);
    let map = |e: landlock::RulesetError| io::Error::other(format!("landlock: {e}"));

    let mut read_paths: Vec<PathBuf> = SYSTEM_READ.iter().map(PathBuf::from).collect();
    read_paths.extend(DEVICES_READ.iter().map(PathBuf::from));
    if let Some(dir) = spec.program.parent() {
        read_paths.push(dir.to_path_buf());
    }
    read_paths.extend(spec.read_paths.iter().cloned());
    let mut write_paths: Vec<PathBuf> = DEVICES_WRITE.iter().map(PathBuf::from).collect();
    write_paths.extend(spec.write_dirs.iter().cloned());
    if spec.role == (Role::Tool { hardware: true }) {
        write_paths.extend(DEVICES_HARDWARE.iter().map(PathBuf::from));
    }
    let read_paths = existing_paths(read_paths.iter().map(PathBuf::as_path));
    let write_paths = existing_paths(write_paths.iter().map(PathBuf::as_path));
    if let Some(path) = read_paths.iter().chain(&write_paths).find(|path| on_uncached_9p(path)) {
        static WARNED: Once = Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                path = %path.display(),
                "files on 9p mounts such as WSL's /mnt drives cannot be confined with Landlock; engines that \
                 touch them run without filesystem confinement (seccomp and resource limits still apply)"
            );
        });
        return Ok(None);
    }

    let ruleset = landlock::Ruleset::default()
        .handle_access(all)
        .map_err(map)?
        .handle_access(AccessNet::from_all(abi))
        .map_err(map)?
        .scope(Scope::from_all(abi))
        .map_err(map)?
        .create()
        .map_err(map)?
        .add_rules(path_beneath_rules(&read_paths, read))
        .map_err(map)?
        .add_rules(path_beneath_rules(&write_paths, all))
        .map_err(map)?;
    Ok(Some(ruleset))
}

/// Uncached 9p mounts (WSL's /mnt drives) give every lookup a fresh inode, so Landlock rules on
/// paths there never match and every access below them would be denied.
fn on_uncached_9p(path: &Path) -> bool {
    /// `V9FS_MAGIC` from linux/magic.h.
    const V9FS_MAGIC: libc::c_long = 0x0102_1997;
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `path` is NUL-terminated and `stat` is writable memory of the right size.
    if unsafe { libc::statfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: statfs succeeded, so it initialized `stat`.
    let stat = unsafe { stat.assume_init() };
    stat.f_type as libc::c_long == V9FS_MAGIC
}

/// Filters installed before `exec`, for tools and workers alike. Process creation is denied too,
/// mirroring the Windows job's one-process limit; workers add more once running
/// (`lockdown_worker`).
fn process_filters() -> io::Result<Vec<BpfProgram>> {
    let arch = target_arch()?;
    let mut rules = common_denials()?;
    rules.insert(libc::SYS_clone, clone_denials()?);
    for nr in FORK_SYSCALLS {
        rules.insert(*nr, Vec::new());
    }
    let mut filters = vec![compile(rules, libc::EPERM, arch)?, clone3_filter(arch)?];
    filters.extend(x32_filter());
    Ok(filters)
}

/// The worker's own lockdown once its standard handles are set up: no files, no exec, no
/// sockets, no signals to other processes, not dumpable.
pub(crate) fn lockdown_worker() -> Result<Vec<String>, String> {
    let fail = |what: &str, e: io::Error| format!("{what}: {e}");
    // SAFETY: plain prctl calls on the current process.
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(fail("cannot set no_new_privs", io::Error::last_os_error()));
        }
        // Keeps same-user processes from attaching to the worker or reading its memory.
        if libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) != 0 {
            return Err(fail("cannot clear the dumpable flag", io::Error::last_os_error()));
        }
    }
    let arch = target_arch().map_err(|e| fail("seccomp", e))?;
    let mut rules = common_denials().map_err(|e| fail("seccomp", e))?;
    rules.insert(libc::SYS_clone, clone_denials().map_err(|e| fail("seccomp", e))?);
    for nr in FORK_SYSCALLS.iter().chain(WORKER_DENIALS) {
        rules.insert(*nr, Vec::new());
    }
    // SAFETY: getpid has no preconditions.
    let own_pid = unsafe { libc::getpid() } as u64;
    let other_process = || -> io::Result<Vec<SeccompRule>> {
        Ok(vec![rule(vec![
            SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, own_pid).map_err(seccomp_error)?,
        ])?])
    };
    rules.insert(libc::SYS_kill, other_process().map_err(|e| fail("seccomp", e))?);
    rules.insert(libc::SYS_tgkill, other_process().map_err(|e| fail("seccomp", e))?);
    let mut filters = [compile(rules, libc::EPERM, arch), clone3_filter(arch)]
        .into_iter()
        .collect::<io::Result<Vec<_>>>()
        .map_err(|e| fail("seccomp", e))?;
    filters.extend(x32_filter());
    for filter in &filters {
        seccompiler::apply_filter_all_threads(filter).map_err(|e| format!("cannot install the seccomp filter: {e}"))?;
    }
    Ok(vec!["no-new-privs".into(), "not-dumpable".into(), "seccomp".into(), "no-files".into(), "no-network".into()])
}

// Syscalls newer than the `libc` crate's tables. Numbers from 424 up are the same on every
// architecture seccompiler supports.
const SYS_FCHMODAT2: i64 = 452;
const SYS_SETXATTRAT: i64 = 463;
const SYS_REMOVEXATTRAT: i64 = 466;
const SYS_OPEN_TREE_ATTR: i64 = 467;

#[cfg(target_arch = "x86_64")]
const FORK_SYSCALLS: &[i64] = &[libc::SYS_fork, libc::SYS_vfork];
#[cfg(not(target_arch = "x86_64"))]
const FORK_SYSCALLS: &[i64] = &[];

/// Workers do pipe I/O only after startup.
const WORKER_DENIALS: &[i64] = &[
    libc::SYS_execve,
    libc::SYS_execveat,
    libc::SYS_openat,
    libc::SYS_openat2,
    libc::SYS_socket,
    libc::SYS_socketpair,
    libc::SYS_connect,
    libc::SYS_bind,
    libc::SYS_listen,
    libc::SYS_accept,
    libc::SYS_accept4,
    libc::SYS_mkdirat,
    libc::SYS_unlinkat,
    libc::SYS_renameat,
    libc::SYS_renameat2,
    libc::SYS_linkat,
    libc::SYS_symlinkat,
    libc::SYS_truncate,
    libc::SYS_fchmodat,
    SYS_FCHMODAT2,
    libc::SYS_fchownat,
    libc::SYS_mknodat,
    libc::SYS_utimensat,
    libc::SYS_setxattr,
    libc::SYS_lsetxattr,
    SYS_SETXATTRAT,
    libc::SYS_removexattr,
    libc::SYS_lremovexattr,
    SYS_REMOVEXATTRAT,
    libc::SYS_tkill,
    libc::SYS_pidfd_send_signal,
    libc::SYS_pidfd_open,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_open,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_creat,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_mkdir,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_rmdir,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_unlink,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_rename,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_link,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_symlink,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_chmod,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_chown,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_lchown,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_mknod,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_utimes,
];

/// Denied for every sandboxed process: network sockets, debugging other processes, kernel and
/// mount control, namespaces, and interfaces that bypass seccomp (io_uring).
fn common_denials() -> io::Result<BTreeMap<i64, Vec<SeccompRule>>> {
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    let unconditional: &[i64] = &[
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_pidfd_getfd,
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_pivot_root,
        libc::SYS_chroot,
        libc::SYS_move_mount,
        libc::SYS_open_tree,
        SYS_OPEN_TREE_ATTR,
        libc::SYS_fsopen,
        libc::SYS_fsconfig,
        libc::SYS_fsmount,
        libc::SYS_fspick,
        libc::SYS_mount_setattr,
        libc::SYS_bpf,
        libc::SYS_keyctl,
        libc::SYS_add_key,
        libc::SYS_request_key,
        libc::SYS_unshare,
        libc::SYS_setns,
        libc::SYS_kexec_load,
        libc::SYS_kexec_file_load,
        libc::SYS_init_module,
        libc::SYS_finit_module,
        libc::SYS_delete_module,
        libc::SYS_perf_event_open,
        libc::SYS_userfaultfd,
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
        libc::SYS_reboot,
        libc::SYS_swapon,
        libc::SYS_swapoff,
        libc::SYS_acct,
        libc::SYS_quotactl,
        libc::SYS_syslog,
        libc::SYS_open_by_handle_at,
        libc::SYS_name_to_handle_at,
        libc::SYS_fanotify_init,
        libc::SYS_vhangup,
        libc::SYS_settimeofday,
        libc::SYS_clock_settime,
        libc::SYS_clock_adjtime,
        libc::SYS_adjtimex,
        libc::SYS_sethostname,
        libc::SYS_setdomainname,
        libc::SYS_personality,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_iopl,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_ioperm,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_uselib,
    ];
    for nr in unconditional {
        rules.insert(*nr, Vec::new());
    }
    // Only local (AF_UNIX) sockets; glibc's name service uses them, nothing reaches the network.
    rules.insert(
        libc::SYS_socket,
        vec![rule(vec![
            SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, libc::AF_UNIX as u64)
                .map_err(seccomp_error)?,
        ])?],
    );
    Ok(rules)
}

/// `clone` that creates a process (no `CLONE_THREAD`) or enters new namespaces.
fn clone_denials() -> io::Result<Vec<SeccompRule>> {
    let flag = |mask: u64, value: u64| -> io::Result<SeccompRule> {
        rule(vec![
            SeccompCondition::new(0, SeccompCmpArgLen::Qword, SeccompCmpOp::MaskedEq(mask), value)
                .map_err(seccomp_error)?,
        ])
    };
    let mut rules = vec![flag(libc::CLONE_THREAD as u64, 0)?];
    for ns in [
        libc::CLONE_NEWNS,
        libc::CLONE_NEWUTS,
        libc::CLONE_NEWIPC,
        libc::CLONE_NEWUSER,
        libc::CLONE_NEWPID,
        libc::CLONE_NEWNET,
        libc::CLONE_NEWCGROUP,
    ] {
        rules.push(flag(ns as u64, ns as u64)?);
    }
    Ok(rules)
}

/// x86-64 kernels with x32 support accept every syscall again with bit 30 set in its number,
/// under the same audit architecture. Those numbers never match the deny lists above, so they
/// are refused wholesale; Lighter never runs x32 code.
#[cfg(target_arch = "x86_64")]
fn x32_filter() -> Option<BpfProgram> {
    const LD_W_ABS: u16 = 0x20;
    const JEQ_K: u16 = 0x15;
    const JGE_K: u16 = 0x35;
    const RET_K: u16 = 0x06;
    const ARCH_OFFSET: u32 = 4;
    const NR_OFFSET: u32 = 0;
    const AUDIT_ARCH_X86_64: u32 = 62 | 0x8000_0000 | 0x4000_0000;
    const X32_SYSCALL_BIT: u32 = 0x4000_0000;
    let op = |code: u16, jt: u8, jf: u8, k: u32| sock_filter { code, jt, jf, k };
    Some(vec![
        op(LD_W_ABS, 0, 0, ARCH_OFFSET),
        // Other architectures are killed by the main filter's architecture check.
        op(JEQ_K, 0, 3, AUDIT_ARCH_X86_64),
        op(LD_W_ABS, 0, 0, NR_OFFSET),
        op(JGE_K, 0, 1, X32_SYSCALL_BIT),
        op(RET_K, 0, 0, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32),
        op(RET_K, 0, 0, libc::SECCOMP_RET_ALLOW),
    ])
}

#[cfg(not(target_arch = "x86_64"))]
fn x32_filter() -> Option<BpfProgram> {
    None
}

/// `clone3` passes its flags in memory where seccomp cannot inspect them; answering ENOSYS makes
/// glibc fall back to `clone`, which the filter above can check.
fn clone3_filter(arch: TargetArch) -> io::Result<BpfProgram> {
    let mut rules = BTreeMap::new();
    rules.insert(libc::SYS_clone3, Vec::new());
    compile(rules, libc::ENOSYS, arch)
}

fn compile(rules: BTreeMap<i64, Vec<SeccompRule>>, errno: i32, arch: TargetArch) -> io::Result<BpfProgram> {
    let filter = SeccompFilter::new(rules, SeccompAction::Allow, SeccompAction::Errno(errno as u32), arch)
        .map_err(seccomp_error)?;
    filter.try_into().map_err(seccomp_error)
}

fn rule(conditions: Vec<SeccompCondition>) -> io::Result<SeccompRule> {
    SeccompRule::new(conditions).map_err(seccomp_error)
}

fn target_arch() -> io::Result<TargetArch> {
    TargetArch::try_from(std::env::consts::ARCH).map_err(|_| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            format!("seccomp filters are not available for {}; native engines are disabled", std::env::consts::ARCH),
        )
    })
}

fn seccomp_error(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("seccomp: {e}"))
}

/// Resident memory of a process, read from `/proc/<pid>/statm`.
pub(super) fn resident_bytes(pid: i32) -> Option<u64> {
    let statm = std::fs::read_to_string(Path::new("/proc").join(pid.to_string()).join("statm")).ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    // SAFETY: sysconf has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    Some(pages * u64::try_from(page).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_compile_for_this_architecture() {
        let filters = process_filters().unwrap();
        assert_eq!(filters.len(), if cfg!(target_arch = "x86_64") { 3 } else { 2 });
        assert!(filters.iter().all(|f| !f.is_empty()));
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn x32_filter_jumps_stay_inside_the_program() {
        let program = x32_filter().unwrap();
        for (at, op) in program.iter().enumerate() {
            let is_jump = op.code & 0x07 == 0x05;
            if is_jump {
                assert!(at + 1 + usize::from(op.jt.max(op.jf)) < program.len(), "jump at {at} leaves the program");
            }
        }
        assert_eq!(program.last().unwrap().k, libc::SECCOMP_RET_ALLOW);
    }

    #[test]
    fn local_filesystems_are_not_9p() {
        assert!(!on_uncached_9p(Path::new("/proc")));
        assert!(!on_uncached_9p(Path::new("/nonexistent/path")));
    }

    #[test]
    fn resident_memory_of_self_is_readable() {
        // SAFETY: getpid has no preconditions.
        let pid = unsafe { libc::getpid() };
        assert!(resident_bytes(pid).unwrap() > 0);
    }
}
