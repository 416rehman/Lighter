# Lighter — Architecture & Cross-Crate Contracts

This document is the binding contract between crates. `LIGHTER_SPEC.md` (v1.1) is the product
specification; this file resolves its open points and fixes the interfaces every crate codes
against. `docs/DESIGN.md` covers the visual and motion language. Where this file and the spec
disagree, the spec wins unless a section below says "Resolution" and gives the reason.

## 0. Ground rules for every crate

- Rust edition 2024, MSRV = pinned toolchain in `rust-toolchain.toml`.
- No `todo!()`, `unimplemented!()`, placeholder returns, mock engines or "not yet supported"
  stubs in shipped code. If a platform truly cannot support a feature, the code returns a typed
  error that names the platform limitation, and `docs/SPEC_TRACE.md` records it.
- `unsafe` only at FFI/OS boundaries, each block with a `// SAFETY:` line.
- Windows binaries link the CRT statically (`.cargo/config.toml`), so no VC++ redistributable
  is needed. Nothing at runtime needs network access, Python, Node, .NET, Docker, or a system
  FFmpeg. Bundled third-party executables (FFmpeg, ffprobe, qpdf) live in `tools/` next to the
  binaries and are found by `lighter_core::tools::locate`.
- Errors: `thiserror` in libraries, `anyhow` only in binaries and xtask.
- Logging: `tracing`; binaries install a subscriber. Libraries never print.
- Tests live next to the code (`#[cfg(test)]`) plus `tests/` integration tests. Test fixtures
  are generated in code (synthetic images, PDFs, zips, WAVs); no binary fixtures larger than
  64 KB are committed.

## 1. Workspace layout

```
Cargo.toml                      workspace (resolver 3)
crates/
  lighter-plugin-sdk/           zero-dependency public contracts (traits, params, config, host services)
  lighter-core/                 scheduler, cascade, solver, atomic I/O, trash/undo, sandbox, discovery, session, cells
  lighter-registry/             magic-byte sniffer, inventory collection, Wasmtime component plugin loader
  lighter-ipc/                  single-instance IPC (named pipe / unix socket) + wire messages
  lighter-shell-win/            COM IExplorerCommand DLL (cdylib `lighter_shell_ext`) + sparse MSIX manifest builder
  lighter-shell-nautilus/       native GNOME Files extension (cdylib, Linux only, Python-free)
  lighter-codecs/codec-images/  PNG JPEG WebP AVIF JXL GIF HEIC TIFF SVG
  lighter-codecs/codec-video/   MP4 MOV MKV WebM AVI ProRes (bundled FFmpeg, sandboxed)
  lighter-codecs/codec-docs/    PDF DOCX PPTX XLSX ODT EPUB
  lighter-codecs/codec-audio/   WAV FLAC MP3 AAC OGG M4A Opus
  lighter-codecs/codec-misc/    ZIP TAR GZ JSON XML WOFF/TTF/OTF→WOFF2 WASM
  lighter-worker/               sandbox worker executable `lighter-worker` (hosts C/C++ engines)
  lighter-worker-gpl/           sandbox worker executable `lighter-worker-gpl` (GPL-3.0-or-later engines)
  lighter-ui/                   desktop app executable `lighter-app` (winit + wgpu + WGSL)
  lighter-cli/                  executable `lighter`
  lighter-server/               library: Axum HTTP/WS server + embedded static mirror
plugins/
  wit/lighter-plugin.wit        WASM Component Model world for external plugins
  example-jsonl-minify/         reference external plugin (wasm32-wasip2 component)
xtask/                          build, fetch-deps, dist, package-* automation (`cargo xtask ...`)
packaging/{windows,linux,macos} installer sources, manifests, desktop integration files
.github/workflows/              ci.yml, release.yml
assets/                         fonts (Inter, JetBrains Mono, OFL), icons
```

### 1.1 Executables and why there are four

| Executable | Crate | Contents | License of the binary |
| --- | --- | --- | --- |
| `lighter` | lighter-cli | CLI, `serve`, `watch`, `--from-list`, shell register/unregister, URI handler, pure-Rust codecs in-process | MIT OR Apache-2.0 |
| `lighter-app` | lighter-ui | GPU or CPU desktop renderer and headless codec host | MIT OR Apache-2.0 |
| `lighter-worker` | lighter-worker | C/C++ engines: mozjpeg, libwebp, libjxl, rav1e/AVIF, libopus, binaryen | MIT OR Apache-2.0 (engines are BSD/Apache/MIT) |
| `lighter-worker-gpl` | lighter-worker-gpl | libimagequant (GPL-3.0-or-later) palette quantization for PNG/GIF | GPL-3.0-or-later |

Resolution (spec §1 `core_cli_binary_mb < 15`, §6 dual license, §8.5 sandbox): C/C++ engines
must run in a sandboxed subprocess anyway (§8.5). Putting them in a separate worker keeps the
CLI under 15 MB and keeps GPL code (libimagequant) out of the MIT/Apache binaries. The worker
is an ordinary process launched by `lighter-core`; users never invoke it.

Release builds MUST build each executable in its own `cargo build -p <crate>` invocation so
Cargo feature unification never links engine/GPL code into `lighter`/`lighter-app`. `xtask dist`
does this and `xtask license-check` fails the build if `cargo tree -p lighter-cli` or
`-p lighter-ui` contains a GPL crate.

## 2. Plugin SDK (`lighter-plugin-sdk`)

Zero dependencies. The source is the contract; summary:

