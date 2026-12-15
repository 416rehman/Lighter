//! Terminals: whether output is interactive, colours (only on a terminal, never with
//! `NO_COLOR`), the transient progress line on stderr, and the Windows console.

use std::io::{self, IsTerminal, Write};

/// ANSI styling for one stream; plain text when colours are off.
#[derive(Debug, Clone, Copy)]
pub struct Style {
    color: bool,
    truecolor: bool,
}

impl Style {
    pub const PLAIN: Style = Style { color: false, truecolor: false };

    /// Colours for a stream: off unless it is a terminal, off with `NO_COLOR` or `TERM=dumb`,
    /// forced on with `CLICOLOR_FORCE=1`.
    pub fn for_stream(is_terminal: bool, stream: Stream) -> Style {
        let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
        if env("NO_COLOR").is_some() {
            return Style::PLAIN;
        }
        let forced = env("CLICOLOR_FORCE").is_some_and(|v| v != "0");
        let dumb = std::env::var_os("TERM").is_some_and(|t| t == "dumb");
        if !forced && (!is_terminal || dumb) {
            return Style::PLAIN;
        }
        if !forced && !enable_ansi(stream) {
            return Style::PLAIN;
        }
        let truecolor = env("COLORTERM").is_some_and(|v| v == "truecolor" || v == "24bit")
            || env("WT_SESSION").is_some()
            || std::env::var_os("TERM_PROGRAM").is_some_and(|v| v == "vscode" || v == "iTerm.app" || v == "WezTerm");
        Style { color: true, truecolor }
    }

    fn paint(&self, text: &str, rgb: (u8, u8, u8), fallback: &str) -> String {
        if !self.color {
            return text.to_owned();
        }
        if self.truecolor {
            format!("\x1b[38;2;{};{};{}m{text}\x1b[0m", rgb.0, rgb.1, rgb.2)
        } else {
            format!("\x1b[{fallback}m{text}\x1b[0m")
        }
    }

    /// Reserve the savings accent for actual reductions.
    pub fn size_change(&self, text: &str, smaller: bool) -> String {
        if smaller { self.paint(text, (0x6B, 0x9B, 0x7B), "38;5;108") } else { text.to_owned() }
    }

    /// Muted text (#7E7E87, the AA-contrast muted ink): inherited values, already-optimal files.
    pub fn muted(&self, text: &str) -> String {
        self.paint(text, (0x7E, 0x7E, 0x87), "38;5;244")
    }

    /// Failures: a matte brick red, never neon.
    pub fn error(&self, text: &str) -> String {
        self.paint(text, (0xC2, 0x6E, 0x62), "38;5;167")
    }

