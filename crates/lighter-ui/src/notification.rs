//! Handle a registered notification link before opening a window or claiming the instance.
//! The GUI subsystem gets no console. Windows would allocate one before a console entry
//! point could detach, so launch the command with CREATE_NO_WINDOW from here.

use std::ffi::OsString;
use std::os::windows::process::CommandExt;
use std::process::Command;

use anyhow::{Result, ensure};

fn notification_uri(mut args: impl Iterator<Item = OsString>) -> Result<Option<String>> {
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--uri")) {
        return Ok(None);
    }
    let uri = args.next().and_then(|s| s.into_string().ok()).unwrap_or_default();
    ensure!(
        args.next().is_none() && uri.get(..10).is_some_and(|s| s.eq_ignore_ascii_case("lighter://")),
        "expected one lighter:// notification link"
    );
    Ok(Some(uri))
}

pub fn forward(args: impl Iterator<Item = OsString>) -> Result<bool> {
    let Some(uri) = notification_uri(args)? else { return Ok(false) };
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // Pass a single value, including any spaces, to the CLI's existing strict link parser.
    Command::new(std::env::current_exe()?.with_file_name("lighter.exe"))
        .arg("--uri")
        .arg(uri)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_cannot_add_cli_switches_or_become_a_file_drop() {
        let parse = |args: &[&str]| notification_uri(args.iter().map(OsString::from));
        assert_eq!(parse(&["photo.png"]).unwrap(), None);
        assert_eq!(parse(&["--uri", "LIGHTER://undo/ab"]).unwrap().as_deref(), Some("LIGHTER://undo/ab"));
        assert!(parse(&["--uri", "lighter://open/ab", "--overwrite"]).is_err());
        assert!(parse(&["--uri", "--help"]).is_err());
        assert!(parse(&["--uri"]).is_err());
    }
}