- `ParamKind`, `ParamDef` exactly as spec §6.2, plus `ParamDef::help` (CLI help / tooltip text)
  via a const constructor.
- `ParamValue { Enum(u16 index) | Number(f64) | ByteSize(Option<u64>) | Bool(bool) }`.
- `ResolvedConfig`: ordered `Vec<(Cow<'static, str>, ParamValue)>` with typed getters
  (`intensity()`, `max_size()`, `output_mode()`, `metadata()`, `enum_str(key)`, `number(key)`,
  `bool(key)`), plus reserved solver keys (`__quality`, `__scale`, `__target_bytes`) read by codecs.
  `is_explicit(key)` tells a value some settings tier chose from the codec's declared default
  (the cascade fills both). Reserved host keys have getters too: `thread_budget()`
  (`__threads`), `preview_long_edge()` (`__preview_px`, 64–2048, `None` when nobody watches),
  `max_dimensions()` and `preserve_orientation_tag()` (embedded media, see `host` below).
  Has a stable binary encoding (`encode()`/`decode()`) used by the worker protocol.
- `common` module: the cross-group params shown under Global Defaults → All:
  `intensity` (Lossless | Balanced | Aggressive, default Balanced), `max_size` (byte size or a whole percentage from 1% to 100%, off by default), `output` (Beside | Overwrite, default Beside), `metadata` (Strip | Keep, default Strip),
  `format` (Auto | Keep | ... per group; images: Auto Keep WebP AVIF JXL JPEG PNG).
- `InputSource`: file path or in-memory bytes, file name, size, first 4 KiB header, and a
  `scratch` directory for codecs that must write large outputs to disk.
