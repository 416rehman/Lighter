//! `lighter shell install|uninstall|status`: Make Lighter in the file manager's context menu
//!
//! The flags are what installers and login hooks rely on:
//!
//! - `--quiet`: nothing on standard output; errors still go to standard error and the log.
//! - `--all-users`: register for every account of the PC (Windows per-machine installs, which
//!   need administrator rights). Linux and macOS packages provide their system-wide entries
//!   themselves, so there it is refused with that explanation.
//! - `--if-missing`: add only the parts that are missing, and nothing at all once the user has
//!   run `lighter shell uninstall`, which records that choice. The Linux login entry and the
//!   app's first launch use it, so a removal is never undone behind the user's back. A plain
//!   `lighter shell install` adds everything again and forgets the choice.
//!
//! Exit status: 0 when Make Lighter is in place (or deliberately left out by `--if-missing`), 1
//! on failure. Every per-user install and uninstall appends one line to
//! `<data dir>/logs/shell.log`; a per-machine run happens under msiexec, whose log captures
//! standard error.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::ArgMatches;

use crate::Exit;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod win;

#[cfg(windows)]
use win as platform;

#[cfg(target_os = "linux")]
use linux as platform;

#[cfg(target_os = "macos")]
use macos as platform;

/// How `shell install` and `shell uninstall` were asked to run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShellOptions {
    /// Print nothing on success.
    pub quiet: bool,
    /// Every account of the PC instead of the current user (Windows, administrator only).
    pub all_users: bool,
    /// Add only what is missing; nothing after an uninstall (install only).
    pub if_missing: bool,
}

/// The file whose presence says the user removed Make Lighter (`<data dir>/shell-opt-out`).
const OPT_OUT_FILE: &str = "shell-opt-out";
const LOG_FILE: &str = "shell.log";
/// shell.log is rotated to shell.log.old beyond this size.
const LOG_LIMIT: u64 = 256 * 1024;

#[cfg(target_os = "macos")]
const ALL_USERS_IS_WINDOWS_ONLY: &str = "--all-users is for per-machine installs on Windows. On a Mac, Lighter.app in \
     /Applications offers Make Lighter to every account through Finder's Services menu, and \
     `lighter shell install` adds the Quick Action for your account";
#[cfg(not(target_os = "macos"))]
const ALL_USERS_IS_WINDOWS_ONLY: &str = "--all-users is for per-machine installs on Windows. On Linux the lighter-app \
     .deb and .rpm install the system-wide entries, and `lighter shell install` adds them for your account";

pub fn run(matches: &ArgMatches) -> Exit {
    let Some((action, m)) = matches.subcommand() else {
        return crate::fail("give install, uninstall or status");
    };
    let flag = |id: &str| m.try_get_one::<bool>(id).ok().flatten().copied().unwrap_or(false);
    let options = ShellOptions { quiet: flag("quiet"), all_users: flag("all-users"), if_missing: flag("if-missing") };
    let records = Records::for_options(&options);
    let result = match action {
        "install" => install(&options, &records),
        "uninstall" => uninstall(&options, &records),
        "status" if flag("check") => {
            return match platform_installed() {
                Ok(true) => Exit::Ok,
                Ok(false) => Exit::Nothing,
                Err(e) => crate::fail(e),
            };
        }
        "status" => platform_status().map(|mut text| {
            if records.opted_out() {
                text.push_str(
                    "Removed with `lighter shell uninstall`: nothing adds Make Lighter back until \
                     `lighter shell install`\n",
                );
            }
            text
        }),
        other => Err(format!("unknown shell command {other}")),
    };
    if action != "status" {
        records.log(&describe(action, &options), &result);
    }
    match result {
        Ok(text) => {
            if !options.quiet && !text.trim().is_empty() {
                println!("{}", text.trim_end());
            }
            Exit::Ok
        }
        Err(e) => crate::fail(e),
    }
}

fn install(options: &ShellOptions, records: &Records) -> Result<String, String> {
    if options.all_users && !cfg!(windows) {
        return Err(ALL_USERS_IS_WINDOWS_ONLY.to_owned());
    }
    if options.if_missing && records.opted_out() {
        return Ok("Make Lighter was removed with `lighter shell uninstall`; \
                   run `lighter shell install` to add it again\n"
            .to_owned());
    }
    let mut text = platform_install(options)?;
    if !options.if_missing
        && let Err(e) = records.forget_opt_out()
    {
        text.push_str(&format!("  {e}\n"));
    }
    Ok(text)
}

