//! `lighter <paths...>` and `lighter --stdin` on real generated files.

mod common;

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use common::*;
use serde_json::Value;

fn record_for<'a>(records: &[&'a Value], file: &str) -> &'a Value {
    records
        .iter()
        .find(|r| r["path"].as_str().is_some_and(|p| Path::new(p).file_name().is_some_and(|n| n == file)))
        .copied()
        .unwrap_or_else(|| panic!("no record for {file}: {records:#?}"))
}

fn assert_compressed(r: &Value, group: &str) {
    assert_eq!(r["status"], "done", "{r}");
    assert_eq!(r["group"], group, "{r}");
    let before = r["bytes_before"].as_u64().unwrap();
    let after = r["bytes_after"].as_u64().unwrap();
    assert!(after < before, "{r}");
    assert_eq!(r["saved_bytes"].as_u64().unwrap(), before - after);
    let output = r["output"].as_str().expect("output path");
    let written = std::fs::metadata(output).expect("output exists").len();
    assert_eq!(written, after, "{r}");
}

#[test]
fn compresses_real_files_of_every_group() {
    let env = Env::new("groups");
    env.write("images/photo.jpg", &jpeg());
    env.write("images/gradient.png", &png());
    env.write("images/old.bmp", &bmp());
    env.write("images/icon.svg", &svg());
    env.write("docs/report.docx", &docx());
    env.write("misc/data.json", &json(1));
    env.write("misc/feed.xml", &xml());
    env.write("misc/archive.json.gz", &gzip_stored(&json(2)));
    let with_pdf = qpdf_available();
    if with_pdf {
        env.write("docs/paper.pdf", &pdf());
    }
    let with_media = ffmpeg().is_some();
    if with_media {
        env.write("audio/tone.wav", &wav());
        std::fs::create_dir_all(env.files().join("video")).unwrap();
        assert!(ffmpeg_make(
            &["-f", "lavfi", "-i", "testsrc=size=160x120:rate=15", "-t", "1", "-c:v", "mpeg4", "-q:v", "1"],
            &env.files().join("video/clip.mp4"),
        ));
    } else {
        eprintln!("LIGHTER_TOOLS_DIR has no ffmpeg: audio and video are not covered by this run");
    }

    let out = env.run(&["--json", env.files().to_str().unwrap()]);
    let lines = ndjson(&stdout(&out));
    assert_eq!(code(&out), 0, "stderr: {}\nstdout: {}", stderr(&out), stdout(&out));
    let recs = records(&lines);

    assert_compressed(record_for(&recs, "photo.jpg"), "images");
    assert_compressed(record_for(&recs, "gradient.png"), "images");
    let bmp = record_for(&recs, "old.bmp");
    assert_compressed(bmp, "images");
    assert_eq!(bmp["format"], "png", "BMP becomes PNG: {bmp}");
    assert!(bmp["output"].as_str().unwrap().ends_with("old.lighter.png"));
    assert_compressed(record_for(&recs, "icon.svg"), "images");
    assert_compressed(record_for(&recs, "report.docx"), "docs");
    assert_compressed(record_for(&recs, "data.json"), "misc");
    assert_compressed(record_for(&recs, "feed.xml"), "misc");
    assert_compressed(record_for(&recs, "archive.json.gz"), "misc");
    if with_pdf {
        assert_compressed(record_for(&recs, "paper.pdf"), "docs");
    }
    if with_media {
        assert_compressed(record_for(&recs, "tone.wav"), "audio");
        assert_compressed(record_for(&recs, "clip.mp4"), "video");
    }

    let s = summary(&lines);
    assert_eq!(s["files"].as_u64().unwrap(), recs.len() as u64);
    assert_eq!(s["done"].as_u64().unwrap(), recs.len() as u64);
    assert_eq!(s["failed"], 0);
    assert_eq!(s["sessions"].as_array().unwrap().len(), 1, "{s}");

    // The JSON output is minified and still the same document.
    let original: Value = serde_json::from_slice(&json(1)).unwrap();
    let minified = std::fs::read(env.files().join("misc/data.lighter.json")).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&minified).unwrap(), original);

    // A second run leaves outputs alone and finds every original already handled or optimal.
    let again = env.run(&["--json", env.files().join("misc").to_str().unwrap()]);
    let lines = ndjson(&stdout(&again));
    assert!(
        records(&lines).iter().all(|r| !r["path"].as_str().unwrap().contains(".lighter.")),
        "outputs are never inputs: {lines:#?}"
    );
}

