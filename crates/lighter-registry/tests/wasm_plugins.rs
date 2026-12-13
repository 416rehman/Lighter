//! End-to-end tests of the WebAssembly plugin loader against the real example plugin
//! (`plugins/example-jsonl-minify`), built here as two components: the JSON Lines minifier and
//! its `hostile` variant, which misbehaves on request to prove every sandbox limit.
#![cfg(feature = "wasm-plugins")]

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use lighter_plugin_sdk::{
    CodecError, InputSource, NullSink, OutputData, OutputMeta, ParamValue, ProgressSink, ResolvedConfig,
};
use lighter_registry::{PluginLimits, PluginLoadError, PluginOptions, Registry};

struct Components {
    jsonl: PathBuf,
    hostile: PathBuf,
}

/// Builds both components once per test process. `None` (tests skip) only when the
/// `wasm32-wasip2` target cannot be installed.
fn components() -> Option<&'static Components> {
    static BUILT: OnceLock<Option<Components>> = OnceLock::new();
    BUILT.get_or_init(build_components).as_ref()
}

fn build_components() -> Option<Components> {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let plugin_src = crate_dir.join("../../plugins/example-jsonl-minify");
    let target_root = std::env::var_os("LIGHTER_PLUGIN_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_TARGET_TMPDIR")).join("plugin-target"));

    // The plugin's rust-toolchain.toml selects the toolchain; drop what the outer cargo set.
    let tool = |program: &str| {
        let mut cmd = Command::new(program);
        cmd.current_dir(&plugin_src);
        for var in [
            "RUSTUP_TOOLCHAIN",
            "CARGO_TARGET_DIR",
            "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
            "CARGO_BUILD_TARGET",
            "RUSTC",
            "RUSTC_WRAPPER",
        ] {
            cmd.env_remove(var);
        }
        cmd
    };
    match tool("rustup").args(["target", "add", "wasm32-wasip2"]).output() {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            eprintln!(
                "skipping WebAssembly plugin tests: cannot install the wasm32-wasip2 target: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
            return None;
        }
        // Without rustup the toolchain must already ship the target.
        Err(e) => {
            let sysroot = tool("rustc").args(["--print", "sysroot"]).output().ok().filter(|out| out.status.success());
            let installed = sysroot.is_some_and(|out| {
                Path::new(String::from_utf8_lossy(&out.stdout).trim()).join("lib/rustlib/wasm32-wasip2").is_dir()
            });
            if !installed {
                eprintln!(
                    "skipping WebAssembly plugin tests: the wasm32-wasip2 target is not installed and rustup is not \
                     available to install it ({e})"
                );
                return None;
            }
        }
    }
    let build = |variant: &str, extra: &[&str]| {
        let target_dir = target_root.join(variant);
        let status = tool("cargo")
            .args(["build", "--release", "--target", "wasm32-wasip2", "--quiet"])
            .args(extra)
            .env("CARGO_TARGET_DIR", &target_dir)
            .status()
            .expect("cargo is runnable");
        assert!(status.success(), "building the {variant} example plugin failed");
        target_dir.join("wasm32-wasip2/release/example_jsonl_minify.wasm")
    };
    Some(Components { jsonl: build("jsonl", &[]), hostile: build("hostile", &["--features", "hostile"]) })
}

macro_rules! require_components {
    () => {
        match components() {
            Some(c) => c,
            None => return,
        }
    };
}