    pub fn strong(&self, text: &str) -> String {
        if self.color { format!("\x1b[1m{text}\x1b[0m") } else { text.to_owned() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

pub fn stdout_is_terminal() -> bool {
    io::stdout().is_terminal()
}

pub fn stderr_is_terminal() -> bool {
    io::stderr().is_terminal()
}

/// Columns of the terminal on stderr or stdout; `None` when neither is one.
pub fn terminal_width() -> Option<usize> {
    if let Some(cols) = std::env::var("COLUMNS").ok().and_then(|c| c.parse::<usize>().ok()).filter(|&c| c >= 20) {
        return Some(cols);
    }
    sys::terminal_width()
}

/// Local wall-clock time, `14:02:31`.
pub fn clock() -> String {
    let (h, m, s) = sys::local_hms();
    format!("{h:02}:{m:02}:{s:02}")
}

/// One status line on stderr, redrawn in place and erased before other output.
pub struct ProgressLine {
    enabled: bool,
    ansi: bool,
    shown: usize,
}

impl ProgressLine {
    /// Shown only when stderr is an interactive terminal.
    pub fn new(enabled: bool) -> ProgressLine {
        let enabled = enabled && stderr_is_terminal() && std::env::var_os("TERM").is_none_or(|t| t != "dumb");
        let ansi = enabled && enable_ansi(Stream::Stderr);
        ProgressLine { enabled, ansi, shown: 0 }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn show(&mut self, text: &str) {
        if !self.enabled {
            return;
        }
        let width = terminal_width().unwrap_or(80).saturating_sub(1).max(10);
        let text: String = text.chars().take(width).collect();
        let len = text.chars().count();
        let mut err = io::stderr().lock();
        let _ = if self.ansi {
            write!(err, "\r\x1b[2K{text}")
        } else {
            write!(err, "\r{text}{}", " ".repeat(self.shown.saturating_sub(len)))
        };
        let _ = err.flush();
        self.shown = len;
    }

    pub fn clear(&mut self) {
        if !self.enabled || self.shown == 0 {
            return;
        }
        let mut err = io::stderr().lock();
        let _ = if self.ansi { write!(err, "\r\x1b[2K") } else { write!(err, "\r{}\r", " ".repeat(self.shown)) };
        let _ = err.flush();
        self.shown = 0;
    }
}

impl Drop for ProgressLine {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Turns on ANSI escape handling where the console needs it (Windows); true when escapes work.
fn enable_ansi(stream: Stream) -> bool {
    sys::enable_ansi(stream)
}

/// Started by the file manager or a notification button with a console of our own (Windows
/// gives console programs one): let it go so no window lingers. A console shared with a shell
/// is kept.
pub fn release_private_console() {
    sys::release_private_console();
}

#[cfg(windows)]
mod sys {
    use super::Stream;
    use windows::Win32::System::Console::{
        CONSOLE_MODE, CONSOLE_SCREEN_BUFFER_INFO, ENABLE_VIRTUAL_TERMINAL_PROCESSING, FreeConsole, GetConsoleMode,
        GetConsoleProcessList, GetConsoleScreenBufferInfo, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
        SetConsoleMode,
    };

    pub fn enable_ansi(stream: Stream) -> bool {
        let which = match stream {
            Stream::Stdout => STD_OUTPUT_HANDLE,
            Stream::Stderr => STD_ERROR_HANDLE,
        };
        // SAFETY: plain console API calls on this process's standard handle; `mode` is a valid
        // out-pointer.
        unsafe {
            let Ok(handle) = GetStdHandle(which) else { return false };
            let mut mode = CONSOLE_MODE(0);
            if GetConsoleMode(handle, &mut mode).is_err() {
                // Not a console (a pipe or a terminal emulator's pty): escapes pass through.
                return true;
            }
            if mode.0 & ENABLE_VIRTUAL_TERMINAL_PROCESSING.0 != 0 {
                return true;
            }
            SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING).is_ok()
        }
    }

    pub fn terminal_width() -> Option<usize> {
        for which in [STD_ERROR_HANDLE, STD_OUTPUT_HANDLE] {
            // SAFETY: `info` is a valid out-pointer; the handle is this process's own.
            unsafe {
                let Ok(handle) = GetStdHandle(which) else { continue };
                let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
                if GetConsoleScreenBufferInfo(handle, &mut info).is_ok() {
                    let cols = (info.srWindow.Right - info.srWindow.Left + 1) as usize;
                    if cols >= 20 {
                        return Some(cols);
                    }
                }
            }
        }
        None
    }

    pub fn local_hms() -> (u16, u16, u16) {
        // SAFETY: GetLocalTime only fills the returned struct.
        let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        (t.wHour, t.wMinute, t.wSecond)
    }

    pub fn release_private_console() {
        let mut pids = [0u32; 2];
        // SAFETY: the buffer is valid for its length; FreeConsole only detaches this process.
        unsafe {
            if GetConsoleProcessList(&mut pids) == 1 {
                let _ = FreeConsole();
            }
        }
    }
}

#[cfg(unix)]
mod sys {
    use super::Stream;

    pub fn enable_ansi(_stream: Stream) -> bool {
        true
    }

    pub fn terminal_width() -> Option<usize> {
        for fd in [libc::STDERR_FILENO, libc::STDOUT_FILENO] {
            // SAFETY: TIOCGWINSZ writes a winsize into the valid, zeroed struct.
            unsafe {
                let mut ws: libc::winsize = std::mem::zeroed();
                if libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_col >= 20 {
                    return Some(ws.ws_col as usize);
                }
            }
        }
        None
    }

    pub fn local_hms() -> (u16, u16, u16) {
        // SAFETY: `time` and `tm` are valid; localtime_r writes only into `tm`.
        unsafe {
            let now = libc::time(std::ptr::null_mut());
            let mut tm: libc::tm = std::mem::zeroed();
            if libc::localtime_r(&now, &mut tm).is_null() {
                return (0, 0, 0);
            }
            (tm.tm_hour as u16, tm.tm_min as u16, tm.tm_sec as u16)
        }
    }

    pub fn release_private_console() {}
}