fn uninstall(options: &ShellOptions, records: &Records) -> Result<String, String> {
    if options.all_users && !cfg!(windows) {
        return Err(ALL_USERS_IS_WINDOWS_ONLY.to_owned());
    }
    let mut text = platform_uninstall(options)?;
    if let Err(e) = records.record_opt_out() {
        text.push_str(&format!("  {e}; the login entry may add Make Lighter again\n"));
    }
    Ok(text)
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn platform_install(options: &ShellOptions) -> Result<String, String> {
    platform::install(options)
}
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn platform_uninstall(options: &ShellOptions) -> Result<String, String> {
    platform::uninstall(options)
}
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn platform_status() -> Result<String, String> {
    platform::status()
}
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn platform_installed() -> Result<bool, String> {
    platform::menu_installed()
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
const UNSUPPORTED: &str = "Make Lighter is available for Windows Explorer, macOS Finder and Linux file managers only";
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn platform_install(_: &ShellOptions) -> Result<String, String> {
    Err(UNSUPPORTED.to_owned())
}
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn platform_uninstall(_: &ShellOptions) -> Result<String, String> {
    Err(UNSUPPORTED.to_owned())
}
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn platform_status() -> Result<String, String> {
    Err(UNSUPPORTED.to_owned())
}
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn platform_installed() -> Result<bool, String> {
    Err(UNSUPPORTED.to_owned())
}

/// The command line as logged: `install --quiet --if-missing`.
fn describe(action: &str, options: &ShellOptions) -> String {
    let mut text = action.to_owned();
    for (on, flag) in
        [(options.all_users, "--all-users"), (options.if_missing, "--if-missing"), (options.quiet, "--quiet")]
    {
        if on {
            text.push(' ');
            text.push_str(flag);
        }
    }
    text
}

/// The per-user opt-out record and log. A per-machine run has neither: it does not speak for any
/// one user, and it runs as SYSTEM.
struct Records {
    opt_out: Option<PathBuf>,
    log: Option<PathBuf>,
}

impl Records {
    fn for_options(options: &ShellOptions) -> Records {
        match lighter_core::paths::Paths::system() {
            Ok(paths) if !options.all_users => Records::in_dir(&paths.data_dir),
            _ => Records { opt_out: None, log: None },
        }
    }

    fn in_dir(data_dir: &Path) -> Records {
        Records { opt_out: Some(data_dir.join(OPT_OUT_FILE)), log: Some(data_dir.join("logs").join(LOG_FILE)) }
    }

    fn opted_out(&self) -> bool {
        self.opt_out.as_deref().is_some_and(Path::exists)
    }

    fn record_opt_out(&self) -> Result<(), String> {
        let Some(path) = &self.opt_out else { return Ok(()) };
        let text = format!(
            "Make Lighter was removed with `lighter shell uninstall` on {}.\n\
             While this file exists, login and first-launch setup leave the context menus alone.\n\
             `lighter shell install` adds Make Lighter again and deletes this file.\n",
            utc_timestamp(SystemTime::now())
        );
        let write = || -> std::io::Result<()> {
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            fs::write(path, text)
        };
        write().map_err(|e| format!("cannot record the removal in {}: {e}", path.display()))
    }

    fn forget_opt_out(&self) -> Result<(), String> {
        let Some(path) = &self.opt_out else { return Ok(()) };
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => {
                Err(format!("cannot remove {}: {e}; login setup will keep skipping Make Lighter", path.display()))
            }
        }
    }

    /// Appends one line; logging never fails the command.
    fn log(&self, command: &str, result: &Result<String, String>) {
        let Some(path) = &self.log else { return };
        let outcome = match result {
            Ok(text) => text.lines().next().unwrap_or("done").trim().to_owned(),
            Err(e) => format!("failed: {e}"),
        };
        let line = format!("{} lighter shell {command}: {outcome}\n", utc_timestamp(SystemTime::now()));
        let _ = append_log(path, &line);
    }
}

fn append_log(path: &Path, line: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    if fs::metadata(path).is_ok_and(|m| m.len() > LOG_LIMIT) {
        let mut old = path.as_os_str().to_owned();
        old.push(".old");
        fs::rename(path, old)?;
    }
    fs::OpenOptions::new().create(true).append(true).open(path)?.write_all(line.as_bytes())
}

/// `2026-12-12T09:30:00Z`.
fn utc_timestamp(time: SystemTime) -> String {
    let secs = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // Civil date from days since 1970-01-01 (H. Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rest / 3_600, rest % 3_600 / 60, rest % 60)
}

/// The AppImage file a `lighter` at `exe` runs from: `$APPIMAGE`, when `exe` is inside the
/// AppImage's mount point `$APPDIR`. Programs started from an AppImage app (a terminal, say)
/// inherit both variables but live elsewhere, so they are not mistaken for it.
#[cfg(target_os = "linux")]
pub fn appimage_of(
    exe: &Path,
    appimage: Option<std::ffi::OsString>,
    appdir: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let appimage = PathBuf::from(appimage?);
    let appdir = PathBuf::from(appdir?);
    let appdir = fs::canonicalize(&appdir).unwrap_or(appdir);
    (appimage.is_absolute() && appdir.is_absolute() && exe.starts_with(&appdir)).then_some(appimage)
}

/// The path of the running executable, with a symlinked `lighter` resolved.
pub fn exe_path() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find lighter's own path: {e}"))?;
    let exe = fs::canonicalize(&exe).unwrap_or(exe);
    Ok(lighter_core::paths::display_path(&exe))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn timestamps_are_utc_rfc3339() {
        assert_eq!(utc_timestamp(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        assert_eq!(utc_timestamp(UNIX_EPOCH + Duration::from_secs(951_782_400)), "2000-02-29T00:00:00Z");
        assert_eq!(utc_timestamp(UNIX_EPOCH + Duration::from_secs(1_797_070_245)), "2026-12-12T10:10:45Z");
    }

    #[test]
    fn uninstall_records_the_choice_and_install_forgets_it() {
        let dir = tempfile::tempdir().unwrap();
        let records = Records::in_dir(dir.path());
        assert!(!records.opted_out());
        records.record_opt_out().unwrap();
        assert!(records.opted_out());
        let text = fs::read_to_string(dir.path().join(OPT_OUT_FILE)).unwrap();
        assert!(text.contains("lighter shell install"), "{text}");
        records.forget_opt_out().unwrap();
        assert!(!records.opted_out());
        records.forget_opt_out().unwrap();
    }

    #[test]
    fn if_missing_does_nothing_after_an_uninstall() {
        let dir = tempfile::tempdir().unwrap();
        let records = Records::in_dir(dir.path());
        records.record_opt_out().unwrap();
        let options = ShellOptions { quiet: true, all_users: false, if_missing: true };
        // Returns before the platform code runs, so nothing is written anywhere.
        let text = install(&options, &records).unwrap();
        assert!(text.contains("lighter shell install"), "{text}");
        assert!(records.opted_out());
        let entries: Vec<_> = fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(entries, [std::ffi::OsString::from(OPT_OUT_FILE)]);
    }

    #[test]
    fn log_lines_name_the_command_and_rotate() {
        let dir = tempfile::tempdir().unwrap();
        let records = Records::in_dir(dir.path());
        let options = ShellOptions { quiet: true, all_users: false, if_missing: true };
        records.log(&describe("install", &options), &Ok("Make Lighter is in the menus\n  more\n".to_owned()));
        records.log("uninstall", &Err("no home".to_owned()));
        let log = dir.path().join("logs").join(LOG_FILE);
        let text = fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(lines[0].ends_with("lighter shell install --if-missing --quiet: Make Lighter is in the menus"));
        assert!(lines[1].ends_with("lighter shell uninstall: failed: no home"));
        fs::write(&log, vec![b'x'; LOG_LIMIT as usize + 1]).unwrap();
        records.log("install", &Ok(String::new()));
        assert!(fs::read_to_string(&log).unwrap().ends_with("lighter shell install: done\n"));
        assert!(dir.path().join("logs").join("shell.log.old").is_file());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn appimage_is_recognized_only_from_inside_its_mount() {
        let mount = tempfile::tempdir().unwrap();
        let mount_path = fs::canonicalize(mount.path()).unwrap();
        let exe = mount_path.join("usr/lib/lighter/lighter");
        let file = Some(std::ffi::OsString::from("/home/ana/Lighter-1.0.0-x86_64.AppImage"));
        let appdir = Some(mount.path().as_os_str().to_owned());
        assert_eq!(
            appimage_of(&exe, file.clone(), appdir.clone()),
            Some(PathBuf::from("/home/ana/Lighter-1.0.0-x86_64.AppImage"))
        );
        // A tarball's lighter started from a terminal an AppImage app opened.
        assert_eq!(appimage_of(Path::new("/opt/lighter/lighter"), file.clone(), appdir), None);
        assert_eq!(appimage_of(&exe, file, None), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn all_users_is_refused_off_windows() {
        let records = Records { opt_out: None, log: None };
        let options = ShellOptions { all_users: true, ..ShellOptions::default() };
        assert!(install(&options, &records).unwrap_err().starts_with("--all-users is for per-machine installs"));
        assert!(uninstall(&options, &records).unwrap_err().starts_with("--all-users is for per-machine installs"));
    }
}
