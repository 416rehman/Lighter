# lighter-core API

How the UI, CLI, shell extensions and server drive the engine. Module paths are
`lighter_core::<module>`; types below are in `session` unless noted. The everyday types are
also at the crate root: `Engine`, `EngineOptions`, `EngineError`, `Session`, `SessionOptions`,
`SessionEvent`, `Priority`, `Totals`, `FileInfo`, `PreviewData`, `ApplyMode`, `ApplyPlan`,
`Scope`, `Target`, `View`, `FileId`, `FileStatus`, `Cell`, `CellState`, `CellUpdate`.

Features: `wasm-plugins` (default) loads WebAssembly plugins through Wasmtime. The workspace
dependency entry turns defaults off, so the app crate that creates the `Engine` enables
`lighter-core/wasm-plugins`; crates that only use types, and the worker executables, stay
without Wasmtime.

## Engine

One per process. Loads the registry (plus `*.wasm` plugins from `<config>/plugins`, their
compiled code cached in `<cache>/plugins`), `config.toml`, starts the pools and installs the
codec host services.

```rust
use lighter_core::session::{Engine, EngineOptions, SessionOptions, SessionEvent};

let engine = Engine::new(EngineOptions::default())?;       // platform paths, builtin codecs
for issue in engine.config_issues() { eprintln!("{issue}") } // invalid config values: reported, ignored
for e in engine.plugin_errors() { eprintln!("{e}") }
```

`EngineOptions` fields (all optional): `paths` (`paths::Paths::rooted(dir)` for portable or test
setups), `registry`, `load_plugins`, `global` (a `GlobalDefaults` instead of loading
`config.toml`), `pools` (`scheduler::PoolSizes`), `tools` (`tools::ToolLocator`), `install_host`
(also make this engine the process-wide host for codec work on threads it does not run; first
engine wins). Every job an engine runs uses that engine's host services, so several engines can
share a process; `host_services()` returns them for codec calls outside a session
(`lighter_plugin_sdk::host::with_host(engine.host_services(), || ...)`).

| Call | Purpose |
|---|---|
| `registry()`, `schema()`, `params()` | Codecs/groups; parameter definitions for controls, flags, JSON schema |
| `global_lookup(scope, key)`, `global_lookup_all(scope)` | Global Defaults tab values (`Lookup { value, origin, explicit }`) |
| `set_global(scope, key, value)`, `set_global_text(scope, key, "2MB")`, `reset_global(scope, key)` | Edit Global Defaults (validated, clamped); live sessions see it for files that have not run |
| `save_global()` | Atomic write of `config.toml`, comments and unknown keys kept |
| `shell_settings()`, `set_shell_settings(..)`, `performance()`, `set_performance(..)` | `[shell]`, `[performance]` (applied to the pools immediately) |
| `scheduler()` | `limit()` (CPU budget), `slots_in_use()`, `on_battery()`, `hw_video()` |
| `create_session(SessionOptions)`, `session(id)` | Sessions |
| `undo_session(id)`, `redo_session(id)` | `lighter://undo/<id>`: in-process if the session is live here, else from its journal |
| `journals()` | Sessions with undo history on disk |
| `shutdown()` | Stop dispatch; running jobs see cancellation |

Scopes are `cascade::Scope::{All, Group(u8), Codec(u16)}` (registry indices).

### CPU budget

The engine has a budget of `B = max(1, cores - 1)` CPU slots (`[performance] workers` lowers
it; Eco mode halves it on battery). Each job takes `t = clamp(B / runnable, 1, B)` slots when it
starts, where `runnable` counts queued plus running jobs, keeps them until it finishes, and hands
`t` to its codec as `__threads` (`ResolvedConfig::thread_budget()`). A lone large file gets the
whole machine, a folder of thousands of files one thread per file, and the threads of all running
jobs never exceed `B`. `scheduler::thread_share(budget, runnable, free)` is the formula.

## Sessions

```rust
let session = engine.create_session(SessionOptions::default());
let mut events = session.subscribe();                 // tokio broadcast receiver
let cells = session.cells().subscribe();              // per-frame cell updates
session.add_paths(["C:/Users/me/Pictures/Trip"]);     // returns immediately

// UI frame:
cells.drain(4096, |u| canvas.apply(u.index, u.packed));
if cells.take_resync() { canvas.reset(&session.cells().snapshot()) }

// CLI:
session.wait_idle(Duration::MAX);
let t = session.totals();
println!("{}", lighter_core::format::format_batch_summary(t.done, t.bytes_before, t.bytes_after));
```