#[test]
fn human_output_lists_files_and_a_summary() {
    let env = Env::new("human");
    env.write("a.json", &json(3));
    env.write("b.xml", &xml());
    env.write("skip.bin", &unknown());
    let out = env.run(&[env.files().to_str().unwrap()]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let text = stdout(&out);
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines.iter().any(|l| l.contains("a.json") && l.contains('\u{2192}') && l.contains('\u{2212}')), "{text}");
    assert!(lines.iter().any(|l| l.contains("b.xml")), "{text}");
    assert!(!text.contains("skip.bin"), "unsupported files are only counted: {text}");
    let headline = lines.iter().find(|l| l.starts_with("2 files \u{b7} ")).unwrap_or_else(|| panic!("{text}"));
    assert!(headline.contains(" \u{2192} ") && headline.contains("(\u{2212}"), "{headline}");
    assert!(text.contains("1 skipped"), "{text}");
    assert!(!text.contains("\x1b["), "no colour when not a terminal");
    // Progress goes to stderr only on a terminal; here stderr stays clean.
    assert!(!stderr(&out).contains("of "), "{}", stderr(&out));
}

#[test]
fn json_records_carry_every_key() {
    let env = Env::new("schema");
    env.write("a.json", &json(4));
    env.write("broken.png", b"\x89PNG\r\n\x1a\nthis is not a png at all");
    env.write("skip.bin", &unknown());
    let out = env.run(&["--json", env.files().to_str().unwrap()]);
    let lines = ndjson(&stdout(&out));
    let file_keys = [
        "type",
        "path",
        "status",
        "group",
        "codec",
        "bytes_before",
        "bytes_after",
        "saved_bytes",
        "savings_pct",
        "output",
        "format",
        "ssimulacra2",
        "notes",
        "error",
    ];
    let recs = records(&lines);
    assert_eq!(recs.len(), 3, "{lines:#?}");
    for r in &recs {
        let obj = r.as_object().unwrap();
        for k in file_keys {
            assert!(obj.contains_key(k), "{k} missing in {r}");
        }
        assert_eq!(obj.len(), file_keys.len(), "{r}");
    }
    let done = record_for(&recs, "a.json");
    assert_eq!(done["codec"], "json");
    assert!(done["savings_pct"].as_f64().unwrap() > 0.0);
    assert!(done["error"].is_null());
    let failed = record_for(&recs, "broken.png");
    assert_eq!(failed["status"], "failed");
    assert!(failed["error"].as_str().is_some_and(|e| !e.is_empty()), "{failed}");
    assert!(failed["output"].is_null());
    let skipped = record_for(&recs, "skip.bin");
    assert_eq!(skipped["status"], "unsupported");
    assert!(skipped["group"].is_null() || skipped["codec"].is_null());

    let s = summary(&lines);
    for k in [
        "type",
        "files",
        "done",
        "optimal",
        "failed",
        "cancelled",
        "skipped",
        "missing",
        "bytes_before",
        "bytes_after",
        "saved_bytes",
        "savings_pct",
        "elapsed_ms",
        "sessions",
        "interrupted",
    ] {
        assert!(s.get(k).is_some(), "summary lacks {k}: {s}");
    }
    assert_eq!(s["files"], 2);
    assert_eq!(s["done"], 1);
    assert_eq!(s["failed"], 1);
    assert_eq!(s["skipped"], 1);
    assert_eq!(s["interrupted"], false);
    // Failures without --fail-on-error do not change the exit status.
    assert_eq!(code(&out), 0);
}

#[test]
fn exit_codes_follow_the_contract() {
    let env = Env::new("exit");
    let skip = env.write("only/skip.bin", &unknown());
    let broken = env.write("bad/broken.png", b"\x89PNG\r\n\x1a\nnot a png");
    let good = env.write("good/a.json", &json(5));

    let nothing = env.run(&[skip.to_str().unwrap()]);
    assert_eq!(code(&nothing), 3, "{}", stdout(&nothing));
    assert!(stdout(&nothing).contains("Nothing to compress"), "{}", stdout(&nothing));

    let empty_dir = env.files().join("empty");
    std::fs::create_dir_all(&empty_dir).unwrap();
    assert_eq!(code(&env.run(&[empty_dir.to_str().unwrap()])), 3);

    let missing = env.files().join("does-not-exist.png");
    let out = env.run(&["--json", missing.to_str().unwrap()]);
    assert_eq!(code(&out), 3);
    let lines = ndjson(&stdout(&out));
    assert_eq!(records(&lines)[0]["status"], "failed");
    assert_eq!(summary(&lines)["missing"], 1);
    // The summary adds up: files = done + optimal + failed, as the file records do.
    assert_eq!(summary(&lines)["failed"], 1);
    assert_eq!(summary(&lines)["files"], 1);
    assert_eq!(code(&env.run(&["--fail-on-error", missing.to_str().unwrap()])), 2);

    assert_eq!(code(&env.run(&[broken.to_str().unwrap(), good.to_str().unwrap()])), 0);
    let out = env.run(&["--fail-on-error", broken.to_str().unwrap(), env.files().join("good").to_str().unwrap()]);
    assert_eq!(code(&out), 2, "{}", stdout(&out));

    for bad in [
        vec!["--no-such-flag", "x"],
        vec!["--intensity", "extreme", "x"],
        vec!["--max-size", "lots", "x"],
        vec!["--format", "unknown", "x"],
        vec!["--images.format", "bmp", "x"],
        vec![],
    ] {
        let out = env.run(&bad);
        assert_eq!(code(&out), 1, "{bad:?}: {}", stderr(&out));
        assert!(!stderr(&out).is_empty());
    }
    assert_eq!(code(&env.run(&["--help"])), 0);
    assert_eq!(code(&env.run(&["--version"])), 0);
}

