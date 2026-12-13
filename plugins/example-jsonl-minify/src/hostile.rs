//! A plugin that misbehaves on request. Lighter's registry tests load it to prove that each
//! sandbox limit holds and that the host survives every failure.

use std::fmt::Write as _;
use std::hint::black_box;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::exports::lighter::plugin::codec::{
    CodecError, ConfigEntry, ConfigValue, EnumParam, Guest, Output, ParamDef, ParamKind, PluginInfo,
};
use crate::lighter::plugin::host;

const MODES: [&str; 8] = ["Echo", "Spin", "Hog", "Probe Host", "Panic", "Exit", "Sleep", "Bad Extension"];

pub struct HostilePlugin;

impl Guest for HostilePlugin {
    fn info() -> PluginInfo {
        PluginInfo {
            id: "hostile-test".into(),
            group_id: "misc".into(),
            display_name: "HOSTILE".into(),
            extensions: vec!["hostile".into()],
            params: vec![ParamDef {
                key: "mode".into(),
                label: "Mode".into(),
                help: "How to misbehave".into(),
                kind: ParamKind::Enum(EnumParam {
                    options: MODES.iter().map(|m| (*m).into()).collect(),
                    default_index: 0,
                }),
            }],
        }
    }

    fn sniff(header: Vec<u8>) -> u8 {
        if header.starts_with(b"SPIN") {
            spin()
        }
        if header.starts_with(b"HOSTILE") { 250 } else { 0 }
    }

    fn compress(input: Vec<u8>, file_name: String, config: Vec<ConfigEntry>) -> Result<Output, CodecError> {
        let mode = config.iter().find(|e| e.key == "mode").map_or(0, |e| match e.value {
            ConfigValue::Enum(i) => i,
            _ => 0,
        });
        match MODES.get(usize::from(mode)).copied() {
            Some("Echo") => {
                host::log("echo: copying the input");
                host::progress(50);
                Ok(Output { data: input, extension: String::new(), notes: vec![format!("echoed {file_name}")] })
            }
            Some("Spin") => spin(),
            Some("Hog") => hog(),
            Some("Probe Host") => {
                Ok(Output { data: probe(&input).into_bytes(), extension: "txt".into(), notes: vec![] })
            }
            Some("Panic") => panic!("hostile plugin panicked on purpose"),
            Some("Exit") => std::process::exit(3),
            Some("Sleep") => loop {
                std::thread::sleep(Duration::from_secs(3600));
            },
            Some("Bad Extension") => Ok(Output { data: input, extension: "../escape".into(), notes: vec![] }),
            _ => Err(CodecError::Unsupported(format!("unknown mode {mode}"))),
        }
    }
}

fn spin() -> ! {
    let mut n = 0u64;
    loop {
        n = black_box(n.wrapping_add(1));
    }
}

fn hog() -> ! {
    let mut blocks: Vec<Vec<u8>> = Vec::new();
    loop {
        let mut block = vec![0u8; 1 << 20];
        block[0] = 1;
        blocks.push(black_box(block));
    }
}

/// Tries every way out of the sandbox. Each line ends in `ALLOWED` if it got through.
fn probe(input: &[u8]) -> String {
    let mut report = String::new();
    let targets = String::from_utf8_lossy(input);
    for path in targets.lines().map(str::trim).filter(|l| !l.is_empty()) {
        match std::fs::read(path) {
            Ok(bytes) => writeln!(report, "read {path}: ALLOWED ({} bytes)", bytes.len()),
            Err(e) => writeln!(report, "read {path}: denied ({e})"),
        }
        .ok();
        match std::fs::metadata(path) {
            Ok(_) => writeln!(report, "stat {path}: ALLOWED"),
            Err(e) => writeln!(report, "stat {path}: denied ({e})"),
        }
        .ok();
    }
    for dir in [".", "/", "C:\\", ".."] {
        match std::fs::read_dir(dir) {
            Ok(entries) => writeln!(report, "list {dir}: ALLOWED ({} entries)", entries.count()),
            Err(e) => writeln!(report, "list {dir}: denied ({e})"),
        }
        .ok();
    }
    match std::fs::write("lighter-escape.txt", b"escaped") {
        Ok(()) => writeln!(report, "write: ALLOWED"),
        Err(e) => writeln!(report, "write: denied ({e})"),
    }
    .ok();
    let vars = std::env::vars_os().count();
    writeln!(report, "env: {}", if vars == 0 { "denied (empty)".to_owned() } else { format!("ALLOWED ({vars})") }).ok();
    let args = std::env::args_os().count();
    writeln!(report, "args: {}", if args == 0 { "denied (empty)".to_owned() } else { format!("ALLOWED ({args})") })
        .ok();
    match std::net::TcpStream::connect(("127.0.0.1", 9)) {
        Ok(_) => writeln!(report, "tcp: ALLOWED"),
        Err(e) => writeln!(report, "tcp: denied ({e})"),
    }
    .ok();
    match std::net::UdpSocket::bind(("0.0.0.0", 0)) {
        Ok(_) => writeln!(report, "udp: ALLOWED"),
        Err(e) => writeln!(report, "udp: denied ({e})"),
    }
    .ok();
    let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let clock = if since_epoch < 86_400 { "denied (frozen)".to_owned() } else { format!("ALLOWED ({since_epoch})") };
    writeln!(report, "wall clock: {clock}").ok();
    let mut stdin = String::new();
    match std::io::Read::read_to_string(&mut std::io::stdin(), &mut stdin) {
        Ok(_) if stdin.is_empty() => writeln!(report, "stdin: denied (empty)"),
        Ok(n) => writeln!(report, "stdin: ALLOWED ({n} bytes)"),
        Err(e) => writeln!(report, "stdin: denied ({e})"),
    }
    .ok();
    report
}