Use `SessionOptions::default()` for a live batch that preserves exported copies.
Set `auto_start: false` to identify files and wait for `start()` or an explicit file save.
`Priority::Interactive` favors single-file or shell work. `discovery` controls hidden files
and links. Reserve `reuse_outputs: true` for disposable private upload directories.

Adding files
- `add_paths(iter)` walks folders in the background. Files arrive in natural order, depth
  first. Hidden/system entries, links, `*.lighter.*` / `*.min.*` outputs, Lighter
  temp files and cloud placeholders inside folders are skipped. Paths named explicitly are
  always taken. Walks of one session run one after another; adding a folder or files again adds
  only files that are new. Empty files count as unsupported (nothing to save).
- `add_bytes(name, bytes) -> FileId` for clipboard, stdin or uploads. Results stay in memory:
  `output_bytes(id) -> (bytes, extension)`.
- `import_results(&[id])` reads all saved paths for the selected exports and returns ready input IDs in
  output order. It reuses existing inputs. Run this off the UI thread because it reads file headers.

Queries (all cheap; none waits for work)
- `len()`, `totals()`, `group_totals(group)`, `codec_counts()`: incremental, O(groups).
- `file(id) -> FileInfo` (name, path, group, codec, status, sizes, SSIMULACRA2, output path,
  output dimensions when available, additional output paths, whether it replaced the original,
  error, notes such as `target not reachable` or `downscaled to 71%`, override pip, undone),
  `files(range)`, `name(id)`, `path(id)`, `errors()` (files still in the session).
- `preview(id) -> PreviewData` (RGBA, waveform, page aspect), budget 64 MB per session, oldest
  dropped first.
- `lookup(view, key)`, `lookup_all(view)`, `resolved(id)`: the cascade (`cascade::View`).

Previews
- `set_preview_work_area(Some((w, h)))`: the session is shown on a monitor with that work area in
  physical pixels (the browser mirror passes screen size × device pixel ratio). Each job then
  asks its codec (`__preview_px`) for `preview::preview_edge(files, area)`, the docs/DESIGN.md
  §10.11 policy: the tile solver's longest edge × 1.5 rounded up the ladder 128–2048, held to
  Σ N·e² ≤ 8 Mi px, `None` above 100 files. The edge never grows while files are added. Call it
  once per session; resizing the window does not change it.
- `set_preview_long_edge(Some(px))` asks for one fixed edge instead (64–2048 px).
- `preview_long_edge()` is the edge the next job gets. The default (neither call: CLI, plain API
  use) is `None`: codecs skip previews and any preview a codec sends anyway is dropped.
- Codecs downscale pixels they already decoded and never decode again for a preview. Stored RGBA
  previews are at most the edge the job asked for: larger ones are area-averaged down.

Settings and re-runs

For an explicit Apply button, keep one draft for the open session. Read its cascade
for all compartments. Editing the draft leaves running, queued and finished jobs alone.

```rust
use lighter_core::cascade::{Scope, Target};

let mut draft = session.settings_draft();
draft.set(Target::Session(Scope::Group(images)), "intensity", ParamValue::Enum(2))?;
let affected_files = draft.affected();
let show_apply = draft.has_changes();
// On Apply, send this snapshot to the serial engine queue.
if let Some(update) = draft.take_update() {
    let reruns = update.apply();
}
// On Discard, call draft.discard() instead of taking an update.
```

A draft counts each affected file once across all scopes. A reset that changes
inheritance without changing the effective configuration can be applied with zero
reruns. Refresh the draft with `refresh_defaults()` when global defaults change
and call `forget(id)` for removed files. The desktop saves global defaults
automatically for future jobs.

`draft.set_export(id, Some(plan))` stages an `ExportPlan` with the file settings.
Its `prepare` method runs in a normal job and can call `ExportJob::optimize` for each
staged destination. Use `output_count(id)` or `output_paths(id)` for the latest set.
Use `update.apply_and_start(&[id])` to start the edited file with Auto start off.
Other queued originals keep waiting for Start.

