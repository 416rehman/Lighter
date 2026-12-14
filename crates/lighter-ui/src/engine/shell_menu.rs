//! File manager context menu query and toggle through the sibling `lighter` CLI.
//!
//! All OS calls run off the UI thread via the engine queue so `lighter-app` stays
//! responsive and shares exact behavior with `lighter shell install|uninstall|status`.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;

#[cfg(windows)]
const CLI_NAME: &str = "lighter.exe";
#[cfg(not(windows))]
const CLI_NAME: &str = "lighter";

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Default)]
struct State {
    installed: Option<bool>,
    busy: bool,
    queried: bool,
}

/// Manages context menu state and delegates changes to sibling `lighter shell`.
pub(crate) struct ShellMenu {
    cli: Option<PathBuf>,
    portable: bool,
    state: Mutex<State>,
}

impl ShellMenu {
    /// Finds sibling `lighter` next to `lighter-app`; disabled in isolated test backends
    /// so tests never touch the host file manager configuration.
    pub fn discover(isolated: bool) -> ShellMenu {
        let exe = (!isolated).then(|| std::env::current_exe().ok()).flatten();
        let cli = exe.as_ref().map(|p| p.with_file_name(CLI_NAME)).filter(|path| path.is_file());
        #[cfg(windows)]
        let portable = exe
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p.with_file_name("channel")).ok())
            .is_some_and(|channel| channel.trim() == "zip");
        #[cfg(not(windows))]
        let portable = false;
        ShellMenu::with_cli_and_portable(cli, portable)
    }

    #[cfg(test)]
    fn with_cli(cli: Option<PathBuf>) -> ShellMenu {
        ShellMenu::with_cli_and_portable(cli, false)
    }

    fn with_cli_and_portable(cli: Option<PathBuf>, portable: bool) -> ShellMenu {
        let state = State { installed: portable.then_some(false), ..State::default() };
        ShellMenu { cli, portable, state: Mutex::new(state) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn installed(&self) -> Option<bool> {
        self.lock().installed
    }

    /// Marks the initial query as started once so `global_tabs` / `settings` trigger it at most once.
    pub fn take_query_needed(&self) -> bool {
        if self.cli.is_none() {
            return false;
        }
        let mut s = self.lock();
        if s.queried {
            return false;
        }
        s.queried = true;
        true
    }

    /// Validates and stages a user toggle. Returns `Ok(true)` if the background command should run.
    pub fn begin_change(&self, enable: bool) -> Result<bool, &'static str> {
        let mut s = self.lock();
        if s.busy {
            return Err("Context menu update is already running");
        }
        if s.installed == Some(enable) {
            return Ok(false);
        }
        if self.portable {
            return Err(
                "The portable edition does not manage Explorer. Install Lighter via the Windows installer to enable the context menu.",
            );
        }
        if self.cli.is_none() {
            return Err("Context menu management is unavailable here");
        }
        s.busy = true;
        s.installed = Some(enable);
        Ok(true)
    }

    /// Stores the OS query result; returns `true` if the visible value changed.
    pub fn finish_query(&self, result: Result<bool, String>) -> bool {
        let mut s = self.lock();
        if s.busy {
            return false;
        }
        let next = result.ok().or_else(|| self.portable.then_some(false));
        let changed = s.installed != next;
        s.installed = next;
        changed
    }

    /// Applies the toggle outcome, reconciles state with `actual`, and returns a UI notice.
    pub fn finish_change(&self, enable: bool, apply: Result<String, String>, actual: Result<bool, String>) -> String {
        let mut s = self.lock();
        s.busy = false;
        s.queried = true;
        match (&apply, &actual) {
            (_, Ok(b)) => s.installed = Some(*b),
            (Err(_), Err(_)) => s.installed = Some(!enable),
            (Ok(_), Err(_)) => s.installed = Some(enable),
        }
        match apply {
            Err(err) => err,
            Ok(stdout) if actual == Ok(!enable) => note_from_output(&stdout)
                .unwrap_or_else(|| "Context menu could not be changed for this installation".to_owned()),
            Ok(_) => {
                if enable {
                    "Added Make Lighter to context menu".to_owned()
                } else {
                    "Removed Make Lighter from context menu".to_owned()
                }
            }
        }
    }

    pub fn query_os(&self) -> Result<bool, String> {
        let out = self.run(&["shell", "status", "--check"])?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(3) => Ok(false),
            _ => Err(clean_error(&out.stderr)),
        }
    }

    pub fn apply_os(&self, enable: bool) -> Result<String, String> {
        let action = if enable { "install" } else { "uninstall" };
        let out = self.run(&["shell", action])?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(clean_error(&out.stderr))
        }
    }

    fn run(&self, args: &[&str]) -> Result<Output, String> {
        let cli = self.cli.as_deref().ok_or("lighter CLI not found")?;
        let mut cmd = Command::new(cli);
        cmd.args(args).stdin(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.output().map_err(|e| format!("cannot run {}: {e}", cli.display()))
    }
}

