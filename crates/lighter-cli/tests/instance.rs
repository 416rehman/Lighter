//! Context-menu batches: `--from-list` and `--from-shell`, the single instance, and later clicks
//! joining the running batch.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::*;
use lighter_ipc::{ClientOptions, Connection, Endpoint, Request};

fn endpoint(env: &Env) -> Endpoint {
    #[cfg(windows)]
    {
        Endpoint::named_pipe(format!(r"\\.\pipe\{}", env.endpoint)).unwrap()
    }
    #[cfg(unix)]
    {
        Endpoint::unix_socket(PathBuf::from(&env.endpoint)).unwrap()
    }
}

/// True once a batch process answers on the test endpoint.
fn instance_running(env: &Env) -> bool {
    let options = ClientOptions { connect_timeout: Duration::from_millis(100), io_timeout: Duration::from_secs(2) };
    Connection::connect(&endpoint(env), &options).and_then(|mut c| c.request(&Request::Ping)).is_ok()
}

#[test]
fn from_list_runs_ten_thousand_paths_and_later_clicks_join() {
    let env = Env::new("fromlist");
    let many = env.files().join("many");
    let mut paths: Vec<PathBuf> = Vec::with_capacity(10_000);
    for i in 0..10_000 {
        let dir = many.join(format!("d{:03}", i / 100));
        if i % 100 == 0 {
            std::fs::create_dir_all(&dir).unwrap();
        }
        let p = dir.join(format!("f{i:05}.json"));
        std::fs::write(&p, format!("{{\n    \"n\": {i},\n    \"name\":   \"file {i}\"\n}}\n")).unwrap();
        paths.push(p);
    }
    let list = lighter_ipc::list_file::write_in(env.root.path(), &paths).unwrap();
    assert!(lighter_ipc::list_file::is_batch_file(&list));

    let begun = Instant::now();
    let mut first = env.spawn(&["--from-list", list.to_str().unwrap(), "--mode", "instant", "--no-toast", "--json"]);
    let first_out = collect_stdout(&mut first);
    let first_err = collect_stderr(&mut first);
    wait_for("the batch to become the instance", Duration::from_secs(60), || instance_running(&env));

    // A second click while the batch runs joins it instead of starting another.
    let extra_a = env.write("extra/a.json", &json(10));
    let extra_b = env.write("extra/b.json", &json(11));
    let second = env.run(&[
        "--from-shell",
        "--mode",
        "instant",
        "--no-toast",
        extra_a.to_str().unwrap(),
        extra_b.to_str().unwrap(),
    ]);
    assert_eq!(code(&second), 0, "{}", stderr(&second));
    assert!(stderr(&second).contains("Added 2 files to the batch that is already running"), "{}", stderr(&second));
    assert!(stdout(&second).is_empty());

    let status = first.wait().unwrap();
    let text = first_out.join().unwrap();
    let err = first_err.join().unwrap();
    assert_eq!(status.code(), Some(0), "stderr: {err}");
    let lines = ndjson(&text);
    let s = summary(&lines);
    assert_eq!(s["done"].as_u64(), Some(10_002), "{s}\nstderr: {err}");
    assert_eq!(records(&lines).len(), 10_002);
    assert!(!list.exists(), "the batch list file is deleted after reading");
    assert!(env.files().join("extra/a.lighter.json").is_file());
    assert!(env.files().join("extra/b.lighter.json").is_file());
    assert!(many.join("d099/f09999.lighter.json").is_file());
    eprintln!("10,002 files in {:?}", begun.elapsed());

    // The instance is released when the batch ends: the next click starts its own batch.
    assert!(!instance_running(&env));
    let third = env.run(&["--from-shell", "--mode", "aggressive", "--no-toast", "--json", extra_a.to_str().unwrap()]);
    assert_eq!(code(&third), 0, "{}", stderr(&third));
    let lines = ndjson(&stdout(&third));
    assert_eq!(summary(&lines)["files"], 1);
}

