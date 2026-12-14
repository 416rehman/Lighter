//! Subcommands: config, completions, undo and `lighter://` links, watch, serve, shell status, app.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use common::*;
use serde_json::Value;

#[test]
fn config_set_get_reset_and_path() {
    let env = Env::new("config");
    let path = env.run(&["config", "path"]);
    assert_eq!(code(&path), 0);
    assert_eq!(PathBuf::from(stdout(&path).trim()), env.config_dir().join("config.toml"));

    let empty = env.run(&["config", "get"]);
    assert_eq!(code(&empty), 0);
    assert!(stdout(&empty).contains("default"), "{}", stdout(&empty));

    for (key, value, shown) in [
        ("intensity", "aggressive", "intensity = aggressive"),
        ("images.format", "WebP", "images.format = webp"),
        ("png.level", "3", "png.level = 3"),
        ("max-size", "2MB", "max-size = 2MB"),
        ("shell.mode", "slab", "shell.mode = app"),
        ("shell.mode", "background", "shell.mode = background"),
        ("shell.submenu", "on", "shell.submenu = on"),
        ("shell.video-action", "gif", "shell.video-action = gif"),
        ("output.auto-start", "off", "output.auto-start = off"),
        ("output.suffix", "_tiny", "output.suffix = \"_tiny\""),
        ("output.preserve-timestamps", "original", "output.preserve-timestamps = on"),
        ("performance.workers", "2", "performance.workers = 2"),
    ] {
        let out = env.run(&["config", "set", key, value]);
        if key == "png.level" && code(&out) != 0 {
            // Not every build has a PNG level setting; the error must say why.
            assert!(stderr(&out).contains("level"), "{}", stderr(&out));
            continue;
        }
        assert_eq!(code(&out), 0, "{key}: {}", stderr(&out));
        assert_eq!(stdout(&out).trim(), shown);
    }
    let get = env.run(&["config", "get", "images.format"]);
    assert_eq!(stdout(&get).trim(), "images.format = webp  (set)");
    let inherited = env.run(&["config", "get", "audio.intensity"]);
    assert_eq!(stdout(&inherited).trim(), "audio.intensity = aggressive  (from all)");
    let default = env.run(&["config", "get", "metadata"]);
    assert_eq!(stdout(&default).trim(), "metadata = strip  (default)");
    let listed = stdout(&env.run(&["config", "get"]));
    for line in ["intensity = aggressive", "images.format = webp", "shell.mode = background", "performance.workers = 2"]
    {
        assert!(listed.contains(line), "{line} in {listed}");
    }
    let toml = std::fs::read_to_string(env.config_dir().join("config.toml")).unwrap();
    assert!(toml.contains("[images]") && toml.contains("webp"), "{toml}");

    // A run picks the saved defaults up; flags still win for that run.
    let j = env.write("a.json", &json(40));
    assert_eq!(code(&env.run(&["--intensity", "lossless", j.to_str().unwrap()])), 0);

    for bad in [
        vec!["config", "set", "intensity", "extreme"],
        vec!["config", "set", "format", "webp"],
        vec!["config", "set", "nosuch.format", "webp"],
        vec!["config", "set", "shell.mode", "sometimes"],
        vec!["config", "set", "performance.hw-video-sessions", "9"],
        vec!["config", "get", "shell.colour"],
    ] {
        let out = env.run(&bad);
        assert_eq!(code(&out), 1, "{bad:?}");
        assert!(!stderr(&out).is_empty());
    }
    let hint = env.run(&["config", "set", "format", "webp"]);
    assert!(stderr(&hint).contains("images.format"), "{}", stderr(&hint));

    let reset = env.run(&["config", "reset", "images.format"]);
    assert_eq!(code(&reset), 0);
    assert_eq!(stdout(&reset).trim(), "images.format = auto  (default)");
    assert_eq!(code(&env.run(&["config", "reset", "--all"])), 0);
    let after = stdout(&env.run(&["config", "get"]));
    assert!(after.contains("default"), "{after}");
}