fn clean_error(stderr: &[u8]) -> String {
    let raw = String::from_utf8_lossy(stderr);
    let line = raw.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("context menu command failed");
    line.strip_prefix("lighter:").map_or(line, str::trim).to_owned()
}

fn note_from_output(stdout: &str) -> Option<String> {
    stdout.lines().skip(1).map(str::trim).find(|l| !l.is_empty()).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_menu() -> ShellMenu {
        ShellMenu::with_cli(Some(PathBuf::from("lighter")))
    }

    #[test]
    fn portable_menu_shows_row_and_asks_user_to_install_on_toggle() {
        let menu = ShellMenu::with_cli_and_portable(None, true);
        assert_eq!(menu.installed(), Some(false));
        assert_eq!(menu.begin_change(false), Ok(false));
        let err = menu.begin_change(true).unwrap_err();
        assert!(err.contains("installer"), "{err}");
        assert!(!menu.finish_query(Err("probe failed".into())));
        assert_eq!(menu.installed(), Some(false));
    }

    #[test]
    fn unavailable_menu_skips_queries_and_rejects_changes() {
        let menu = ShellMenu::discover(true);
        assert_eq!(menu.installed(), None);
        assert!(!menu.take_query_needed());
        assert!(menu.begin_change(true).is_err());
    }

    #[test]
    fn query_runs_once_and_updates_cached_state() {
        let menu = fake_menu();
        assert!(menu.take_query_needed());
        assert!(!menu.take_query_needed());
        assert!(menu.finish_query(Ok(true)));
        assert_eq!(menu.installed(), Some(true));
        assert!(!menu.finish_query(Ok(true)));
        assert!(menu.finish_query(Ok(false)));
        assert_eq!(menu.installed(), Some(false));
    }

    #[test]
    fn toggle_no_ops_when_matching_and_blocks_while_busy() {
        let menu = fake_menu();
        menu.finish_query(Ok(false));
        assert_eq!(menu.begin_change(false), Ok(false));
        assert_eq!(menu.begin_change(true), Ok(true));
        assert_eq!(menu.installed(), Some(true));
        assert!(menu.begin_change(false).is_err());

        let notice = menu.finish_change(true, Ok(String::new()), Ok(true));
        assert_eq!(notice, "Added Make Lighter to context menu");
        assert_eq!(menu.installed(), Some(true));
    }

    #[test]
    fn failed_change_reverts_optimistic_state_and_reports_reason() {
        let menu = fake_menu();
        menu.finish_query(Ok(true));
        assert_eq!(menu.begin_change(false), Ok(true));
        let notice = menu.finish_change(false, Err("Run elevated".into()), Ok(true));
        assert_eq!(notice, "Run elevated");
        assert_eq!(menu.installed(), Some(true));

        assert_eq!(menu.begin_change(false), Ok(true));
        let notice = menu.finish_change(false, Err("Run elevated".into()), Err("probe failed".into()));
        assert_eq!(notice, "Run elevated");
        assert_eq!(menu.installed(), Some(true));
    }

    #[test]
    fn unchanged_system_package_surfaces_cli_note() {
        let menu = fake_menu();
        menu.finish_query(Ok(true));
        assert_eq!(menu.begin_change(false), Ok(true));
        let stdout = "Removed Make Lighter for this user\n  The lighter-app package's system-wide entries stay until the package is removed\n";
        let notice = menu.finish_change(false, Ok(stdout.into()), Ok(true));
        assert_eq!(notice, "The lighter-app package's system-wide entries stay until the package is removed");
        assert_eq!(menu.installed(), Some(true));
    }

    #[test]
    fn stderr_stripping_cleans_cli_prefix() {
        assert_eq!(clean_error(b"lighter: Portable edition cannot do that\n"), "Portable edition cannot do that");
        assert_eq!(clean_error(b""), "context menu command failed");
    }
}