- `OutputMeta`: `data: OutputData { Bytes(Vec<u8>) | File(PathBuf) }`, `extension` (lowercase, no
  leading dot; equals the input extension unless the format changed; may be compound, `tar.zst`,
  and a lone compression suffix such as `zst` replaces only the input's suffix), `width/height`, `ssimulacra2`,
  `duration_ms`, `notes: Vec<String>`.
- `CodecError`: `Unsupported`, `Corrupt`, `LimitExceeded` (zip bomb, dimensions, memory),
  `Cancelled`, `EngineUnavailable` (engine not compiled into this binary), `Tool` (external
  tool failed), `Io`, `AlreadyOptimal` (nothing to gain; the core reports the file as already
  optimal rather than failed), `Other`. Every variant carries a human message.
- `ProgressSink`: `progress(u8)`, `preview(width, height, &[u8] rgba8)`, `log(&str)`,
  `is_cancelled()`.
- `FileGroup` and `CodecPlugin` traits exactly as spec §6.2, plus defaulted extension methods:
  `CodecPlugin::display_name()` (e.g. "PNG"), `extensions()`, `sandbox_host()`
  (`InProcess | Worker | WorkerGpl | ExternalTool`), `engine_available()`,
  `handles_target_size()` (codec runs its own max-size logic, e.g. video bitrate math).
- `host` module: `HostServices` trait installed once per process by `lighter-core`
  (`install_host`, `host()`); `with_host(host, f)` scopes another host to one thread for the
  duration of `f`, which is how each `Engine` routes its own jobs when a process runs several.
  `compress_embedded` routes bytes through the registry + sandbox for docs/zip codecs; its
  `EmbeddedRequest` carries `target_format` (a format name, e.g. `jpeg`), `allow_format_change`,
  `max_dimensions` (fit inside, never upscale) and `preserve_orientation_tag`, and the result
  reports the new `extension`, `width`/`height` and `ssimulacra2`. `run_tool` runs a sandboxed
  external executable; its doc comment is the contract for cancellation (checked before start,
  every 50 ms and after exit, so a cancelled run is `Cancelled` however it ended), stalls (no
  stdout/stderr byte and no stdin byte taken for `stall_timeout`) and limits (`LimitExceeded`).
  Also `tool_path`, `scratch_dir`, `acquire_hw_video` (bounded semaphore permit). The
  `ssimulacra2` hook is NOT here (codec-images owns it).

`sandbox_host()` semantics: `InProcess` — compress runs in the calling process (pure Rust, safe
parsers). `Worker`/`WorkerGpl` — the core never calls `compress` in-process; it spawns the
named worker, which calls `compress` inside the sandbox. `ExternalTool` — `compress` runs
in-process but all native code it uses runs through `host().run_tool` (FFmpeg, qpdf), which is
sandboxed. `requires_sandbox()` returns true for `Worker`, `WorkerGpl` and `ExternalTool`.

## 3. Registry (`lighter-registry`)

- Built-in plugins register with `inventory::submit! { lighter_registry::BuiltinCodec(&PNG) }`
  and `inventory::submit! { lighter_registry::BuiltinGroup(&IMAGES) }`. The registry crate
  re-exports `inventory`. Binaries force-link codec crates with `use codec_images as _;` and call
  `codec_images::link()` (an empty `pub fn` each codec crate exports) so the linker keeps them.
- `Registry::builtin()` collects all submitted groups/codecs, then `Registry::load_plugins(dir)`
  (or `load_plugins_with(dir, &PluginOptions)`, which also names the compiled-code cache folder)
  adds Wasmtime component plugins from the plugin directory and returns a report of what loaded
  and what was skipped and why. The core passes `<cache>/plugins` as the cache folder.
  Wasmtime sits behind the `wasm-plugins` feature (on by default in `lighter-registry` and
  `lighter-core`). Standalone CLI builds and the desktop enable it. Distribution builds
  compile the CLI with `--no-default-features --features bundled-host`. The CLI starts the
  adjacent `lighter-app --codec-host` on demand for SVG rendering or when a plugin is present.
  This process opens no window. The initial catalog carries the validated plugin schemas.
  Anonymous pipes carry requests, progress, preview and output frames, with one outstanding
  operation per pipe. A broken stream is discarded. Every plugin call uses the existing
  Wasmtime limits. Native workers remain separate and never load plugins.
- Groups (fixed ids, u8 index order is the cell `group_id`): `0 images`, `1 docs`, `2 video`,
  `3 audio`, `4 misc`; external plugin groups get ids from 5 upward (max 256).
- `Registry::sniff(header: &[u8], file_name: &str) -> Option<&CodecInfo>`: highest `sniff()`
  confidence wins; ties broken by extension match, then registration order. Formats without
  magic bytes (JSON, XML, SVG text, TAR) sniff for plausibility themselves (leading `{`/`[`
  after BOM/whitespace, `<?xml`/`<svg` within the header, a valid ustar checksum) and return a
  lower confidence (≤ 120) than binary magic matches (≥ 200).
- `Registry::group_by_extension(name) -> Option<u8>`: provisional grouping during discovery
  before the header is read.
- `Registry::schema()` -> full `SchemaDoc` (groups, codecs, params) used to generate CLI flags,
  the web JSON Schema, and UI controls.
- Wasmtime plugins: `wasmtime` + `wasmtime-wasi` (no preopened dirs, no env, no sockets, no
  clocks beyond monotonic), `Config::consume_fuel(true)`, fuel budget per call (default
  10 billion units, scaled by input size), `StoreLimits` memory cap (default 512 MiB),
  epoch-based wall-clock timeout. Input/output only as `list<u8>` through the WIT interface
  (`plugins/wit/lighter-plugin.wit`). A plugin that traps or exceeds limits yields
  `CodecError::LimitExceeded`/`Other` for that file only. Plugin dir: `<config_dir>/plugins/`.

## 4. Core (`lighter-core`)

### 4.1 Modules
- `paths` — config dir (`~/.config/lighter`, `%APPDATA%\Lighter`, `~/Library/Application Support/Lighter`),
  data dir (sessions, undo journal), cache dir, runtime dir.
- `config` — `GlobalDefaults` load/save TOML (atomic write), schema-validated, unknown keys preserved.
- `cascade` — 3-tier resolver (§4.3 below), override storage, visual-state queries.
- `discovery` — jwalk parallel walk with symlink-loop detection, extended-length path handling,
  provisional grouping, async 4 KiB header sniff pass.
- `files` — compact file table (≤ 64 bytes metadata per file, §4.4).
- `cells` — packed `u32` cell layout (§5), `CellUpdate`, lock-free ring (`crossbeam::ArrayQueue`).
- `scheduler` — three pools: tokio runtime (I/O + discovery), rayon pool sized
  `max(1, num_cpus - 1)` (Eco: 50% when on battery), bounded semaphore for HW video sessions
  (default 2, range 1–4), CPU-slot semaphore that sizes each job's `__threads` (§4.6).
  Cancellation per file and per session.
- `solver` — target-size convergence (§4.5).
- `output` — naming (`name.lighter.ext`, `name.lighter (2).ext`), atomic writes, Beside/Overwrite.
  Compound extensions stay together: `logs.tar.gz` → `logs.lighter.tar.zst` (a compression suffix
  after a short inner extension that has a letter, so `v1.2.gz` is `v1.2.lighter.gz`).
- `trash` — move-to-trash with a restorable record; restore; read trashed original
  (freedesktop via the `trash` crate; macOS via `NSFileManager trashItemAtURL:resultingItemURL:`;
  Windows moves through the shell's `IFileOperation` with a progress sink that refuses any delete
  the Recycle Bin would not keep, so a file it can't take (a path over `MAX_PATH`, a drive without
  a bin) stays where it is instead of being deleted for good, and records each item's `$R…` file;
  listing and restore use the `trash` crate).
- `undo` — session undo stack + persistent journal (`<data_dir>/journal/<session>.json`) so the
  toast's Undo works after the batch process exits.
- `sandbox` — worker process launch + OS sandbox (§6), external tool runner.
- `worker_protocol` — frames between core and worker executables (§6.2).
- `host` — `HostServices` implementation installed at startup.
- `session` — a drop/batch session: file table, cells, overrides, results, events.
- `tools` — locate bundled executables (`<exe_dir>/tools`, `<exe_dir>/../lib/lighter/tools`,
  `$LIGHTER_TOOLS_DIR`, and with feature `system-codecs`, `PATH`).
- `power` — battery detection for Eco mode (Windows `GetSystemPowerStatus`, Linux
  `/sys/class/power_supply`, macOS IOKit power sources).
- `format` — byte/percent formatting shared by CLI, UI, server, toast
  (SI units: `18.4 MB`, `412.6 GB`; savings `−88%` with U+2212).

### 4.2 Pipeline for one file
1. Discovery yields path + size + provisional group.
2. Header sniff (4 KiB) → codec. No codec → file is listed as `unsupported` (not on canvas;
   counted in the aggregate as "N skipped").
3. Resolve config through the cascade.
4. Run compress: in-process, worker, or external-tool path per `sandbox_host()`; if
   `max_size` is set and the codec does not handle target size itself, run the solver.
   A setting such as `"60%"` is stored as a percentage and resolved to bytes using
   `max_size_for(original_bytes)` for each input before dispatch. The result rounds
   down to whole bytes with a one-byte minimum. Numeric byte limits remain absolute.
