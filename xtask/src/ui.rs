//! Terminal output in cargo's style: right-aligned green verbs for progress on stderr,
//! `warning:`/`error:` prefixes, results (tables) on stdout. Colour only on a terminal and
//! never when `NO_COLOR` is set.

use std::fmt::Display;
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::sync::OnceLock;

const GREEN: &str = "\x1b[1;32m";
const YELLOW: &str = "\x1b[1;33m";
const RED: &str = "\x1b[1;31m";
const CYAN: &str = "\x1b[1;36m";
const RESET: &str = "\x1b[0m";

fn color() -> bool {
    static COLOR: OnceLock<bool> = OnceLock::new();
    *COLOR.get_or_init(|| std::env::var_os("NO_COLOR").is_none() && std::io::stderr().is_terminal())
}

fn paint(code: &str, text: &str) -> String {
    if color() { format!("{code}{text}{RESET}") } else { text.to_owned() }
}

/// `   Verifying ffmpeg-n8.1.4-…zip` - one line of progress.
pub fn status(verb: &str, message: impl Display) {
    let _ = writeln!(std::io::stderr(), "{} {message}", paint(GREEN, &format!("{verb:>12}")));
}

pub fn warn(message: impl Display) {
    let _ = writeln!(std::io::stderr(), "{} {message}", paint(YELLOW, "warning:"));
}

pub fn note(message: impl Display) {
    let _ = writeln!(std::io::stderr(), "{} {message}", paint(CYAN, "note:"));
}

pub fn error(error: &anyhow::Error) {
    let mut out = std::io::stderr().lock();
    let _ = writeln!(out, "{} {error}", paint(RED, "error:"));
    for cause in error.chain().skip(1) {
        let _ = writeln!(out, "  caused by: {cause}");
    }
}

/// Whether progress that redraws one line (`\r`) is appropriate.
pub fn interactive() -> bool {
    std::io::stderr().is_terminal()
}

/// Rewrites the current stderr line (terminals only).
pub fn progress_line(verb: &str, message: impl Display) {
    if interactive() {
        let _ = write!(std::io::stderr(), "\r{} {message}\x1b[K", paint(CYAN, &format!("{verb:>12}")));
        let _ = std::io::stderr().flush();
    }
}

pub fn clear_progress_line() {
    if interactive() {
        let _ = write!(std::io::stderr(), "\r\x1b[K");
    }
}

/// SI byte sizes, as the product shows them (`197.5 MB`).
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    if n < 1000 {
        return format!("{n} B");
    }
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// A path relative to the current directory when it is inside it, for shorter messages.
pub fn path(path: &Path) -> String {
    let cwd = std::env::current_dir().ok();
    let shown = cwd.as_deref().and_then(|cwd| path.strip_prefix(cwd).ok()).filter(|p| !p.as_os_str().is_empty());
    shown.unwrap_or(path).display().to_string()
}

/// A plain-text table with left-aligned text and right-aligned numeric columns.
pub struct Table {
    headers: Vec<String>,
    right: Vec<bool>,
    rows: Vec<Vec<String>>,
}

impl Table {
    /// `columns` pairs a header with whether the column is right-aligned (numbers).
    pub fn new(columns: &[(&str, bool)]) -> Table {
        Table {
            headers: columns.iter().map(|(h, _)| (*h).to_owned()).collect(),
            right: columns.iter().map(|(_, r)| *r).collect(),
            rows: Vec::new(),
        }
    }

    pub fn row(&mut self, cells: Vec<String>) {
        self.rows.push(cells);
    }

    pub fn render(&self) -> String {
        let mut widths: Vec<usize> = self.headers.iter().map(|h| h.chars().count()).collect();
        for row in &self.rows {
            for (i, cell) in row.iter().enumerate() {
                if let Some(w) = widths.get_mut(i) {
                    *w = (*w).max(cell.chars().count());
                }
            }
        }
        let line = |cells: &[String]| {
            let mut out = String::new();
            for (i, cell) in cells.iter().enumerate() {
                let width = widths.get(i).copied().unwrap_or(0);
                let pad = width.saturating_sub(cell.chars().count());
                if i > 0 {
                    out.push_str("  ");
                }
                if self.right.get(i).copied().unwrap_or(false) {
                    out.push_str(&" ".repeat(pad));
                    out.push_str(cell);
                } else {
                    out.push_str(cell);
                    if i + 1 < cells.len() {
                        out.push_str(&" ".repeat(pad));
                    }
                }
            }
            out.push('\n');
            out
        };
        let mut out = line(&self.headers);
        for row in &self.rows {
            out.push_str(&line(row));
        }
        out
    }

    pub fn print(&self) {
        print!("{}", self.render());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_si() {
        assert_eq!(bytes(999), "999 B");
        assert_eq!(bytes(1000), "1.0 kB");
        assert_eq!(bytes(197_549_487), "197.5 MB");
        assert_eq!(bytes(15_000_000), "15.0 MB");
    }

    #[test]
    fn tables_align_numbers_right() {
        let mut t = Table::new(&[("name", false), ("size", true)]);
        t.row(vec!["lighter.exe".into(), "9.1 MB".into()]);
        t.row(vec!["a".into(), "12.0 kB".into()]);
        assert_eq!(t.render(), "name            size\nlighter.exe   9.1 MB\na            12.0 kB\n");
    }
}
