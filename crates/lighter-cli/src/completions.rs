//! `lighter completions <shell>`: completion scripts generated from the same runtime schema
//! as the flags, so plugin codecs and their settings complete too.

use std::io;

use clap::ArgMatches;
use clap_complete::Shell;
use lighter_registry::SchemaDoc;

use crate::Exit;
use crate::cli;

pub fn run(schema: &SchemaDoc, matches: &ArgMatches) -> Exit {
    let shell = match matches.get_one::<String>("shell").map(String::as_str) {
        Some("bash") => Shell::Bash,
        Some("zsh") => Shell::Zsh,
        Some("fish") => Shell::Fish,
        Some("powershell") => Shell::PowerShell,
        other => return crate::fail(format!("unsupported shell {other:?}")),
    };
    let mut cmd = cli::command(schema);
    clap_complete::generate(shell, &mut cmd, "lighter", &mut io::stdout().lock());
    Exit::Ok
}