#[test]
fn a_users_own_list_is_kept_and_bad_lines_are_reported() {
    let env = Env::new("ownlist");
    let a = env.write("a.json", &json(20));
    let list = env.root.path().join("my-files.txt");
    std::fs::write(&list, format!("{}\n{}\n", a.display(), env.files().join("gone.json").display())).unwrap();
    let out = env.run(&["--from-list", list.to_str().unwrap(), "--mode", "background", "--no-toast", "--json"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(list.exists(), "only lighter-batch-<uuid>.list files are deleted");
    let lines = ndjson(&stdout(&out));
    assert_eq!(summary(&lines)["done"], 1);
    assert_eq!(summary(&lines)["missing"], 1);

    let missing = env.run(&["--from-list", env.root.path().join("nope.list").to_str().unwrap(), "--no-toast"]);
    assert_eq!(code(&missing), 1);
    assert!(stderr(&missing).contains("nope.list"), "{}", stderr(&missing));
}

#[test]
fn settings_flags_run_a_batch_of_their_own() {
    let env = Env::new("ownsettings");
    let a = env.write("a.json", &json(40));
    let b = env.write("b.json", &json(41));
    // A stand-in for a batch that is already running: it takes every click it is sent.
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let mut server = rt
        .block_on(async { lighter_ipc::IpcServer::try_bind_at(endpoint(&env)) })
        .unwrap()
        .expect("the test endpoint is free");
    let (tx, rx) = std::sync::mpsc::channel::<Request>();
    rt.spawn(async move {
        while let Some((request, responder)) = server.recv().await {
            let n = match &request {
                Request::Open { paths, .. } => paths.len() as u64,
                _ => 0,
            };
            responder.ack(n);
            let _ = tx.send(request);
        }
    });

    // Settings cannot travel to the running batch, so this selection is compressed here,
    // with them.
    let own =
        env.run(&["--from-shell", "--mode", "background", "--overwrite", "--no-toast", "--json", a.to_str().unwrap()]);
    assert_eq!(code(&own), 0, "{}", stderr(&own));
    let lines = ndjson(&stdout(&own));
    let record = records(&lines).first().copied().unwrap_or_else(|| panic!("no file record: {lines:#?}"));
    assert_eq!(Path::new(record["output"].as_str().unwrap()), a, "--overwrite applied: {record}");
    assert!(!env.files().join("a.lighter.json").exists());
    assert!(rx.try_recv().is_err(), "nothing was sent to the running batch");

    // Without settings the click joins the running batch.
    let joined = env.run(&["--from-shell", "--mode", "background", "--no-toast", b.to_str().unwrap()]);
    assert_eq!(code(&joined), 0, "{}", stderr(&joined));
    assert!(stderr(&joined).contains("Added 1 file to the batch"), "{}", stderr(&joined));
    assert!(matches!(rx.recv_timeout(Duration::from_secs(10)), Ok(Request::Open { .. })));
    assert!(!env.files().join("b.lighter.json").exists(), "the running batch has it");

    // The app has its own settings: app mode (and legacy slab alias) refuse them rather than dropping them.
    for flag in ["app", "slab"] {
        let slab = env.run(&["--from-shell", "--mode", flag, "--overwrite", "--no-toast", b.to_str().unwrap()]);
        assert_eq!(code(&slab), 1);
        assert!(stderr(&slab).contains("--mode app"), "{flag}: {}", stderr(&slab));
    }

    // Put the original back so the Trash is left as it was.
    let undo = env.run(&["undo"]);
    assert_eq!(code(&undo), 0, "{}", stderr(&undo));
    assert_eq!(std::fs::read(&a).unwrap(), json(40));
    purge_trashed(env.root.path());
}

#[test]
fn from_shell_default_mode_comes_from_the_shell_setting() {
    let env = Env::new("shellmode");
    // App mode by default: when lighter-app is absent, the launch reports missing lighter-app.
    if !desktop_app_beside() {
        let a = env.write("a.json", &json(30));
        let out = env.run(&["--from-shell", "--no-toast", a.to_str().unwrap()]);
        assert_eq!(code(&out), 1);
        assert!(stderr(&out).contains("lighter-app"), "{}", stderr(&out));
        assert!(!env.files().join("a.lighter.json").exists());
    }

    // With [shell] mode = background, the selection compresses silently.
    assert_eq!(code(&env.run(&["config", "set", "shell.mode", "background"])), 0);
    let b = env.write("b.json", &json(31));
    let out = env.run(&["--from-shell", "--no-toast", "--json", b.to_str().unwrap()]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(summary(&ndjson(&stdout(&out)))["done"], 1);
}