/// A plugin directory with `files` copied in as `(source, name)`.
fn plugin_dir(files: &[(&Path, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (source, name) in files {
        fs::copy(source, dir.path().join(name)).unwrap();
    }
    dir
}

fn load(dir: &Path, limits: PluginLimits) -> (Registry, Vec<PluginLoadError>) {
    let mut registry = Registry::builtin();
    let options = PluginOptions { limits, cache_dir: Some(dir.join("compiled")) };
    let errors = registry.load_plugins_with(dir, &options);
    (registry, errors)
}

fn compress(
    registry: &Registry,
    codec: &str,
    name: &str,
    bytes: Vec<u8>,
    config: &ResolvedConfig,
    sink: &dyn ProgressSink,
) -> Result<OutputMeta, CodecError> {
    let codec = registry.codec_by_id(codec).expect("codec registered");
    let input = InputSource::from_bytes(name, bytes, std::env::temp_dir());
    codec.plugin.compress(&input, config, sink)
}

fn bytes(meta: &OutputMeta) -> &[u8] {
    match &meta.data {
        OutputData::Bytes(b) => b,
        OutputData::File(p) => panic!("unexpected file output {}", p.display()),
    }
}

#[derive(Default)]
struct Recorder {
    progress: Mutex<Vec<u8>>,
    logs: Mutex<Vec<String>>,
    cancel_at: Option<Instant>,
}

impl ProgressSink for Recorder {
    fn progress(&self, percent: u8) {
        self.progress.lock().unwrap().push(percent);
    }

    fn log(&self, message: &str) {
        self.logs.lock().unwrap().push(message.to_owned());
    }

    fn is_cancelled(&self) -> bool {
        self.cancel_at.is_some_and(|at| Instant::now() >= at)
    }
}

/// One JSON Lines record, loosely formatted and minified. Covers escapes, non-ASCII, number
/// lexemes that must survive byte for byte, nesting and empty containers.
fn record(i: u64) -> (String, String) {
    let score = format!("-{}.{}e+{}", i % 97, i % 10, i % 5);
    let loose = format!(
        "{{ \"id\" : {i} , \"name\" : \"user {i} \u{e9}\u{1F600} \\\"q\\\" \\u00e9\" ,\t\"score\": {score}, \"tags\" : [ \"a\" , \"b  c\" ] , \"nested\" : {{ \"ok\" : true, \"none\" : null , \"list\" : [ 1 , 2.50 , {{ \"x\" : [ ] }} ] }} }}  "
    );
    let tight = format!(
        "{{\"id\":{i},\"name\":\"user {i} \u{e9}\u{1F600} \\\"q\\\" \\u00e9\",\"score\":{score},\"tags\":[\"a\",\"b  c\"],\"nested\":{{\"ok\":true,\"none\":null,\"list\":[1,2.50,{{\"x\":[]}}]}}}}"
    );
    (loose, tight)
}

/// `count` records with a blank line every 100 and CRLF on every 50th, and the expected
/// minified output with blank lines dropped.
fn corpus(count: u64) -> (Vec<u8>, Vec<u8>) {
    let (mut input, mut expected) = (String::new(), String::new());
    for i in 0..count {
        let (loose, tight) = record(i);
        input.push_str(&loose);
        input.push_str(if i % 50 == 0 { "\r\n" } else { "\n" });
        if i % 100 == 99 {
            input.push_str("   \n");
        }
        expected.push_str(&tight);
        expected.push('\n');
    }
    (input.into_bytes(), expected.into_bytes())
}

/// Appends a benign empty WebAssembly custom section so this test's plugin bytes have a unique
/// SHA-256 and never hit another parallel test's in-memory cache entry.
fn with_custom_section(wasm: &[u8], name: &str) -> Vec<u8> {
    fn push_leb_u32(out: &mut Vec<u8>, mut value: usize) {
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                break;
            }
            out.push(byte | 0x80);
        }
    }
    let mut section_body = Vec::new();
    push_leb_u32(&mut section_body, name.len());
    section_body.extend_from_slice(name.as_bytes());
    let mut out = Vec::with_capacity(wasm.len() + 2 + section_body.len());
    out.extend_from_slice(wasm);
    out.push(0x00);
    push_leb_u32(&mut out, section_body.len());
    out.extend_from_slice(&section_body);
    out
}