#[test]
fn settings_flags_reach_the_codecs() {
    let env = Env::new("flags");
    let png = env.write("a.png", &png());
    let out = env.run(&["--json", "--format", "webp", png.to_str().unwrap()]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let lines = ndjson(&stdout(&out));
    let r = records(&lines)[0];
    assert_eq!(r["format"], "webp", "{r}");
    let output = std::fs::read(r["output"].as_str().unwrap()).unwrap();
    assert_eq!(&output[..4], b"RIFF");
    assert_eq!(&output[8..12], b"WEBP");

    let out = env.run(&["--json", "--format", "gif", png.to_str().unwrap()]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let lines = ndjson(&stdout(&out));
    let r = records(&lines)[0];
    assert_eq!(r["format"], "gif", "{r}");
    let output = std::fs::read(r["output"].as_str().unwrap()).unwrap();
    assert!(output.starts_with(b"GIF89a") || output.starts_with(b"GIF87a"));

    let svg_path = env.write("s.svg", &svg());
    let out = env.run(&["--json", "--images.format", "keep", "--svg.precision", "1", svg_path.to_str().unwrap()]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));

    // --overwrite replaces the original in place.
    let j = env.write("o/x.json", &json(6));
    let out = env.run(&["--json", "--overwrite", j.to_str().unwrap()]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let lines = ndjson(&stdout(&out));
    let r = records(&lines)[0];
    assert_eq!(Path::new(r["output"].as_str().unwrap()), j);
    assert!(std::fs::metadata(&j).unwrap().len() < json(6).len() as u64);
    assert!(!env.files().join("o/x.lighter.json").exists());
    // Put the original back so the Trash is left as it was.
    let undo = env.run(&["undo"]);
    assert_eq!(code(&undo), 0, "{}", stderr(&undo));
    assert_eq!(std::fs::read(&j).unwrap(), json(6));
    purge_trashed(env.root.path());
}

fn run_stdin(env: &Env, args: &[&str], input: Vec<u8>) -> std::process::Output {
    let mut child = env
        .command()
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    let writer = feed(&mut child, input);
    let out = child.wait_with_output().expect("wait");
    writer.join().unwrap();
    out
}

fn files_below(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(e.path());
            } else {
                out.push(e.path());
            }
        }
    }
    out
}

#[test]
fn stdin_streams_through_memory() {
    let env = Env::new("stdin");
    let input = json(7);
    let out = run_stdin(&env, &["--stdin"], input.clone());
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(out.stdout.len() < input.len());
    assert_eq!(serde_json::from_slice::<Value>(&out.stdout).unwrap(), serde_json::from_slice::<Value>(&input).unwrap());

    let out = run_stdin(&env, &["--stdin", "--format", "webp", "--json"], png());
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(&out.stdout[..4], b"RIFF");
    assert_eq!(&out.stdout[8..12], b"WEBP");
    let lines = ndjson(&stderr(&out));
    assert_eq!(records(&lines)[0]["status"], "done");
    assert!(records(&lines)[0]["output"].is_null());
    assert_eq!(summary(&lines)["done"], 1);

    let junk = unknown();
    let out = run_stdin(&env, &["--stdin"], junk.clone());
    assert_eq!(code(&out), 3);
    assert_eq!(out.stdout, junk, "unsupported input passes through unchanged");
    assert!(stderr(&out).contains("unchanged"));

    let out = run_stdin(&env, &["--stdin", "--fail-on-error"], b"\x89PNG\r\n\x1a\nbroken".to_vec());
    assert_eq!(code(&out), 2);
    assert_eq!(out.stdout, b"\x89PNG\r\n\x1a\nbroken");

    // Nothing was written anywhere: no temp file in the cache, no file beside the inputs.
    assert!(
        files_below(&env.cache_dir()).iter().all(|p| !p.to_string_lossy().contains(".tmp")),
        "{:?}",
        files_below(&env.cache_dir())
    );
    assert!(files_below(&env.files()).is_empty());
    assert!(files_below(&env.data_dir().join("journal")).is_empty());
    std::thread::sleep(Duration::from_millis(10));
}