5. Pure compression keeps the original when an output would be at least as large.
   Conversions, trims, and resizes can grow. A page export first assembles the selection
   in private scratch space. Its destination codec optimizes each part, retaining the
   selected content when compression cannot shrink it. JPEG uses a lossless raster
   intermediate so the image codec controls the final quality.
6. Commit: write sibling temp `.lighter.<uuid>.tmp` → `fsync` → (Overwrite: move original
   to trash, record undo) → atomic rename to final name → `fsync` parent dir (Unix).
7. Publish result + `CellUpdate`.

Beside publishes to an unused name even on a rerun. The session indexes the latest
output set for each file. The journal tracks each part so undo and redo handle the
whole set and leave earlier exports intact. Private server uploads can opt into
reusing scratch outputs. Opening a desktop result for another edit creates or
selects a ready file in the same session with a separate output path.

### 4.3 Cascade resolution
```
effective(key) = file_override[file][key]
  .or(session_override[codec_id][key])
  .or(session_override[group_id][key])
  .or(global[codec_id][key])
  .or(global[group_id][key])
  .or(global["all"][key])
  .or(param_def.default)
```
The session tier is keyed by group id or codec id (spec §4.1); codec beats group. For UI,
`Cascade::origin(scope, key)` reports which tier supplied a value so the UI can paint
inherited values muted and explicit ones primary with `•`. `reset(scope)` clears that tier.

### 4.4 File table (≤ 64 bytes per file)
Struct-of-arrays. Per file: `dir: u32` (interned directory id), `name_off: u32`,
`name_len: u16`, `ext_id: u8`, `group: u8`, `codec: u16`, `flags: u16`, `in_size: u64`,
`out_size: u64`, `ssim_x10: u16`, `error_id: u32` — 36 bytes — plus the name bytes in a shared
arena and the cell `u32`. `xtask bench engine --walk-files 1000000` reports total metadata
bytes / file for a 1,000,000-file tree; the target is ≤ 64 including the name arena and
directory table.

### 4.5 Target-size solver (spec §7.2)
1. Pass 1 at the intensity preset.
2. If `out > target`: binary search `__quality` (0–100, max 4 iterations) between the codec's
   floor and the preset quality; a candidate is acceptable only if `ssimulacra2 >= 65`
   (codecs report the score for lossy output; lossless outputs score 100).
3. If still `> target` at the floor: `__scale = sqrt(target / current)` and one final pass.
4. Codecs with `handles_target_size()` (video, audio) receive `__target_bytes` and solve
   internally (video: `video_bps = target_bytes*8/duration - audio_bps`, constrained VBR or
   two-pass).
Ordinary compression keeps the smallest acceptable output below the input size. An output
over the target carries the note `target not reachable`. For an explicit resize, crop or trim,
the core also accepts equal or larger results when the built-in encoder confirms the requested
edit took place. A no-op edit retains the ordinary size check.

### 4.6 CPU budget and multithreading

Lighter is parallel at every level, and the levels share one budget so they never
oversubscribe the machine:

- **Discovery**: jwalk walks directories on its own thread pool; header sniffing runs as
  bounded-concurrency async reads on tokio.
- **Across files**: the scheduler runs many files at once. The budget is `B = max(1, cpus - 1)`
  CPU slots (Eco on battery: `max(1, B / 2)`).
- **Within a file**: each job acquires `t` slots from a counting semaphore of size `B` before
  it starts and passes `t` to the codec as `__threads` (`ResolvedConfig::thread_budget()`).
  At dispatch, `t = clamp(B / max(1, runnable_jobs), 1, B)`, where `runnable_jobs` counts
  queued plus running jobs. A single 4 GB video gets the whole machine; 10,000 PNGs get one
  thread each across `B` concurrent jobs. A job keeps its `t` until it finishes; new arrivals
  wait for free slots, so threads never exceed `B` (plus HW encoder work, which the HW
  semaphore bounds separately). Interactive single files jump the queue.
- **Engines honour `__threads`**: oxipng and ravif run inside a scoped rayon pool of `t`
  threads; libjxl gets a thread-parallel runner of `t`; libwebp enables `thread_level` when
  `t > 1`; zstd sets `nb_workers = t`; FFmpeg gets `-threads t` plus `pools=t` for x265 and
  `lp=t` for SVT-AV1; FLAC/Opus/mozjpeg are single-threaded per file and rely on file-level
  parallelism. The solver's quality-search encodes run sequentially within the job's budget.
- **Workers** receive `__threads` in the request config like any other key; a worker process
  is one job at a time, and the pool runs at most `B` worker jobs concurrently. Engines that
  size a process-wide pool once (Binaryen, the global rayon pool) cannot follow a per-job
  value, so the pool starts each worker with `BINARYEN_CORES` and `RAYON_NUM_THREADS` set to
  the job's `t` and reuses an idle worker only for a job with the same `t` (an idle worker of
  another size is retired when the pool is full). External tools get neither variable.

### 4.7 Preview size