The direct override API retains its live and deferred modes for other callers.
```rust
use lighter_core::cascade::{Scope, Target};
let plan = session.set_override(Target::Session(Scope::Group(images)), "intensity", ParamValue::Enum(2))?;
match plan.mode {
    ApplyMode::Live => {}                                   // < 50 finished files: re-run after 150 ms
    ApplyMode::Deferred => show_apply_button(plan.affected),  // then session.apply()
    ApplyMode::None => {}
}
session.set_override_text(Target::File { file, group, codec }, "max_size", "500KB")?;
session.reset_override(target, Some("max_size"));         // None: every override of the target
```
Queued files pick up the latest settings when started. Each new **Beside** export keeps
the earlier copies. An overwritten file is re-encoded from the original in the trash.

### Resizing images, video and GIFs

Images and video share the same resize settings across the desktop, web interface and
CLI. Use the `--video.resize` options for video input, including conversion to GIF.
The encoder accounts for orientation and rounds video dimensions to even pixels.

| Mode | Behavior | CLI example |
|---|---|---|
| Off | Default. Keeps the original dimensions unless the size solver needs to reduce them. | `lighter photos/ --images.resize off` |
| Percent | Scales each side by 1–400 percent. Defaults to 60 percent. | `lighter photos/ --images.resize percent --images.resize-percent 60` |
| Fit | Preserves the whole image and fits it inside the specified box without changing its aspect ratio. | `lighter photos/ --images.resize fit --images.resize-width 1280 --images.resize-height 720` |
| Crop | Fills the box by trimming equal margins from opposite sides around the center. | `lighter photos/ --images.resize crop --images.resize-width 512 --images.resize-height 512` |

Width and height default to 1920 × 1080 and accept 1–16,384 pixels per side.
**Smaller only** is on by default. It prevents enlargement, so Crop can produce
a smaller box with the requested aspect ratio. Use `--images.smaller-only off`
to allow enlargement. Pixel, frame and memory limits still apply. Dimensions
refer to the displayed image after orientation. Animated images use the same
crop on every frame. Multi-page TIFF resizing is rejected to avoid page loss.
HEIC resizing requires a writable output format. SVG resizing requires rendering to PNG, GIF or PDF.

An intentional resize or crop sets `OutputMeta.transformed` and may produce
a larger file. An unchanged image keeps normal size checks. **Max size** can lower quality
but preserves explicit resize dimensions. With resize off, the solver can also downscale.
Pass `"2MB"` for an absolute size or `"60%"` for a budget of 60% of each input's bytes.
The percentage must be a whole number from 1 through 100.

### Trimming audio and video

**Trim start** and **Trim end** select positions in seconds from the beginning of
each source, in steps of 0.1 seconds. Both default to zero, which keeps the full
file. A zero start keeps the beginning. A zero end or a position past the last
frame keeps the rest of the file. The end is exclusive. A nonzero end must be
later than the start. Trimming requires a known duration and a start before the
file ends.

| Selection | CLI example |
|---|---|
| First 10 seconds of a song | `lighter song.flac --audio.trim-end 10` |
| 1.4 seconds of PCM audio, preserving WAV | `lighter take.wav --audio.format keep --audio.trim-start 0.7 --audio.trim-end 2.1` |
| From the second minute to the end | `lighter clip.mp4 --video.trim-start 60` |
| 1.5 seconds of picture and sound | `lighter clip.mp4 --video.trim-start 1.1 --video.trim-end 2.6` |

In the HTTP `config` part, use `trim_start` and `trim_end` under `audio` or
`video`. For example, `{"video":{"trim_start":1.1,"trim_end":2.6}}` selects
the last example. Each group has its own range.

* For lossless audio trims use **Lossless**, **Format Auto** and leave **Max
  size** off. **Keep** also supports trimming PCM WAV and AIFF. Some
  compressed formats require **Auto** to avoid another lossy encode.
* For video use **Balanced** or **Aggressive** and **Audio Auto**. Trimming
  re-encodes picture and sound. **Lossless**, **Audio Copy** with a soundtrack,
  and Dolby Vision profile 5 require stream copying and cannot trim accurately.
  Timed subtitle tracks are omitted. For videos with subtitle tracks, select
  **Beside** to preserve the original. **Overwrite** is refused in that case.
* The encoder uses the selected duration for size budgeting and reports it in
  `OutputMeta.duration_ms`. Playback duration can vary slightly with frame
  boundaries and codec padding. A real cut sets `OutputMeta.transformed` so the
  result survives even when it grows. A full-file range preserves the usual
  size checks.

Control
- `start()`, `cancel()` (stops walking, identification, queued and running jobs within one poll
  interval), `cancel_file(id)`, `remove_files(ids)` (never touches disk).
