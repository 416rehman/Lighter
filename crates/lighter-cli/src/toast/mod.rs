//! The one notification a context-menu batch shows when it finishes: the batch
//! summary (`12 files · 48.2 MB → 7.1 MB (−85%)`) with **Undo** and **Open**.
//!
//! - Windows: WinRT `ToastNotificationManager` (AUMID `Lighter.Lighter`, or the sparse package's
//!   identity); the buttons are `lighter://undo/<sessions>` and `lighter://open/<sessions>`
//!   protocol activations, handled by `lighter --uri` after this process has exited.
//! - Linux: `org.freedesktop.Notifications` over D-Bus. The process stays for a minute to act
//!   on a button itself, then leaves the summary without buttons.
//! - macOS: `UNUserNotificationCenter` when `lighter` runs inside `Lighter.app` (it needs a
//!   bundle); a bare `lighter` falls back to a plain `osascript` notification without buttons.

use lighter_core::format::{format_count_grouped, format_file_count};
use lighter_core::session::Engine;

use crate::report::Tally;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod win;

/// What a notification says and offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    pub title: String,
    pub body: Option<String>,
    /// `lighter://undo/<sessions>` when something was written.
    pub undo: Option<String>,
    /// `lighter://open/<sessions>` when something was written.
    pub open: Option<String>,
}

impl Notification {
    /// The end of a batch.
    pub fn for_batch(tally: &Tally, sessions: &[String]) -> Notification {
        let mut details = Vec::new();
        let failed = tally.failed + tally.missing;
        if failed > 0 {
            details.push(format!("{} failed", format_count_grouped(failed)));
        }
        if tally.optimal > 0 {
            details.push(format!("{} already optimal", format_count_grouped(tally.optimal)));
        }
        if tally.unsupported > 0 {
            details.push(format!("{} skipped", format_count_grouped(tally.unsupported)));
        }
        let title = if tally.processed() > 0 {
            tally.headline()
        } else if tally.unsupported > 0 {
            "Nothing to compress".to_owned()
        } else if failed > 0 {
            format!("{} could not be read", format_file_count(failed))
        } else {
            "Nothing to compress: no files found".to_owned()
        };
        let (undo, open) = if sessions.is_empty() {
            (None, None)
        } else {
            let ids = sessions.join(",");
            (Some(format!("lighter://undo/{ids}")), Some(format!("lighter://open/{ids}")))
        };
        Notification { title, body: (!details.is_empty()).then(|| details.join(" \u{b7} ")), undo, open }
    }

    /// A message without buttons (the result of an Undo click, an error).
    pub fn message(title: impl Into<String>, body: Option<String>) -> Notification {
        Notification { title: title.into(), body, undo: None, open: None }
    }
}

/// Shows the notification. On Linux, waits for a button for up to a minute and runs it with
/// `engine`; elsewhere returns once the system has it.
pub async fn show(notification: &Notification, engine: Option<&Engine>) -> Result<(), String> {
    #[cfg(windows)]
    {
        let _ = engine;
        let n = notification.clone();
        tokio::task::spawn_blocking(move || win::show(&n)).await.map_err(|e| e.to_string())?
    }
    #[cfg(target_os = "linux")]
    {
        linux::show(notification, engine).await
    }
    #[cfg(target_os = "macos")]
    {
        let n = notification.clone();
        let buttons = engine.is_some();
        let chosen =
            tokio::task::spawn_blocking(move || macos::show(&n, buttons)).await.map_err(|e| e.to_string())??;
        if let (Some(key), Some(engine)) = (chosen, engine)
            && let Some(reply) = act(notification, &key, engine).await
        {
            tokio::task::spawn_blocking(move || macos::show(&reply, false)).await.map_err(|e| e.to_string())??;
        }
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = (notification, engine);
        Err("notifications are not supported on this system".to_owned())
    }
}

/// Runs the button the user chose (`undo` or `open`); the notification reporting the outcome.
#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn act(n: &Notification, key: &str, engine: &Engine) -> Option<Notification> {
    let link = match key {
        "undo" => n.undo.as_ref()?,
        "open" => n.open.as_ref()?,
        _ => return None,
    };
    let action = match crate::uri::parse(link) {
        Ok(a) => a,
        Err(e) => return Some(Notification::message("Lighter could not do that", Some(e))),
    };
    let is_undo = matches!(action, crate::uri::Action::Undo(_));
    let engine = engine.clone();
    let outcome = tokio::task::spawn_blocking(move || crate::uri::perform(&engine, &action))
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    match outcome {
        Ok(line) if line.is_empty() => None,
        Ok(line) => Some(Notification::message(line, None)),
        Err(e) if is_undo => Some(Notification::message("Lighter could not undo", Some(e))),
        Err(e) => Some(Notification::message("Lighter could not open the files", Some(e))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_notification_has_buttons_only_when_something_was_written() {
        let tally = Tally { done: 12, bytes_before: 48_200_000, bytes_after: 7_100_000, ..Tally::default() };
        let n = Notification::for_batch(&tally, &["a1".to_owned(), "b2".to_owned()]);
        assert_eq!(n.title, "12 files · 48.2 MB → 7.1 MB (−85%)");
        assert_eq!(n.body, None);
        assert_eq!(n.undo.as_deref(), Some("lighter://undo/a1,b2"));
        assert_eq!(n.open.as_deref(), Some("lighter://open/a1,b2"));

        let skipped = Tally { unsupported: 3, ..Tally::default() };
        let n = Notification::for_batch(&skipped, &[]);
        assert_eq!(n.title, "Nothing to compress");
        assert_eq!(n.body.as_deref(), Some("3 skipped"));
        assert!(n.undo.is_none() && n.open.is_none());

        let mixed = Tally { done: 2, failed: 1, optimal: 1, bytes_before: 10, bytes_after: 5, ..Tally::default() };
        assert_eq!(Notification::for_batch(&mixed, &[]).body.as_deref(), Some("1 failed · 1 already optimal"));
    }
}
