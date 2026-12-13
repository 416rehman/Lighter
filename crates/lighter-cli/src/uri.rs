//! `lighter://` links: the Undo and Open buttons of a batch notification
//! (`lighter --uri lighter://undo/<session>[,<session>...]`, `lighter://open/...`). They run
//! after the batch process has exited, so both work from the sessions' undo journals.

use std::path::PathBuf;

use lighter_core::session::Engine;
use lighter_core::undo::{self, UndoError, UndoReport};

use crate::Exit;
use crate::console::{stderr_is_terminal, stdout_is_terminal};
use crate::engine::{Loaded, eprintln_lossy};
use crate::toast::{self, Notification};

/// What a link asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Undo(Vec<String>),
    Open(Vec<String>),
}

/// Parses `lighter://undo/<ids>` or `lighter://open/<ids>`; ids are comma-separated session
/// ids (hex and dashes only, so an id can never name a path outside the journal folder).
pub fn parse(uri: &str) -> Result<Action, String> {
    let decoded = percent_decode(uri.trim());
    let rest = decoded
        .get(..10)
        .filter(|scheme| scheme.eq_ignore_ascii_case("lighter://"))
        .map(|_| &decoded[10..])
        .ok_or_else(|| format!("not a lighter:// link: {uri}"))?;
    let rest = rest.split(['?', '#']).next().unwrap_or_default().trim_end_matches('/');
    let (verb, ids) = rest.split_once('/').ok_or_else(|| format!("{uri} names no session"))?;
    let ids: Vec<String> = ids.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect();
    if ids.is_empty() {
        return Err(format!("{uri} names no session"));
    }
    if let Some(bad) = ids.iter().find(|id| !is_session_id(id)) {
        return Err(format!("{bad:?} is not a session id"));
    }
    match verb.to_ascii_lowercase().as_str() {
        "undo" => Ok(Action::Undo(ids)),
        "open" => Ok(Action::Open(ids)),
        other => Err(format!("unknown lighter:// action {other:?} (expected undo or open)")),
    }
}

pub fn is_session_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push(hi << 4 | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Undoes every session; the line reporting all of them. A session that cannot be undone is
/// named even when the others were, since its files stay as they are.
pub fn undo(engine: &Engine, ids: &[String]) -> Result<String, String> {
    let outcomes: Vec<_> = ids.iter().map(|id| engine.undo_session(id)).collect();
    combine(outcomes)
}

fn combine(outcomes: Vec<Result<UndoReport, UndoError>>) -> Result<String, String> {
    let mut total = UndoReport::default();
    let mut errors = Vec::new();
    let mut already_undone = 0;
    for outcome in outcomes {
        match outcome {
            Ok(r) => {
                total.files += r.files;
                total.originals += r.originals;
                total.outputs += r.outputs;
                total.failures.extend(r.failures);
            }
            // Undone before (a second click, or `lighter undo`): nothing is wrong.
            Err(UndoError::Nothing(_)) => already_undone += 1,
            Err(e) => errors.push(e.to_string()),
        }
    }
    if total.files == 0 {
        return match errors.is_empty() {
            true if already_undone > 0 => Err("this batch was already undone".to_owned()),
            true => Err("nothing to undo".to_owned()),
            false => Err(errors.join("; ")),
        };
    }
    let mut line = total.summary(false);
    for e in errors {
        line.push_str(&format!(" \u{b7} {e}"));
    }
    Ok(line)
}

/// What Open shows: the results that are on disk now (the originals again after an undo).
pub fn open_targets(engine: &Engine, ids: &[String]) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    for id in ids {
        let path = engine.paths().journal_file(id);
        let state = undo::read_state(&path).map_err(|_| format!("no results recorded for session {id}"))?;
        for f in state.files.values() {
            let p = if f.undone { &f.entry.original } else { &f.entry.output };
            if p.exists() {
                out.push(p.clone());
            }
        }
    }
    if out.is_empty() {
        return Err("the files of this batch are no longer there".to_owned());
    }
    Ok(out)
}

/// Runs a link's action; returns the line to show.
pub fn perform(engine: &Engine, action: &Action) -> Result<String, String> {
    match action {
        Action::Undo(ids) => undo(engine, ids),
        Action::Open(ids) => {
            let targets = open_targets(engine, ids)?;
            crate::reveal::show(&targets)?;
            Ok(String::new())
        }
    }
}

/// `notify`: report through a notification when no terminal is attached (`--no-toast` turns it
/// off).
pub async fn run(loaded: Loaded, uri: &str, notify: bool) -> Exit {
    let interactive = stdout_is_terminal() || stderr_is_terminal() || !notify;
    let action = match parse(uri) {
        Ok(a) => a,
        Err(e) => return report(interactive, Err(e)).await,
    };
    let started = match loaded.start() {
        Ok(s) => s,
        Err(e) => return report(interactive, Err(format!("{e:#}"))).await,
    };
    let engine = started.engine.clone();
    let outcome = {
        let engine = engine.clone();
        tokio::task::spawn_blocking(move || perform(&engine, &action)).await.unwrap_or_else(|e| Err(e.to_string()))
    };
    engine.shutdown();
    report(interactive, outcome).await
}

/// From a terminal the result is printed; from a notification button it is a notification.
async fn report(interactive: bool, outcome: Result<String, String>) -> Exit {
    match outcome {
        Ok(line) if line.is_empty() => Exit::Ok,
        Ok(line) => {
            if interactive {
                eprintln_lossy(&line);
            } else {
                let _ = toast::show(&Notification::message(line, None), None).await;
            }
            Exit::Ok
        }
        Err(e) => {
            if !interactive {
                let _ = toast::show(&Notification::message("Lighter could not do that", Some(e.clone())), None).await;
            }
            crate::fail(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_undo_and_open_links() {
        assert_eq!(parse("lighter://undo/0a1b").unwrap(), Action::Undo(vec!["0a1b".into()]));
        assert_eq!(parse("LIGHTER://Open/ab,cd/").unwrap(), Action::Open(vec!["ab".into(), "cd".into()]));
        assert_eq!(parse("lighter://undo/ab%2Ccd").unwrap(), Action::Undo(vec!["ab".into(), "cd".into()]));
        assert!(parse("lighter://undo/").is_err());
        assert!(parse("lighter://undo/..%2F..%2Fx").is_err());
        assert!(parse("lighter://delete/ab").is_err());
        assert!(parse("https://undo/ab").is_err());
    }

    #[test]
    fn undo_reports_every_session_of_the_link() {
        let moved = |n| Ok(UndoReport { files: n, originals: n, ..UndoReport::default() });
        let busy = || Err(UndoError::Busy("bb".into()));
        assert_eq!(combine(vec![moved(2), moved(1)]).unwrap(), "Moved 3 originals back");
        // One session undone, one held by a running process: both are said.
        let partial = combine(vec![moved(2), busy()]).unwrap();
        assert!(partial.starts_with("Moved 2 originals back") && partial.contains("bb"), "{partial}");
        assert!(combine(vec![busy()]).unwrap_err().contains("bb"));
        let twice = combine(vec![Err(UndoError::Nothing("undo")), Err(UndoError::Nothing("undo"))]);
        assert_eq!(twice.unwrap_err(), "this batch was already undone");
        assert_eq!(combine(vec![moved(1), Err(UndoError::Nothing("undo"))]).unwrap(), "Moved 1 original back");
    }
}
