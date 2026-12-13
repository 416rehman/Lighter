//! `lighter undo [<session>]`: put a batch's originals back (from the Trash / Recycle Bin when
//! they were overwritten) and move its outputs to the Trash, using the session's undo journal.

use std::time::SystemTime;

use clap::ArgMatches;
use lighter_core::format::format_file_count;
use lighter_core::undo::JournalSummary;

use crate::Exit;
use crate::console::{Stream, Style, stdout_is_terminal};
use crate::engine::Loaded;
use crate::uri::is_session_id;

pub fn run(loaded: Loaded, matches: &ArgMatches) -> Exit {
    let started = match loaded.start() {
        Ok(s) => s,
        Err(e) => return crate::fail(format!("{e:#}")),
    };
    let engine = started.engine.clone();
    let journals = engine.journals();
    let style = Style::for_stream(stdout_is_terminal(), Stream::Stdout);

    if matches.get_flag("list") {
        if journals.is_empty() {
            println!("No batches to undo");
            return Exit::Ok;
        }
        for j in &journals {
            println!("{}", list_line(j, &style));
        }
        return Exit::Ok;
    }

    let id = match matches.get_one::<String>("session") {
        Some(wanted) => match find(&journals, wanted) {
            Ok(id) => id,
            Err(e) => return crate::fail(e),
        },
        None => match journals.iter().find(|j| j.applied > 0) {
            Some(j) => j.session.clone(),
            None => {
                println!("Nothing to undo");
                return Exit::Nothing;
            }
        },
    };
    let result = engine.undo_session(&id);
    engine.shutdown();
    match result {
        Ok(report) => {
            println!("{}", report.summary(false));
            for f in &report.failures {
                println!("{}", style.error(&format!("  {}: {}", f.path.display(), f.message)));
            }
            if report.failures.is_empty() { Exit::Ok } else { Exit::Failed }
        }
        Err(e) => crate::fail(e),
    }
}

/// A full session id, or a unique prefix of one (`lighter undo 3f2a`).
fn find(journals: &[JournalSummary], wanted: &str) -> Result<String, String> {
    let wanted = wanted.trim().to_ascii_lowercase();
    if !is_session_id(&wanted) {
        return Err(format!("{wanted:?} is not a session id (see `lighter undo --list`)"));
    }
    if let Some(j) = journals.iter().find(|j| j.session == wanted) {
        return Ok(j.session.clone());
    }
    let matching: Vec<&JournalSummary> = journals.iter().filter(|j| j.session.starts_with(&wanted)).collect();
    match matching.as_slice() {
        [one] => Ok(one.session.clone()),
        [] => Err(format!("no batch {wanted} to undo (see `lighter undo --list`)")),
        _ => Err(format!("{wanted} matches {} batches; give more of the id", matching.len())),
    }
}

fn list_line(j: &JournalSummary, style: &Style) -> String {
    let state = match (j.applied, j.undone) {
        (0, u) => style.muted(&format!("{}, undone", format_file_count(u as u64))),
        (a, 0) => format_file_count(a as u64),
        (a, u) => format!("{} \u{b7} {u} undone", format_file_count(a as u64)),
    };
    format!("{}  {:>12}  {state}", j.session, ago(j.modified))
}

/// `just now`, `5 min ago`, `3 h ago`, `2 days ago`.
pub fn ago(when: SystemTime) -> String {
    let secs = SystemTime::now().duration_since(when).map(|d| d.as_secs()).unwrap_or(0);
    match secs {
        0..60 => "just now".to_owned(),
        60..3600 => format!("{} min ago", secs / 60),
        3600..86_400 => format!("{} h ago", secs / 3600),
        86_400..172_800 => "yesterday".to_owned(),
        _ => format!("{} days ago", secs / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn journal(id: &str) -> JournalSummary {
        JournalSummary { session: id.into(), created: 0, modified: SystemTime::now(), applied: 1, undone: 0 }
    }

    #[test]
    fn session_ids_match_by_unique_prefix() {
        let journals = [journal("3f2a00"), journal("3f2b00"), journal("aa")];
        assert_eq!(find(&journals, "aa").unwrap(), "aa");
        assert_eq!(find(&journals, "3F2A").unwrap(), "3f2a00");
        assert!(find(&journals, "3f2").unwrap_err().contains("matches 2"));
        assert!(find(&journals, "ff").is_err());
        assert!(find(&journals, "../x").is_err());
    }

    #[test]
    fn relative_times() {
        assert_eq!(ago(SystemTime::now()), "just now");
        assert_eq!(ago(SystemTime::now() - Duration::from_secs(300)), "5 min ago");
        assert_eq!(ago(SystemTime::now() - Duration::from_secs(3 * 86_400)), "3 days ago");
    }
}