`ProgressSink::preview` images are sized by the UI, not by the codec. A viewer tells its
session the work area it shows the grid in (`Session::set_preview_work_area`); the core
computes the long edge from that area and the session's file count with the pure function
`lighter_core::preview::preview_edge` (DESIGN.md §10.11: tile solver, ladder 128–2048 px,
Σ N·e² ≤ 8 Mi px, `None` above 100 files) and puts it in every job's config as `__preview_px`
(`ResolvedConfig::preview_long_edge() -> Option<u32>`). The edge only shrinks while a batch
grows, so stored previews never need a second encode. Codecs downscale the pixels they
already decoded (area-averaging) to that long edge and never decode again for a preview; the
core area-averages anything larger before it stores it, and workers do so before the frame
crosses the pipe (frames are capped at 2048 px). Sessions without a viewer (CLI, plain API
calls) leave it unset, codecs then skip `preview()` entirely, and the core drops any preview
sent anyway, so headless batches pay nothing for previews.

## 5. Cells and telemetry (spec §3.2, §8.2)

```
bits 0..7   group_id
bits 8..9   state: 0 Queued, 1 Active, 2 Done, 3 Error/Optimal
bit  10     has_override_pip
bits 11..18 progress (Active) or savings % (Done), 0..=100; in state 3: 0 = Optimal, 255 = Error
bits 19..26 visual_luma_hash (deterministic from path hash; images may refine with mean luma)
bits 27..31 decay_frames (set to 31 on a state change; the renderer decrements per frame)
```
`CellUpdate { index: u32, packed: u32 }`, 8 bytes little-endian on the wire. Workers push into
a `crossbeam_queue::ArrayQueue<CellUpdate>` (capacity 65,536; on overflow the producer sets a
"resync" flag and the UI re-reads the authoritative cell array). The UI drains once per VSync
into its CPU mirror and uploads dirty ranges to the GPU storage buffer.

## 6. Sandbox and worker protocol (spec §8.5)

### 6.1 Launch
- Windows: process created suspended, assigned to a Job Object with
  `JOB_OBJECT_LIMIT_PROCESS_MEMORY` (default 2 GiB, video tool 4 GiB),
  `KILL_ON_JOB_CLOSE`, `DIE_ON_UNHANDLED_EXCEPTION`, `ACTIVE_PROCESS = 1`, UI restrictions
  (no clipboard, desktop, global atoms, system parameters), child-process creation blocked via
  `PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY`, then resumed. The worker lowers its own token
  to Low integrity and disables Win32k system calls before reading its first request
  (workers do pipe I/O only). External tools (FFmpeg, qpdf) keep medium integrity because they
  need file access to the input and a private scratch directory.
- Linux: `PR_SET_NO_NEW_PRIVS`, `RLIMIT_AS`/`RLIMIT_CPU`, Landlock (read input, write scratch
  dir only) when the kernel supports it, and a seccomp-bpf filter (`seccompiler`) that denies
  network sockets, `ptrace`, `mount`, `keyctl`, `bpf`, namespace and module syscalls. Workers
  additionally deny `execve` and all filesystem opens after startup.
- macOS: workers call `sandbox_init` with a deny-default profile allowing only the inherited
  pipes; external tools run under `/usr/bin/sandbox-exec -p <profile>` restricting reads to
  the input and writes to the scratch directory and denying network.
- Every sandboxed run has a wall-clock timeout (default: 120 s + 1 s per MB input; video:
  unlimited while progress advances, 60 s stall timeout).

### 6.2 Worker protocol (stdin/stdout of `lighter-worker[-gpl]`)
Frame: `u32 LE length` (of kind + payload), `u8 kind`, payload.
- core → worker: `0x01 Request` (UTF-8 JSON: `{"codec":"jpeg","name":"a.jpg","len":123,"config":"<base64 ResolvedConfig::encode>"}`),
  `0x02 InputChunk` (raw bytes, ≤ 1 MiB each), `0x03 InputEnd`.
- worker → core: `0x10 Progress` (u8), `0x11 Preview` (u16 w, u16 h, RGBA8), `0x12 Log` (UTF-8),
  `0x13 OutputMeta` (JSON), `0x14 OutputChunk`, `0x15 OutputEnd`, `0x16 Error`
  (JSON `{"kind":"Corrupt","message":"..."}`), `0x17 Waveform` (u8 peaks), `0x18 PageAspect`
  (f32 LE width pt, f32 LE height pt, u32 LE pages), `0x1F Ready`. Workers send preview frames
  only when the request config carries `__preview_px`.
- The worker's first frame is `0x1F Ready` (`{"protocol":3,"pid":…,"sandbox":[…]}`); the core
  refuses a worker that reports another protocol version. Version 3 adds the `transformed`
  flag on `OutputMeta` for explicit content edits. Version 2 added declared-default
  marks in the config encoding, compound output extensions and the `AlreadyOptimal` error kind.
- A worker processes requests sequentially and exits after `--max-jobs` (default 32), on
  stdin EOF, or after 2 s idle. Any protocol violation kills the worker; the file fails with
  `CodecError::Other` and the next file gets a fresh worker. A worker also exits after sending
  any other error (engine state may be inconsistent), except `AlreadyOptimal`: that is an answer,
  so a folder of already optimized files keeps one worker.
- Workers are pooled per executable and per thread budget (§4.6), pool size ≤ rayon pool size.

## 7. IPC (`lighter-ipc`, spec §5.1)

- Endpoint: Windows `\\.\pipe\lighter-ipc-{user_sid}` (DACL: current user only,
  `PIPE_REJECT_REMOTE_CLIENTS`, first instance created with `FILE_FLAG_FIRST_PIPE_INSTANCE`);
  Linux `$XDG_RUNTIME_DIR/lighter/ipc.sock` (fallback `/tmp/lighter-{uid}/ipc.sock`, dir 0700);
  macOS `$TMPDIR/lighter-{uid}/ipc.sock`.