#[test]
fn jsonl_plugin_registers_routes_and_compresses() {
    let c = require_components!();
    let dir = tempfile::tempdir().unwrap();
    let unique_wasm = with_custom_section(&fs::read(&c.jsonl).unwrap(), "jsonl-disk-cache-test");
    fs::write(dir.path().join("jsonl.wasm"), unique_wasm).unwrap();
    let (registry, errors) = load(dir.path(), PluginLimits::default());
    assert!(errors.is_empty(), "{errors:?}");

    let codec = registry.codec_by_id("jsonl").expect("jsonl registered");
    assert!(codec.external);
    assert!(!codec.plugin.requires_sandbox());
    assert_eq!(registry.group(codec.group).unwrap().id, "misc");
    assert_eq!(codec.plugin.display_name(), "JSONL");
    assert_eq!(codec.plugin.extensions(), ["jsonl", "ndjson"]);

    let schema = registry.schema();
    let entry = schema.codecs.iter().find(|s| s.id == "jsonl").expect("in schema");
    assert_eq!(entry.group, "misc");
    let param = schema.find("jsonl", "drop_empty_lines").expect("param in schema");
    assert_eq!(param.label, "DROP EMPTY LINES");
    assert_eq!(param.parse("off").unwrap(), ParamValue::Bool(false));
    assert!(!param.help.is_empty());

    assert_eq!(registry.sniff(b"{\"a\":1}\n{\"b\":[2]}\n", "events.log").unwrap().plugin.id(), "jsonl");
    assert!(registry.sniff(b"{\n  \"pretty\": true\n}\n", "a.json").is_none());
    assert!(registry.sniff(b"\x89PNG\r\n\x1a\n", "a.png").is_none());
    assert!(registry.sniff(b"", "empty.jsonl").is_none());
    assert_eq!(registry.group_by_extension("dump.NDJSON"), Some(codec.group));
    assert_eq!(registry.codec_by_extension(".ndjson").unwrap().plugin.id(), "jsonl");

    let (input, expected) = corpus(2_000);
    let meta = compress(&registry, "jsonl", "events.jsonl", input.clone(), &ResolvedConfig::new(), &NullSink).unwrap();
    assert_eq!(bytes(&meta), expected.as_slice());
    assert_eq!(meta.extension, "jsonl");
    assert_eq!(meta.notes, ["dropped 20 empty lines", "converted CRLF line endings to LF"]);

    // The declared parameter reaches the plugin.
    let keep = ResolvedConfig::new().with("drop_empty_lines", ParamValue::Bool(false));
    let meta = compress(&registry, "jsonl", "a.ndjson", b"{ \"a\" : 1 }\n\n{ }\n".to_vec(), &keep, &NullSink).unwrap();
    assert_eq!(bytes(&meta), b"{\"a\":1}\n\n{}\n");
    assert_eq!(meta.extension, "ndjson");

    // Files on disk work the same as in-memory input.
    let file = dir.path().join("on-disk.jsonl");
    fs::write(&file, &input).unwrap();
    let input_file = InputSource::from_path(&file, dir.path()).unwrap();
    let meta = codec.plugin.compress(&input_file, &ResolvedConfig::new(), &NullSink).unwrap();
    assert_eq!(bytes(&meta), expected.as_slice());

    let err = compress(
        &registry,
        "jsonl",
        "bad.jsonl",
        b"{\"a\":1}\n{\"a\" 1}\n".to_vec(),
        &ResolvedConfig::new(),
        &NullSink,
    )
    .unwrap_err();
    assert_eq!(err, CodecError::Corrupt("not valid JSON Lines: line 2, column 6: expected ':'".into()));

    // Compiled code was cached on disk for the next run.
    let cached: Vec<String> = fs::read_dir(dir.path().join("compiled"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        cached.iter().any(|n| n.ends_with(".cwasm")) && cached.iter().any(|n| n.ends_with(".sha256")),
        "{cached:?}"
    );

    // A second registry in the same process reuses the compiled plugin.
    let (again, errors) = load(dir.path(), PluginLimits::default());
    assert!(errors.is_empty(), "{errors:?}");
    assert!(again.codec_by_id("jsonl").is_some());
}

#[test]
fn large_input_reports_progress_and_throughput() {
    let c = require_components!();
    let dir = plugin_dir(&[(&c.jsonl, "jsonl.wasm")]);
    let (registry, errors) = load(dir.path(), PluginLimits::default());
    assert!(errors.is_empty(), "{errors:?}");

    let (input, expected) = corpus(120_000);
    let len = input.len();
    let recorder = Recorder::default();
    let started = Instant::now();
    let meta = compress(&registry, "jsonl", "big.jsonl", input, &ResolvedConfig::new(), &recorder).unwrap();
    let elapsed = started.elapsed();
    assert_eq!(bytes(&meta), expected.as_slice());
    let progress = recorder.progress.lock().unwrap().clone();
    assert!(progress.len() >= 2 && progress.iter().all(|&p| p <= 100), "{progress:?}");
    eprintln!(
        "jsonl plugin: {:.1} MB -> {:.1} MB in {elapsed:.2?} ({:.0} MB/s, including instantiation and copies)",
        len as f64 / 1e6,
        expected.len() as f64 / 1e6,
        len as f64 / 1e6 / elapsed.as_secs_f64()
    );

    let header = &expected[..4096];
    let started = Instant::now();
    for _ in 0..2_000 {
        assert_eq!(registry.sniff(header, "big.jsonl").unwrap().plugin.id(), "jsonl");
    }
    eprintln!("jsonl plugin: sniff of a 4 KiB header takes {:.1?} per call", started.elapsed() / 2_000);
}

#[test]
fn concurrent_calls_are_independent() {
    let c = require_components!();
    let dir = plugin_dir(&[(&c.jsonl, "jsonl.wasm"), (&c.hostile, "hostile.wasm")]);
    let (registry, errors) = load(dir.path(), PluginLimits::default());
    assert!(errors.is_empty(), "{errors:?}");
    let (input, expected) = corpus(300);
    std::thread::scope(|s| {
        for t in 0..8 {
            let (registry, input, expected) = (&registry, &input, &expected);
            s.spawn(move || {
                for i in 0..10 {
                    let meta = compress(registry, "jsonl", "x.jsonl", input.clone(), &ResolvedConfig::new(), &NullSink)
                        .unwrap();
                    assert_eq!(bytes(&meta), expected.as_slice(), "thread {t} call {i}");
                    assert_eq!(registry.sniff(&input[..4096], "x.jsonl").unwrap().plugin.id(), "jsonl");
                    assert_eq!(registry.sniff(b"HOSTILE", "x").unwrap().plugin.id(), "hostile-test");
                }
            });
        }
    });
}

fn hostile_mode(mode: &str) -> ResolvedConfig {
    let index = ["Echo", "Spin", "Hog", "Probe Host", "Panic", "Exit", "Sleep", "Bad Extension"]
        .iter()
        .position(|m| *m == mode)
        .expect("known mode");
    ResolvedConfig::new().with("mode", ParamValue::Enum(index as u16))
}

fn hostile_registry(limits: PluginLimits) -> (Registry, tempfile::TempDir) {
    let c = components().expect("components built");
    let dir = plugin_dir(&[(&c.hostile, "hostile.wasm"), (&c.jsonl, "jsonl.wasm")]);
    let (registry, errors) = load(dir.path(), limits);
    assert!(errors.is_empty(), "{errors:?}");
    (registry, dir)
}

fn assert_host_survives(registry: &Registry) {
    let recorder = Recorder::default();
    // A name that carries directories reaches the plugin as a base name only.
    let name = "nested/dir\\ok.hostile";
    let meta =
        compress(registry, "hostile-test", name, b"still here".to_vec(), &hostile_mode("Echo"), &recorder).unwrap();
    assert_eq!(bytes(&meta), b"still here");
    assert_eq!(meta.notes, ["echoed ok.hostile"]);
    assert_eq!(*recorder.progress.lock().unwrap(), [50]);
    assert_eq!(*recorder.logs.lock().unwrap(), ["echo: copying the input"]);
    let meta = compress(registry, "jsonl", "a.jsonl", b"{ }\n".to_vec(), &ResolvedConfig::new(), &NullSink).unwrap();
    assert_eq!(bytes(&meta), b"{}\n");
}

#[test]
fn fuel_limit_stops_a_spinning_plugin() {
    require_components!();
    let (registry, _dir) = hostile_registry(PluginLimits { fuel: 50_000_000, ..PluginLimits::default() });
    let started = Instant::now();
    let err = compress(&registry, "hostile-test", "a.hostile", vec![1], &hostile_mode("Spin"), &NullSink).unwrap_err();
    assert!(matches!(&err, CodecError::LimitExceeded(m) if m.contains("CPU budget")), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_host_survives(&registry);
}

#[test]
fn wall_clock_limit_stops_spinning_and_sleeping_plugins() {
    require_components!();
    let limits = PluginLimits {
        fuel: u64::MAX / 4,
        timeout: Duration::from_secs(1),
        timeout_per_mb: Duration::ZERO,
        ..PluginLimits::default()
    };
    let (registry, _dir) = hostile_registry(limits);
    for mode in ["Spin", "Sleep"] {
        let started = Instant::now();
        let err =
            compress(&registry, "hostile-test", "a.hostile", vec![1], &hostile_mode(mode), &NullSink).unwrap_err();
        let elapsed = started.elapsed();
        assert!(matches!(&err, CodecError::LimitExceeded(m) if m.contains("time limit")), "{mode}: {err:?}");
        assert!(elapsed >= Duration::from_millis(900) && elapsed < Duration::from_secs(6), "{mode}: {elapsed:?}");
    }
    assert_host_survives(&registry);
}

#[test]
fn memory_limit_stops_a_hoarding_plugin() {
    require_components!();
    let (registry, _dir) = hostile_registry(PluginLimits { memory_bytes: 64 << 20, ..PluginLimits::default() });
    let err = compress(&registry, "hostile-test", "a.hostile", vec![1], &hostile_mode("Hog"), &NullSink).unwrap_err();
    assert!(matches!(&err, CodecError::LimitExceeded(m) if m.contains("memory limit")), "{err:?}");

    let err = compress(&registry, "jsonl", "huge.jsonl", vec![b' '; 70 << 20], &ResolvedConfig::new(), &NullSink)
        .unwrap_err();
    assert!(matches!(&err, CodecError::LimitExceeded(m) if m.contains("huge.jsonl")), "{err:?}");
    assert_host_survives(&registry);
}

#[test]
fn cancellation_interrupts_a_running_plugin() {
    require_components!();
    let (registry, _dir) = hostile_registry(PluginLimits { fuel: u64::MAX / 4, ..PluginLimits::default() });
    let recorder = Recorder { cancel_at: Some(Instant::now() + Duration::from_millis(300)), ..Recorder::default() };
    let started = Instant::now();
    let err = compress(&registry, "hostile-test", "a.hostile", vec![1], &hostile_mode("Spin"), &recorder).unwrap_err();
    assert_eq!(err, CodecError::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
    assert_host_survives(&registry);
}

#[test]
fn crashes_and_bad_results_fail_only_that_file() {
    require_components!();
    let (registry, _dir) = hostile_registry(PluginLimits::default());
    let cases = [
        ("Panic", "panicked on purpose"),
        // WASI 0.2 carries only success or failure, so `exit(3)` arrives as status 1.
        ("Exit", "exited with status 1 instead of returning a result"),
        ("Bad Extension", "invalid output extension"),
    ];
    for (mode, needle) in cases {
        let err =
            compress(&registry, "hostile-test", "a.hostile", vec![1], &hostile_mode(mode), &NullSink).unwrap_err();
        assert!(matches!(&err, CodecError::Other(m) if m.contains(needle)), "{mode}: {err:?}");
    }
    assert_host_survives(&registry);
}

#[test]
fn plugins_cannot_reach_host_files_env_or_network() {
    require_components!();
    let (registry, dir) = hostile_registry(PluginLimits::default());
    let secret = dir.path().join("secret.txt");
    fs::write(&secret, "TOP-SECRET-CONTENT").unwrap();
    let targets = [secret.clone(), PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")];
    let mut request = String::new();
    for path in &targets {
        request.push_str(&path.to_string_lossy());
        request.push('\n');
        // The same file spelled the way a POSIX-minded guest would try it.
        request.push_str(&path.to_string_lossy().replace('\\', "/"));
        request.push('\n');
    }
    let meta = compress(
        &registry,
        "hostile-test",
        "probe.hostile",
        request.into_bytes(),
        &hostile_mode("Probe Host"),
        &NullSink,
    )
    .unwrap();
    let report = String::from_utf8(bytes(&meta).to_vec()).unwrap();
    assert_eq!(meta.extension, "txt");
    assert!(!report.contains("ALLOWED"), "sandbox escape:\n{report}");
    assert!(!report.contains("TOP-SECRET"), "{report}");
    for probe in [
        "read ",
        "list /",
        "write: denied",
        "env: denied",
        "args: denied",
        "tcp: denied",
        "wall clock: denied",
        "stdin: denied",
    ] {
        assert!(report.contains(probe), "missing probe {probe:?} in:\n{report}");
    }
    assert!(!Path::new("lighter-escape.txt").exists() && !dir.path().join("lighter-escape.txt").exists());
}

#[test]
fn a_hostile_sniff_is_contained_and_then_skipped() {
    require_components!();
    let (registry, _dir) = hostile_registry(PluginLimits::default());
    assert_eq!(registry.sniff(b"HOSTILE header", "a.bin").unwrap().plugin.id(), "hostile-test");
    for _ in 0..4 {
        let started = Instant::now();
        assert!(registry.sniff(b"SPIN forever", "a.bin").is_none());
        assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
    }
    // Four consecutive failures disable the plugin's detection for this run.
    assert!(registry.sniff(b"HOSTILE header", "a.bin").is_none());
    // Other plugins and compression are unaffected.
    assert_eq!(registry.sniff(b"{\"a\":1}\n{\"b\":2}\n", "a.jsonl").unwrap().plugin.id(), "jsonl");
    assert_host_survives(&registry);
}

#[test]
fn broken_and_conflicting_plugins_are_reported() {
    let c = require_components!();
    let dir = plugin_dir(&[(&c.jsonl, "a-jsonl.wasm"), (&c.jsonl, "b-duplicate.wasm")]);
    let component = fs::read(&c.jsonl).unwrap();
    fs::write(dir.path().join("c-truncated.wasm"), &component[..component.len() / 2]).unwrap();
    fs::write(dir.path().join("d-core-module.wasm"), wat::parse_str("(module)").unwrap()).unwrap();
    fs::write(dir.path().join("e-garbage.wasm"), b"MZ\x90\x00 definitely not wasm").unwrap();
    fs::write(dir.path().join("f-empty.wasm"), b"").unwrap();
    fs::write(dir.path().join("g-no-exports.wasm"), wat::parse_str("(component)").unwrap()).unwrap();
    fs::write(
        dir.path().join("h-network.wasm"),
        wat::parse_str("(component (import \"evil:net/socket@1.0.0\" (instance (export \"connect\" (func)))))")
            .unwrap(),
    )
    .unwrap();
    fs::write(dir.path().join("readme.txt"), b"ignored").unwrap();

    let (registry, errors) = load(dir.path(), PluginLimits::default());
    assert!(registry.codec_by_id("jsonl").is_some());
    let by_file: Vec<(String, &str)> = errors
        .iter()
        .map(|e| (e.path.file_name().unwrap().to_string_lossy().into_owned(), e.message.as_str()))
        .collect();
    let expect = [
        ("b-duplicate.wasm", "already used by another plugin"),
        ("c-truncated.wasm", "not a valid WebAssembly component"),
        ("d-core-module.wasm", "core WebAssembly module"),
        ("e-garbage.wasm", "not a WebAssembly component"),
        ("f-empty.wasm", "not a WebAssembly component"),
        ("g-no-exports.wasm", "does not implement"),
        ("h-network.wasm", "cannot be linked"),
    ];
    assert_eq!(by_file.len(), expect.len(), "{by_file:#?}");
    for ((file, message), (want_file, needle)) in by_file.iter().zip(expect) {
        assert_eq!(file, want_file);
        assert!(message.contains(needle), "{file}: {message}");
    }
    assert!(errors[0].to_string().starts_with("plugin "));
}

#[test]
fn missing_or_empty_plugin_directories_load_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = Registry::builtin();
    let before = registry.codecs().len();
    assert!(registry.load_plugins(&dir.path().join("does-not-exist")).is_empty());
    assert!(registry.load_plugins(dir.path()).is_empty());
    assert_eq!(registry.codecs().len(), before);
    assert!(!dir.path().join(".cache").exists(), "an empty plugin directory needs no cache");
}

#[test]
fn calls_from_inside_a_tokio_runtime_work() {
    require_components!();
    let limits =
        PluginLimits { timeout: Duration::from_secs(1), timeout_per_mb: Duration::ZERO, ..PluginLimits::default() };
    let (registry, _dir) = hostile_registry(limits);
    // A panic message goes to stderr and `sleep` to `wasi:io/poll`: both reach WASI shims that
    // block on Tokio, which must never happen on a thread that is driving async tasks.
    let exercise = |registry: &Registry| {
        let err =
            compress(registry, "hostile-test", "a.hostile", vec![1], &hostile_mode("Panic"), &NullSink).unwrap_err();
        assert!(matches!(&err, CodecError::Other(m) if m.contains("panicked on purpose")), "{err:?}");
        let err =
            compress(registry, "hostile-test", "a.hostile", vec![1], &hostile_mode("Sleep"), &NullSink).unwrap_err();
        assert!(matches!(&err, CodecError::LimitExceeded(m) if m.contains("time limit")), "{err:?}");
        assert_eq!(registry.sniff(b"{\"a\":1}\n{\"b\":2}\n", "a.jsonl").unwrap().plugin.id(), "jsonl");
        assert_host_survives(registry);
    };

    let current = tokio::runtime::Builder::new_current_thread().build().unwrap();
    current.block_on(async { exercise(&registry) });

    let registry = Arc::new(registry);
    let multi = tokio::runtime::Builder::new_multi_thread().worker_threads(2).build().unwrap();
    let task = {
        let registry = Arc::clone(&registry);
        multi.spawn(async move { exercise(&registry) })
    };
    multi.block_on(task).expect("the async task completed without panicking");
    // Plain threads keep working after the runtimes are gone.
    drop((current, multi));
    exercise(&registry);
}

/// Loads the plugin directory named by `LIGHTER_TEST_CACHE_CHILD` and compresses one record.
/// [`compiled_plugins_are_reused_from_the_disk_cache`] runs it in fresh processes.
#[test]
#[ignore = "helper process for compiled_plugins_are_reused_from_the_disk_cache"]
fn disk_cache_child() {
    let Some(dir) = std::env::var_os("LIGHTER_TEST_CACHE_CHILD") else { return };
    let (registry, errors) = load(Path::new(&dir), PluginLimits::default());
    assert!(errors.is_empty(), "{errors:?}");
    let meta =
        compress(&registry, "jsonl", "a.jsonl", b"{ \"a\" : [ 1 ] }\n".to_vec(), &ResolvedConfig::new(), &NullSink)
            .unwrap();
    assert_eq!(bytes(&meta), b"{\"a\":[1]}\n");
}

#[test]
fn compiled_plugins_are_reused_from_the_disk_cache() {
    let c = require_components!();
    let dir = plugin_dir(&[(&c.jsonl, "jsonl.wasm")]);
    let run_child = || {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["disk_cache_child", "--exact", "--ignored", "--nocapture", "--test-threads=1"])
            .env("LIGHTER_TEST_CACHE_CHILD", dir.path())
            .output()
            .unwrap();
        let log = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && log.contains("1 passed"), "child failed:\n{log}");
    };
    let entry = |ext: &str| {
        fs::read_dir(dir.path().join("compiled"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == ext))
            .unwrap_or_else(|| panic!("no .{ext} cache file"))
    };
    let modified = |path: &Path| fs::metadata(path).unwrap().modified().unwrap();
    let backdate =
        |path: &Path, to: SystemTime| File::options().append(true).open(path).unwrap().set_modified(to).unwrap();
    let day_ago = SystemTime::now() - Duration::from_secs(24 * 60 * 60);

    // First process compiles and stores the artifact with its checksum sidecar.
    run_child();
    let (artifact, sidecar) = (entry("cwasm"), entry("sha256"));
    let compiled = fs::read(&artifact).unwrap();

    // Second process loads it: the sidecar records the use, the artifact is not rewritten.
    backdate(&artifact, day_ago);
    backdate(&sidecar, day_ago);
    run_child();
    assert_eq!(modified(&artifact), day_ago, "the cached artifact was recompiled instead of loaded");
    assert!(modified(&sidecar) > day_ago, "loading from the cache did not mark the entry as used");

    // A corrupted artifact fails its checksum, is never deserialized, and is replaced.
    let mut corrupt = compiled.clone();
    let middle = corrupt.len() / 2;
    corrupt[middle] ^= 0x5a;
    fs::write(&artifact, &corrupt).unwrap();
    backdate(&artifact, day_ago);
    run_child();
    assert!(modified(&artifact) > day_ago, "a corrupted artifact was not replaced");
    assert_ne!(fs::read(&artifact).unwrap(), corrupt);
}