#[test]
fn completions_include_the_generated_flags() {
    let env = Env::new("completions");
    for shell in ["bash", "zsh", "fish", "powershell"] {
        let out = env.run(&["completions", shell]);
        assert_eq!(code(&out), 0, "{shell}");
        let text = stdout(&out);
        for flag in ["images.format", "max-size", "from-list", "video.crf"] {
            assert!(text.contains(flag), "{shell} completion lacks {flag}");
        }
    }
    assert_eq!(code(&env.run(&["completions", "tcsh"])), 1);
}

#[test]
fn uri_links_are_validated() {
    let env = Env::new("uri");
    for (uri, message) in [
        ("lighter://explode/abc", "unknown lighter:// action"),
        ("lighter://undo/", "names no session"),
        ("lighter://undo/..%2F..%2Fsecrets", "not a session id"),
        ("https://undo/abc", "not a lighter:// link"),
        ("lighter://undo/0123abcd", "no undo history"),
        ("lighter://open/0123abcd", "no results recorded"),
    ] {
        let out = env.run(&["--uri", uri, "--no-toast"]);
        assert_eq!(code(&out), 1, "{uri}");
        assert!(stderr(&out).contains(message), "{uri}: {}", stderr(&out));
    }
}

#[test]
fn undo_round_trip_restores_originals() {
    let env = Env::new("undo");
    let originals = [("a.json", json(50)), ("b.xml", xml()), ("c.svg", svg())];
    for (name, bytes) in &originals {
        env.write(name, bytes);
    }
    let run = env.run(&["--overwrite", "--json", env.files().to_str().unwrap()]);
    assert_eq!(code(&run), 0, "{}", stderr(&run));
    let lines = ndjson(&stdout(&run));
    let session = summary(&lines)["sessions"][0].as_str().expect("session id").to_owned();
    for (name, bytes) in &originals {
        let now = std::fs::read(env.files().join(name)).unwrap();
        assert!(now.len() < bytes.len(), "{name} was overwritten with the smaller result");
    }

    let listed = env.run(&["undo", "--list"]);
    assert!(stdout(&listed).contains(&session), "{}", stdout(&listed));
    assert!(stdout(&listed).contains("3 files"), "{}", stdout(&listed));

    let undo = env.run(&["undo"]);
    assert_eq!(code(&undo), 0, "{}", stderr(&undo));
    assert_eq!(stdout(&undo).trim(), "Moved 3 originals back");
    for (name, bytes) in &originals {
        assert_eq!(&std::fs::read(env.files().join(name)).unwrap(), bytes, "{name} is the original again");
    }
    let again = env.run(&["undo"]);
    assert_eq!(code(&again), 3, "nothing left to undo: {}", stdout(&again));

    // The notification's Undo button: the same through a lighter:// link, by session id.
    let run = env.run(&["--overwrite", "--json", env.files().join("a.json").to_str().unwrap()]);
    let session = summary(&ndjson(&stdout(&run)))["sessions"][0].as_str().unwrap().to_owned();
    let out = env.run(&["--uri", &format!("lighter://undo/{session}"), "--no-toast"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(stderr(&out).contains("Moved 1 original back"), "{}", stderr(&out));
    assert_eq!(std::fs::read(env.files().join("a.json")).unwrap(), originals[0].1);

    // Beside mode: undo removes the outputs and leaves the originals alone.
    let run = env.run(&["--json", env.files().join("b.xml").to_str().unwrap()]);
    assert!(env.files().join("b.lighter.xml").exists());
    let session = summary(&ndjson(&stdout(&run)))["sessions"][0].as_str().unwrap().to_owned();
    let out = env.run(&["undo", &session[..8]]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(!env.files().join("b.lighter.xml").exists());
    assert_eq!(std::fs::read(env.files().join("b.xml")).unwrap(), originals[1].1);

    purge_trashed(env.root.path());
}

#[test]
fn watch_compresses_new_files_once() {
    let env = Env::new("watch");
    let dir = env.files();
    std::fs::write(dir.join("before.json"), json(60)).unwrap();
    let (mut child, rx, reader) = start_watch(&env, &dir);

    let minified = |p: &Path| -> Option<Value> { serde_json::from_slice(&std::fs::read(p).ok()?).ok() };
    std::fs::write(dir.join("new.json"), json(61)).unwrap();
    wait_for("new.lighter.json", Duration::from_secs(30), || dir.join("new.lighter.json").is_file());
    assert_eq!(minified(&dir.join("new.lighter.json")), serde_json::from_slice(&json(61)).ok());

    // A download in progress is left alone until it is renamed into place.
    std::fs::write(dir.join("dl.json.crdownload"), json(62)).unwrap();
    std::thread::sleep(Duration::from_secs(3));
    std::fs::rename(dir.join("dl.json.crdownload"), dir.join("dl.json")).unwrap();
    wait_for("dl.lighter.json", Duration::from_secs(30), || dir.join("dl.lighter.json").is_file());

    // Files dropped in a new folder are found.
    let sub = dir.join("sub");
    let staging = env.root.path().join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::write(staging.join("moved.json"), json(63)).unwrap();
    std::fs::rename(&staging, &sub).unwrap();
    wait_for("sub/moved.lighter.json", Duration::from_secs(30), || sub.join("moved.lighter.json").is_file());

    // Renaming or moving handled files and outputs never starts another round.
    std::fs::rename(dir.join("new.lighter.json"), dir.join("renamed.json")).unwrap();
    std::fs::rename(dir.join("dl.json"), sub.join("dl.json")).unwrap();
    // A changed file is compressed again.
    std::fs::write(dir.join("new.json"), json(64)).unwrap();
    wait_for("the changed file's new output", Duration::from_secs(30), || {
        std::fs::read_dir(&dir).unwrap().flatten().any(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with("new.lighter") && minified(&e.path()) == serde_json::from_slice(&json(64)).ok()
        })
    });
    std::thread::sleep(Duration::from_secs(3));
    kill(&mut child);
    reader.join().unwrap();
    let lines: Vec<String> = rx.try_iter().collect();

    let all: Vec<PathBuf> = walk(&dir);
    let names: Vec<String> = all.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
    assert!(!names.iter().any(|n| n.contains(".lighter.lighter")), "outputs were compressed again: {names:?}");
    assert!(!names.contains(&"before.lighter.json".to_owned()), "files present at start are left alone: {names:?}");
    assert!(!names.contains(&"renamed.lighter.json".to_owned()), "a renamed output is not an input: {names:?}");
    assert!(!sub.join("dl.lighter.json").exists(), "a moved original is not compressed again: {names:?}");
    let processed = lines.iter().filter(|l| l.contains('\u{2192}')).count();
    assert_eq!(processed, 4, "new, dl, moved, new again: {lines:#?}");
}

/// Starts `lighter watch` and returns it with a channel of its stdout lines, once the banner is
/// out.
fn start_watch(env: &Env, dir: &Path) -> (std::process::Child, mpsc::Receiver<String>, std::thread::JoinHandle<()>) {
    let mut child = env.spawn(&["watch", dir.to_str().unwrap()]);
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel::<String>();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let banner = rx.recv_timeout(Duration::from_secs(60)).expect("watch banner");
    assert!(banner.starts_with("Watching "), "{banner}");
    (child, rx, reader)
}

/// Changes a file's attributes without touching its content.
fn toggle_attributes(path: &Path) {
    #[cfg(windows)]
    {
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(path, perms.clone()).unwrap();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        std::fs::set_permissions(path, perms).unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
}

#[test]
fn watch_leaves_files_present_at_start_alone() {
    let env = Env::new("watch-start");
    let dir = env.files();
    std::fs::write(dir.join("top.json"), json(80)).unwrap();
    std::fs::create_dir_all(dir.join("old")).unwrap();
    std::fs::write(dir.join("old/keep.json"), json(81)).unwrap();
    let (mut child, rx, reader) = start_watch(&env, &dir);

    // An attribute change (archive bit, cloud sync state) is not new content.
    toggle_attributes(&dir.join("top.json"));
    // A new file changes its folder; the old file beside it stays as it was.
    std::fs::write(dir.join("old/new.json"), json(82)).unwrap();
    wait_for("old/new.lighter.json", Duration::from_secs(30), || dir.join("old/new.lighter.json").is_file());
    // Renaming the folder moves the old file without changing it.
    std::fs::rename(dir.join("old"), dir.join("renamed")).unwrap();
    std::thread::sleep(Duration::from_secs(3));
    let names = |dir: &Path| -> Vec<String> {
        walk(dir).iter().map(|p| p.strip_prefix(dir).unwrap().to_string_lossy().replace('\\', "/")).collect()
    };
    let untouched = names(&dir);
    // New content in an old file is taken.
    std::fs::write(dir.join("top.json"), json(83)).unwrap();
    wait_for("top.lighter.json", Duration::from_secs(30), || dir.join("top.lighter.json").is_file());
    std::thread::sleep(Duration::from_secs(2));
    kill(&mut child);
    reader.join().unwrap();
    let lines: Vec<String> = rx.try_iter().collect();

    assert!(
        untouched.iter().all(|n| !n.contains("keep.lighter") && !n.contains("top.lighter")),
        "{untouched:?}\n{lines:#?}"
    );
    assert!(!names(&dir).iter().any(|n| n.contains("keep.lighter")), "{lines:#?}");
    assert_eq!(lines.iter().filter(|l| l.contains('\u{2192}')).count(), 2, "new.json, then top.json: {lines:#?}");
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            if e.file_type().unwrap().is_dir() {
                stack.push(e.path());
            } else {
                out.push(e.path());
            }
        }
    }
    out
}

fn http(addr: &str, request: &[u8]) -> (String, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    stream.write_all(request).unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    let split = response.windows(4).position(|w| w == b"\r\n\r\n").expect("HTTP response");
    let head = String::from_utf8_lossy(&response[..split]).into_owned();
    (head, response[split + 4..].to_vec())
}

#[test]
fn serve_answers_page_schema_and_compress() {
    let env = Env::new("serve");
    let mut child = env.spawn(&["serve", "--bind", "127.0.0.1:0"]);
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    stdout.read_line(&mut first).unwrap();
    let url = first.trim().strip_prefix("Lighter is serving ").unwrap_or_else(|| panic!("{first}")).to_owned();
    let addr = url.trim_start_matches("http://").trim_end_matches('/').to_owned();

    let (head, body) = http(&addr, b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(String::from_utf8_lossy(&body).to_ascii_lowercase().contains("<html"), "the mirror page");

    let (head, body) = http(&addr, b"GET /api/v1/schema HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("images"), "{text}");

    let file = json(70);
    let boundary = "lighter-test-boundary";
    let mut form = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.json\"\r\nContent-Type: application/json\r\n\r\n"
    )
    .into_bytes();
    form.extend_from_slice(&file);
    form.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let mut request = format!(
        "POST /api/v1/compress HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: multipart/form-data; boundary={boundary}\r\nContent-Length: {}\r\n\r\n",
        form.len()
    )
    .into_bytes();
    request.extend(form);
    let (head, body) = http(&addr, &request);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(head.to_ascii_lowercase().contains(&format!("x-lighter-original-bytes: {}", file.len())), "{head}");
    assert!(body.len() < file.len());

    kill(&mut child);
}

#[test]
fn serve_refuses_an_open_bind_without_a_token() {
    let env = Env::new("serve-open");
    let out = env.run(&["serve", "--bind", "0.0.0.0:0"]);
    assert_eq!(code(&out), 1);
    assert!(stderr(&out).contains("--auth-token"), "{}", stderr(&out));
}

#[test]
fn shell_status_reports_without_changing_anything() {
    let env = Env::new("shellstatus");
    let out = env.run(&["shell", "status"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let text = stdout(&out);
    #[cfg(windows)]
    assert!(text.contains("Menu") && text.contains("Links") && text.contains("Toasts"), "{text}");
    #[cfg(target_os = "linux")]
    assert!(text.contains("Dolphin") && text.contains("Nautilus"), "{text}");
    #[cfg(target_os = "macos")]
    assert!(text.contains("Quick Action"), "{text}");
}

#[test]
fn app_without_the_desktop_app_says_so() {
    if desktop_app_beside() {
        return;
    }
    let env = Env::new("app");
    let out = env.run(&["app"]);
    assert_eq!(code(&out), 1);
    assert!(stderr(&out).contains("lighter-app"), "{}", stderr(&out));
    let missing = env.run(&["app", env.files().join("nope.png").to_str().unwrap()]);
    assert_eq!(code(&missing), 1);
    assert!(stderr(&missing).contains("no such file"), "{}", stderr(&missing));
}