- Wire: `u32 LE length` + UTF-8 JSON. Max message 256 MiB.
- Messages: `{"v":1,"type":"open","mode":"instant"|"aggressive"|"slab","paths":[...],"source":"shell"|"cli"|"dock"}`,
  `{"v":1,"type":"open_list","mode":...,"list":"<path to utf-8 list file>"}`,
  `{"v":1,"type":"focus"}`, reply `{"v":1,"type":"ack","accepted":N}` or
  `{"v":1,"type":"error","message":"..."}`.
- Whoever owns the endpoint is "the instance": `lighter-app` while open, otherwise a
  `lighter --from-list` batch process while it runs. A batch process that receives `open`
  appends the paths to its queue (one toast for the combined batch).
- The shell DLL implements the client side with its own minimal JSON writer (no serde in the
  DLL to keep Explorer's footprint small).

## 8. Shell integration

- Windows (spec §5.1): `lighter_shell_ext.dll` exposes `IExplorerCommand` (+
  `IObjectWithSite`, `IEnumExplorerCommand` for the optional submenu) and `IClassFactory`,
  CLSID `{6B9B7B00-4C19-4E5A-9F1D-1A9E0F4C1A11}`. `Invoke` collects every `IShellItem`
  path once, tries the pipe (200 ms connect timeout), else writes
  `%TEMP%\lighter-batch-<uuid>.list` and launches `lighter.exe --from-list <file> --mode <m>`
  with `CREATE_NO_WINDOW`. Sparse package `Lighter.ShellExtension` declares
  `desktop4:FileExplorerContextMenus` for `*` and `Directory` and `com:ComServer` pointing at
  the DLL in the external location. Installation signs a local copy of the package and
  registers notification links through the GUI executable. It forwards one URI to the CLI
  with `CREATE_NO_WINDOW`. Registration and removal use `lighter shell install` /
  `lighter shell uninstall` (WinRT `PackageManager.AddPackageByUriAsync` with
  `ExternalLocationUri`, `RemovePackageAsync`), invoked by the MSI. Legacy menu:
  `HKCU\Software\Classes\*\shell\Lighter` and `...\Directory\shell\Lighter` with
  `MultiSelectModel=Player` and `ExplorerCommandHandler` = CLSID (same handler, so one
  invocation receives the whole selection).
- Toast: WinRT `ToastNotificationManager` with AUMID `Lighter.Lighter` (Start Menu shortcut
  carries `System.AppUserModel.ID`); buttons use protocol activation
  `lighter://undo/<session>` and `lighter://open/<session>`; `HKCU\Software\Classes\lighter`
  routes installed packages through `lighter-app.exe --uri "%1"`. The GUI entry point validates the link
  and launches the CLI without a console window.
- Linux: `lighter-shell-nautilus` (`libnautilus-lighter.so`, NautilusMenuProvider via GObject
  C ABI, no Python), Dolphin `kio/servicemenus/lighter.desktop`, Nemo `lighter.nemo_action`,
  Thunar custom action merged into the user's `uca.xml` by `lighter shell install`. The
  extension behaves like the Explorer command (same `[shell]` settings, socket, list file and
  `lighter --from-list <file> --mode <m>` fallback); Dolphin, Nemo and Thunar can only run a
  command, so they run `lighter --from-shell %F`. Files and install map: `packaging/linux/`.
  Notifications through `org.freedesktop.Notifications` (D-Bus, `zbus`) with `undo`/`open` actions.
- macOS: NSServices entry `Make Lighter` in `Lighter.app/Contents/Info.plist` handled by the
  app, plus a Finder Quick Action (`Make Lighter.workflow`) installed to `~/Library/Services`
  by `lighter shell install`; Dock drop via `CFBundleDocumentTypes` (`public.item`).
  Notifications via `UNUserNotificationCenter` with Undo/Open actions. That API needs a bundle
  identifier, so a bare `lighter` outside `Lighter.app` (the CLI tarball, a source build) notifies through
  `osascript` `display notification` instead, without buttons; `lighter undo` covers Undo.

## 9. CLI (`lighter`, spec §9.1)

```
lighter <paths...> [--max-size 1MB] [--format webp] [--intensity balanced] [--overwrite]
        [--<group>.<param> <v>] [--<codec>.<param> <v>] [--json] [--fail-on-error]
lighter --from-list <file> [--mode app|background|aggressive] [--silent] [--toast|--no-toast]
lighter --from-shell [--mode app|background|aggressive] <paths...>   file-manager entry: --from-list
                                with the paths given inline; mode defaults to [shell] mode
lighter --stdin --format avif > out.avif
lighter watch <dir> [--overwrite]
lighter serve [--bind 127.0.0.1:8080] [--auth-token <t>]
lighter completions <bash|zsh|fish|powershell>
lighter shell install|uninstall|status
lighter config get|set|reset|path
lighter --uri lighter://undo/<session>[,<session>...]|lighter://open/<session>[,...]
lighter undo [<session>]
lighter app [paths...]          launch/focus the desktop slab
```
Group/codec flags are generated at runtime from `Registry::schema()` with clap's builder API.
`--json` prints one JSON object per file plus a summary (newline-delimited). Exit codes: 0 ok,
1 usage error, 2 some files failed with `--fail-on-error`, 3 nothing processed (130 after
Ctrl+C). A context-menu batch (`--from-list`, `--from-shell`) notifies when it finishes if no
terminal is attached; `--toast` forces the notification, `--no-toast` suppresses it. One
notification covers every click that joined the batch, so its links name each session of it.
Settings flags given to a context-menu batch apply to it alone: it neither joins nor serves
other clicks (with `--mode app` / `--mode slab` they are refused). Flags that would be ignored are usage
errors: `--mode`/`--toast` without `--from-list`/`--from-shell`, settings with `--uri`,
`--overwrite` with `--output`. In the JSON summary `files` = done + optimal + failed, where
`failed` includes named paths that do not exist (also counted in `missing`).

## 10. Server (`lighter serve`, spec §9.2)
- `GET /` self-contained mirror (HTML + JS + WGSL, WebGPU with Canvas 2D fallback, fonts
  embedded as WOFF2 data).
- `GET /api/v1/schema` JSON Schema generated from the registry.
- `POST /api/v1/compress` streaming multipart (`file` part + optional `config` JSON part);
  response body streams the result. `X-Lighter-Result` is `done` for a generated result and
  `optimal` for an unchanged original. Other headers include `X-Lighter-Original-Bytes`,
  `X-Lighter-Compressed-Bytes`, `X-Lighter-Savings-Pct`, `Content-Disposition` with the output
  name. Validation errors: 422 with JSON body.
- `POST /api/v1/sessions` (multipart, many files) → `{"id": ...}`; `GET /api/v1/sessions/:id`
  summary; `GET /api/v1/sessions/:id/files/:index` download result.
- `WS /api/v1/sessions/:id` first message text JSON (session header: groups, count), then
  binary frames of packed `CellUpdate`s (multiple of 8 bytes), identical to the desktop buffer.
- `--auth-token`: required `Authorization: Bearer <t>` (constant-time compare) on `/api/*`;
  the mirror page asks for the token once and keeps it in `sessionStorage`.
- Binding to a non-loopback address without `--auth-token` is refused
  (`ServeError::UnauthenticatedRemote`, whose message suggests `--auth-token` or `127.0.0.1`);
  `ServeOptions::allow_unauthenticated_remote` (an explicit CLI flag) serves anyway and logs a
  warning. Loopback binds need no token.

The full HTTP/WS contract is `crates/lighter-server/web/README.md`. The library API for the CLI:

```rust
let mut opts = lighter_server::ServeOptions::new(engine);   // the CLI's Engine
opts.bind = "127.0.0.1:8080".parse()?;                      // default; port 0 = any free port
opts.auth_token = Some(token);                              // optional
let server = lighter_server::Server::bind(opts).await?;     // validates, binds, prepares temp dir
println!("{}", server.url());
server.run(shutdown_future).await?;                         // or lighter_server::serve(opts, f)
```

`ServeError` (thiserror) covers `UnauthenticatedRemote`, `InvalidToken` (printable ASCII, no
spaces, ≤ 1024), `Bind` (with a hint for ports in use), `TempDir` and `Io`. `Limits` holds
`max_upload_bytes` (64 GiB), `max_files` (100 000), `max_sessions` (32), `session_ttl` (1 h)
and `min_free_disk_bytes` (1 GiB).

- **Uploads** stream to `<temp>/lighter-serve-<id>/<session>/<index>/<name>` (never buffered
  whole; the server folder is `0700` on Unix): `config`/`overrides`/`screen` parts first, then files, each handed to the core
  session while later files still upload. Names are reduced to their last component, cleaned
  of control/direction characters and made valid on every OS. `413` over the size or file
  limit, `507` when the volume would drop below the free-space reserve, `503` when every
  session slot holds a session that is still running or watched.
- **Sessions** are core sessions with `output = beside` forced on every group (results land
  next to the upload and are streamed back; the schema hides `output`, setting it is `422`).
  The page's session tier (`all`, groups, codecs) is folded into the core's group and codec
  tiers and applied as a diff, so `/apply` re-runs exactly the files a change reaches, then
  `Session::apply` runs them at once. Per-file overrides are set after identification.
  Previews: `Session::set_preview_work_area` from the `screen` part (§10.11); `?edge=` larger
  than the stored preview is area-averaged down.
- **Cells on the wire** are the core's with three translations: upload index instead of file
  id, unrecognised files as Final/Error (255) in the misc group instead of hidden, and files
  still being identified as Queued. Each socket drains its own `CellTap` at ≤ 30 Hz; a socket
  that falls behind the ring gets one restating frame. The snapshot is always one binary
  message, deltas are split at 65,536 updates. `totals` (> 100 files) at ≤ 4 Hz, `results`
  (≤ 100 files) whenever a file finishes, again after each re-run, `end` once the session is
  idle (again after each `/apply`); auth failures close with 4401.
- **Lifetime**: `DELETE` cancels unfinished work but keeps results downloadable; a settled
  session with no open socket or download expires `session_ttl` after its last request and is
  the first evicted when slots or disk run short (one being downloaded is never cut off).
  Session folders and undo journals are deleted on expiry and shutdown; a crashed server's
  folder (this user's, `.lock` unlocked and older than a minute) is deleted by the next. The
  archive names entries as the downloads but valid on every OS (`a:b.json` → `a_b.json`).
- **Hardening**: on loopback binds the `Host` must be a loopback name (DNS rebinding → 421);
  cross-origin `Origin`s are refused on state-changing requests and socket upgrades (403);
  the page CSP of the web README, `nosniff`, `no-referrer`, `X-Frame-Options: DENY`,
  same-origin COOP/CORP; API responses add a `sandbox` CSP and `no-store`. Static files are
  embedded at build time with strong ETags (`no-cache` + `304`) and Brotli/gzip copies.

## 11. Packaging (spec §10) — offline by construction
The binding plan is [DISTRIBUTION.md](DISTRIBUTION.md): the artifacts, a specification for each,
the pipeline, what users see on first run, and the owner's deviations from spec §10. If this
summary and that file disagree, DISTRIBUTION.md wins.
- Lighter is published only as files attached to GitHub Releases, built by GitHub Actions with no
  secrets. There is no store, package manager, hosted repository, registry or code-signing
  certificate (owner decision; DISTRIBUTION §2.1 lists the spec §10 items this drops).
- Every artifact contains all binaries, workers, bundled tools, fonts and shell integration.
  Installing and running never touch the network. `xtask fetch-deps` is the only networked build
  step: it downloads the archives pinned in `packaging/deps.lock.toml` (SHA-256 verified) into
  `$LIGHTER_DEPS_CACHE`, trying `$LIGHTER_DEPS_MIRROR` first.
- Minimum platforms: Windows 10 1809 (build 17763), x64 and ARM64; macOS 12, universal; Linux with
  glibc 2.28, x86_64 and aarch64, built in `manylinux_2_28` containers and checked by `xtask audit`.
- Windows: an unsigned WiX MSI per architecture, per user by default
  (`%LOCALAPPDATA%\Programs\Lighter`, no UAC) or per machine with `ALLUSERS=1` or the shipped
  `.mst`, plus a portable zip. Custom actions run `lighter shell install` and `lighter shell
  uninstall` (`--all-users` per machine). On Windows 11, `shell install` signs a copy of the
  unsigned sparse package on the machine with a fresh self-signed certificate whose key is
  destroyed right after signing, trusts it in `CurrentUser\TrustedPeople` (per user) or
  `LocalMachine\TrustedPeople` (per machine), registers the package, and removes the certificate
  on uninstall; any failure falls back to the legacy verbs. SmartScreen asks once per downloaded
  version; Smart App Control blocks Lighter.
- macOS: a universal `Lighter.app`, tools in `Contents/Helpers`, ad-hoc signed inside out with the
  hardened runtime, shipped as a DMG and a CLI tarball. Gatekeeper blocks the first launch of each
  downloaded version until the user chooses "Open Anyway".
- Linux: `.tar.xz`, `.deb`, `.rpm` (unsigned; dnf and zypper install local files) and AppImage, the
  packages named `lighter-app` because distros already ship an unrelated `lighter`; and an OCI
  image as a `docker load` file for musl, old-glibc and container hosts.
- Every release: `SHA256SUMS`, a CycloneDX SBOM per artifact, GitHub artifact attestations (public
  repository only), offline bundles per OS, the source tarball and the GPL corresponding-source
  tarball, without which no release is published.

## 12. Sandbox API contract (shared by the core runtime and sandbox workstreams)

```rust
// lighter_core::tools
pub struct ToolLocator { .. }
impl ToolLocator {
    /// Search order: $LIGHTER_TOOLS_DIR, <exe_dir>/tools, <exe_dir>/../lib/lighter/tools,
    /// <exe_dir>/../Resources/tools (macOS bundle), then PATH with feature `system-codecs`.
    /// A tool is found at <root>/<name>[.exe] or <root>/<dir>/<name>[.exe] where <dir> is the
    /// tool's family directory (`ffmpeg` for ffmpeg/ffprobe, `qpdf` for qpdf).
    pub fn discover() -> Self;
    pub fn with_root(root: PathBuf) -> Self;
    pub fn path(&self, tool: &str) -> Option<PathBuf>;
    /// lighter-worker / lighter-worker-gpl: $LIGHTER_WORKER_DIR, then next to current_exe().
    pub fn worker(&self, host: SandboxHost) -> Option<PathBuf>;
}

// lighter_core::sandbox
pub struct SandboxLimits { pub memory_bytes: u64, pub wall_timeout: Option<Duration>, pub stall_timeout: Duration }
impl SandboxLimits {
    /// Defaults from §6.1 scaled by input size.
    pub fn for_input(len: u64) -> Self;
}
pub struct WorkerPool { .. }   // Send + Sync
impl WorkerPool {
    pub fn new(locator: Arc<ToolLocator>, max_workers_per_host: usize) -> Self;
    /// Runs `codec_id` inside the worker for `host` (Worker or WorkerGpl). Streams progress and
    /// previews into `sink`, honours `sink.is_cancelled()` (kills the worker), returns
    /// OutputMeta with OutputData::Bytes.
    pub fn run(&self, host: SandboxHost, codec_id: &str, input: &InputSource, config: &ResolvedConfig,
               sink: &dyn ProgressSink, limits: &SandboxLimits) -> Result<OutputMeta, CodecError>;
    pub fn shutdown(&self);
}
/// Runs a bundled tool under the OS sandbox (§6.1) with ToolInvocation's limits.
pub fn run_tool(locator: &ToolLocator, invocation: &ToolInvocation, sink: &dyn ProgressSink,
                on_line: Option<&(dyn Fn(&str) + Sync)>) -> Result<ToolOutput, CodecError>;
/// Entry point of lighter-worker[-gpl]: applies self-lockdown, serves §6.2 frames using
/// Registry::builtin(), exits per §6.2.
pub fn worker_main() -> std::process::ExitCode;
```
The runtime workstream's `host::CoreHost` implements `HostServices` on top of these; the
pipeline calls `WorkerPool::run` for `Worker`/`WorkerGpl` codecs and calls `compress`
in-process (under `catch_unwind`) for `InProcess`/`ExternalTool` codecs.