- `undo()`, `redo()`, `can_undo()`, `can_redo()`, `journal_path()`.

Events (`SessionEvent`): `Discovery { files, bytes }`, `FilesAdded { first, count }`,
`DiscoveryFinished(report)`, `CodecsAssigned`, `FileFinished { file, status }`, `Preview(id)`,
`PendingApply { files }`, `Applied { files, live }`, `Idle(totals)`, `Undone(report)`,
`Redone(report)`. A receiver that lags more than 65,536 events gets `Lagged`; re-read with the
queries. Per-frame state (progress, state changes) is only in the cells.

## Cells (`cells`)

`u32` per file: bits 0–7 group, 8–9 state (Queued, Active, Done, Final), 10 override pip,
11–18 progress or savings % (Final: 0 optimal, 255 error, 254 hidden), 19–26 luma hash, 27–31
decay. The board stores decay 0; updates that change state carry 31 for the renderer to count
down. `CellUpdate` is 8 bytes little-endian on the wire (`encode_updates`, `decode_updates`).
Each tap has a 65,536-entry ring; on overflow `take_resync()` turns true and the consumer
reloads with `snapshot_into`.

## Output and safety

- Beside: `name.lighter.ext`, collisions `name.lighter (2).ext`; format change `name.lighter.webp`.
  Compound extensions stay whole: `logs.tar.gz` → `logs.lighter.tar.zst` (`logs.lighter (2).tar.zst`).
  The split is `output::split_name`: a compression suffix (`gz`, `zst`, `xz`, `bz2`, `br`, …)
  after an inner extension of 1–4 letters or digits with at least one letter, other than `min`.
  A codec that reports only the suffix (`zst`) keeps the inner one (`tar`).
- Overwrite: the original goes to the OS trash first, then the output takes its name
  (`name.webp` for a format change). The journal records the trash entry before the rename.
  Until the rename, the name stays reserved: another file's output never takes it. A file the
  trash can't keep (on Windows, a path too long for the Recycle Bin) fails and is left as is.
- Writes go to a sibling `.lighter.<uuid>.tmp`, are flushed, then renamed in one step
  (`MoveFileExW … WRITE_THROUGH`; `renameat2(RENAME_NOREPLACE)` / `renamex_np(RENAME_EXCL)` plus a
  directory fsync on Unix). Timestamps (and Unix permissions) are copied from the original.
- Zero regression: a compression-only output that is not smaller is discarded and the file is marked optimal.
  So is a file whose codec returns `CodecError::AlreadyOptimal`. Any error a codec returns
  after its job was cancelled (a stopped tool's exit code, say) marks the file cancelled.
- A codec that returns its result as a file must write it inside its scratch directory
  (`InputSource::scratch()` or `host().scratch_dir()`); any other path fails the file and is
  never moved or deleted, so a buggy codec cannot take the user's input with it.
- Journal: `<data_dir>/journal/<session>.json`, one JSON object per line, locked by its process
  while live; journals older than 30 days are deleted at startup.

## Hosting codecs (`host`)

`CoreHost` implements `lighter_plugin_sdk::host::HostServices`: `compress_embedded` routes
embedded media back through the registry (depth limit 4; never larger; size, output, scale
and preview keys are dropped; the embedding job's `__threads` carries over). The format is kept (the codec's or its group's `format`
set to `Keep`) unless the request allows a change; `target_format: Some("jpeg")` asks for that
format (`jpg`, `tif` and similar spellings accepted) and only a result in that format (or the
input, when it already is one) is returned: a codec without the option, or one that fell back
to another format, gives `None`.
`max_dimensions` and `preserve_orientation_tag` reach the codec as `__max_width`/`__max_height`
and `__keep_orientation`; a result that breaks the format choice or the size bound is
discarded (`None`). The result carries the new extension, `width`/`height` and `ssimulacra2`.
`run_tool` runs bundled tools in the sandbox (cancellation, stall and limit semantics are the
`HostServices::run_tool` contract), `scratch_dir` returns a private folder removed when the job
ends, `acquire_hw_video` holds one of the 1–4 hardware encoder slots.

## Formatting (`format`)

The SDK's `bytesize` helpers (`parse`, `format_si`, `format_transition`, `format_savings`, …)
plus `format_file_count`, `format_count_and_size`
(`12 files · 184.0 MB`), `format_batch_summary` (`12 files · 48.2 MB → 7.1 MB (−85%)`),
`format_result`, `format_ssim`, `middle_truncate`, `format_duration`.
