# LIGHTER — MACHINE-READABLE ENGINEERING SPECIFICATION (v1.1)

> **Audience:** Autonomous coding agents / implementation systems.
> **Normative Keywords:** `MUST`, `MUST NOT`, `SHOULD`, `MAY` follow RFC 2119.
> **Scope:** Complete system specification. No phases, no roadmap, no marketing prose.

---

## 1. SYSTEM IDENTITY & HARD CONSTRAINTS

```yaml
name: Lighter
category: Universal Local-First File Compressor & Optimizer
language: Rust (Edition 2024)
license: Dual MIT / Apache-2.0
runtime_constraints:
  electron_or_webview: FORBIDDEN
  external_runtime_deps: FORBIDDEN # No Docker, Python, Node, or system FFmpeg required
  gpu_accelerated_ui: REQUIRED     # GPUI (Metal/DX12/Vulkan/WebGPU) or winit + wgpu
  target_fps: 120
  cold_start_ms: "< 100"
  idle_rss_mb: "< 25"
  metadata_bytes_per_file: "<= 64"
  directory_walk_throughput: ">= 250_000 files/sec"
  core_cli_binary_mb: "< 15"       # Excluding bundled FFmpeg/Ghostscript codecs
surfaces:
  - desktop_gui       # macOS (ARM64/x64), Windows (x64/ARM64), Linux (Wayland + X11)
  - os_shell_context  # Windows 11/10 Explorer 1-click context menu, macOS Finder Quick Action, Linux file managers
  - cli               # `lighter`
  - web_server        # `lighter serve` (embedded Axum HTTP + WebSocket + static WebGPU/Canvas mirror)
```

---

## 2. VISUAL DESIGN TOKENS & STRICT EXCLUSIONS

```yaml
palette:
  canvas_base: "#141415"          # Matte graphite primary window surface
  control_compartment: "#111112"  # Downward-expanding settings strip
  hairline_divider: "#262628"     # 1px outer border, tile seams, compartment divider
  primary_ink: "#F4F4F5"          # Active values, explicit overrides, primary labels
  muted_ink: "#71717A"            # Inherited values, sub-labels, inactive tabs
  savings_accent: "#6B9B7B"       # Exclusively for byte-reduction percentages (e.g. -88%)
  active_frontier: "#FAFAFA"      # Live worker cells, selection rim, 3px override pip
  dimmed_canvas_opacity: 0.35     # Applied to non-selected groups/tiles when compartment is open

group_material_tints:
  images: [0.16, 0.17, 0.19]      # Cool slate monochrome
  docs:   [0.19, 0.17, 0.15]      # Warm ash monochrome
  video:  [0.15, 0.16, 0.16]      # Deep carbon monochrome
  audio:  [0.17, 0.17, 0.16]      # Neutral pewter monochrome
  misc:   [0.14, 0.14, 0.15]      # Base graphite

typography:
  ui_sans: "Inter, Helvetica Neue, sans-serif"
  numeric_mono: "JetBrains Mono, ui-monospace, monospace"
  numeric_features: "tnum"        # Tabular numerals REQUIRED to prevent horizontal jitter

window_chrome:
  style: borderless_frameless_slab
  corner_radius_px: 10
  outer_border: "1px solid #262628"
  top_left_controls: "3 monochrome dots, 30% opacity at rest, 80% on hover"
  top_right_global_trigger:
    icon: "custom 6-tooth 1px hairline gear (14x14px, open center)"
    rest_opacity: 0.30
    active_opacity: 1.00
    open_transform: "rotate(60deg)"
    note: "Canonical icon shown in visuals/01_idle_slab.png, visuals/02_drag_over_release.png, visuals/13_split_loupe_inspect.png. Earlier concept PNGs 03-11 show `+` in top-right; implementations MUST use the 6-tooth 1px hairline gear everywhere."

strict_exclusions:
  - NO gradients
  - NO purple/blue glow or neon accents
  - NO nested cards, boxes, or inner drop-zone borders
  - NO title bar divider, toolbar, sidebar, footer status bar, or scrollbars
  - NO modal dialogs or separate Settings windows
  - NO hover gear icons on tiles or groups
```

---

## 3. VISUAL STATE MACHINE & SPATIAL SUBDIVISION MATH

The window interior (`W x H`, zero outer padding) is partitioned deterministically from `N` files across `G` groups. All reference renders are packaged in `lighter_visuals.zip` with `MANIFEST.json`.

### 3.1 Layout Tiers
| State ID | Condition | Visual Reference | Layout & Rendering Rules |
| :--- | :--- | :--- | :--- |
| `IDLE` | `N == 0` | `01_idle_slab.png` | Full matte graphite surface, reactive dot-matrix WGSL shader, centered `Lighter` + `Drop files`, top-right 6-tooth 1px gear. Click anywhere opens native file picker. |
| `DRAG_OVER` | OS drag hover | `02_drag_over_release.png` | Outer 1px rim illuminates to `#F4F4F5`, dot-matrix contracts inward, center text becomes `Release` + `{count} files · {size}`. |
| `SINGLE` | `N == 1` | `03_single_file.png` | 100% full-bleed file representation (dark-veiled preview for image/video; hairline architectural grid/waveform for doc/audio). Bottom-left: `{filename}  {before} → {after}  {-pct%}`. |
| `DUAL` | `N == 2` | `04_dual_file_split.png` | 2 equal vertical halves (`W/2 x H`), separated by `1px #262628`. Each half renders its own preview + bottom-left metadata. |
| `SINGLE_ROW` | `3 <= N <= 10` | `05_ten_files_single_row.png` | `N` equal full-height vertical slices (`W/N x H`). Filenames hidden. Bottom-center per slice: `-XX%` (done, `#6B9B7B`), rising matte fill + `XX%` (active, `#F4F4F5`), `···` (queued, `#71717A`). |
| `GRID_WRAP` | `11 <= N <= 100` | `06_twentyfour_files_grid.png` | `rows = ceil(N / cols)` targeting balanced aspect ratio (e.g., `2x12` for 24). Zero scrollbars. 1px hairlines. |
| `MICRO_MOSAIC` | `N > 100` (up to `1_000_000+`) | `07_one_million_files_mosaic.png` | Single GPU-instanced draw call of uniform micro-squares (`>= 2px`). Completed: varied matte graphite; Active workers: `#FAFAFA` frontier; Queued: `#111112`. Bottom-left aggregate: `{N} files` + `{before} → {after}  {-pct%}`. |
| `GROUPED` | `G >= 2` | `08_grouped_500img_100docs.png` | Window partitioned horizontally into `G` vertical bands proportional to group count `count_g / N`, clamped to `min_band_width_px = 4`. Each band runs its own independent sub-grid/mosaic and monochrome tint. Bands `>= 90px` wide display `{count} {Group}` + `{-pct%}` at bottom-left. |
| `SPLIT_LOUPE` | Hold `Space` on visual file | `13_split_loupe_inspect.png` | 1px vertical `#F4F4F5` divider with hollow midpoint node across full-bleed preview. Bottom-left: `ORIGINAL {size}`; Bottom-right: `LIGHTER {size}  {-pct%}  SSIM {score}`. |

### 3.2 GPU 1,000,000-File Rendering Pipeline
- UI MUST NOT allocate per-file widgets or scene nodes when `N > 100`.
- Maintain a single flat GPU storage buffer `cells: Vec<u32>` (4 bytes/file = **4 MB** for 1,000,000 files):
  ```rust
  // Packed u32 bit layout per file cell:
  // bits 0..7   : group_id (u8, up to 256 groups)
  // bits 8..9   : state (0=Queued, 1=Active, 2=Done, 3=Error/Optimal)
  // bits 10..10 : has_override_pip (bool)
  // bits 11..18 : progress_or_savings_u8 (0..100)
  // bits 19..26 : visual_luma_hash (u8, deterministic tile variation)
  // bits 27..31 : decay_frames (0..31, 1-frame luminance pulse decay)
  ```
- Render entire mosaic in **1 instanced WGSL draw call** at 120 FPS.
- Pointer hover/click hit-testing MUST resolve in $O(1)$ arithmetic against group band offsets and `(cols, rows)` grid math.

---

## 4. 3-TIER CONFIGURATION CASCADE & INTERACTION SPEC

All configuration opens the **exact same downward-expanding obsidian compartment** (`#111112`) below a `1px #262628` horizontal divider. Window height animates via critically damped spring (`stiffness: 420.0, damping: 38.0`).

### 4.1 Resolution Hierarchy
```text
Tier 1: GlobalDefaults (persistent: ~/.config/lighter/config.toml or %APPDATA%\Lighter\config.toml)
   └── Tier 2: SessionGroupOverride (in-memory for current drop session, keyed by group_id or codec_id)
          └── Tier 3: FileOverride (in-memory for specific file_id)
```
- **Resolution Rule:** `effective(param) = file_override.or(session_group_override).or(global_default)`.
- **Visual Encoding:**
  - Inherited value: `#71717A` (muted ink).
  - Explicit override: `#F4F4F5` (primary ink) + `•` indicator; corresponding tile/group displays a `3px` `#FAFAFA` pip at top-right.
  - `Reset` / `Inherit` clears overrides at the active tier.
- **Direct Manipulation:** Numeric params (`DPI`, `MAX SIZE`, `PRECISION`) MUST support click-to-type and horizontal pointer scrubbing (`dx * step`).

### 4.2 Compartment Scopes
1. **Per-Session Group (`09_session_group_config_docs.png`):** Click any group band/label. Dims other bands to `0.35`, draws `1px #F4F4F5` bottom underline on selected band, opens compartment header `SESSION · {GROUP} ({count})` + `Reset`.
2. **Individual File (`10_single_file_override_1mb.png`):** Click any file tile. Dims all other tiles to `0.35`, frames selected tile with `1px #F4F4F5`, opens compartment header `FILE · {filename}` + `Inherit`.
3. **Extreme Multi-Type Filter (`11_extreme_100types_filter_bar.png`):** `⌘K`/`Ctrl+K`, `⌘F`/`Ctrl+F`, or click bottom edge. Adds single-line inline filter row (`Filter {G} types or {N} files…`) with clickable type chips (`PNG 4.2k  PDF 1.8k  [SVG 42]  +95`). Matching a type illuminates its vertical sliver in `#FAFAFA`; matching a filename illuminates its micro-square and opens `FILE · {filename}`.
4. **Global Defaults (`12_global_defaults_expanded.png`):** Click top-right 6-tooth hairline gear (rotates `60°`) or `⌘,` / `Ctrl+,`. Shows scope row `GLOBAL DEFAULTS` + inline tabs `[All]  Images  Docs  Video  Audio ...` above parameter row.

### 4.3 Commit Safety, Export & Shortcuts
- **Live vs. Deferred Apply:** Batches `< 50` files re-compress live; batches `>= 50` files show a quiet inline `Apply` trigger so scrubbing never thrashes disk I/O.
- **Drag-Out Export:** Dragging any completed tile/group out of the window exports compressed file(s) via native OS drag-and-drop.
- **Clipboard Round-Trip:** `⌘V` / `Ctrl+V` compresses clipboard image/file in memory and writes the lighter output back to the clipboard.
- **Undo:** `⌘Z` / `Ctrl+Z` restores Trash-moved originals from recent overwrite actions.
- **Dismiss:** `Esc` or clicking dimmed canvas collapses the compartment.

---

## 5. OS SHELL & WINDOWS EXPLORER CONTEXT MENU INTEGRATION (CRITICAL)

Users MUST be able to right-click one file, thousands of files, or directories in their native OS file manager and optimize in **one click** without manually launching the app.

### 5.1 Windows 11 & Windows 10 Explorer Context Menu (`crates/lighter-shell-win/`)
- **Windows 11 Top-Level Modern Menu (MUST NOT be buried under "Show more options"):**
  - Implement a native, zero-dependency Rust COM in-process DLL (`lighter_shell_ext.dll`) exposing `IExplorerCommand` (`GetTitle`, `GetIcon`, `GetState`, `Invoke`, `GetFlags`, `EnumSubCommands`).
  - Ship and register a **Sparse MSIX Package** (`AppxManifest.xml` declaring `desktop4:FileExplorerContextMenus` + `com:ComServer` with `ExternalLocation` pointing to the installed directory) automatically during `.msi` / `.exe` installation.
  - Display crisp monochrome Lighter icon + label **`Make Lighter`** directly on the Windows 11 top-level right-click menu for files (`*`), folders (`Directory`), and mixed multi-selections.
- **Windows 10 & Legacy Shell Fallback:**
  - Register `HKCU\Software\Classes\*\shell\Lighter` and `HKCU\Software\Classes\Directory\shell\Lighter` with `MultiSelectModel = Player` (or `DelegateExecute` routed to the same COM handler) so Windows 10 and Windows 11 "Show more options" work identically.
- **Single-Instance Batch Coalescing & Large-Selection Safety:**
  - `IExplorerCommand::Invoke(psiItemArray, ...)` MUST collect all selected `IShellItem` paths in a single invocation (NEVER spawn `N` processes for `N` selected files).
  - Forward paths to an already-running Lighter daemon/instance via Windows Named Pipe (`\\.\pipe\lighter-ipc-{user_sid}`).
  - If no instance is running, write paths as UTF-8 lines to a temp response file (`%TEMP%\lighter-batch-<uuid>.list`) and launch `lighter.exe --from-list <path>` to bypass the Win32 32,767-character command-line limit for 10,000+ selected files.
- **One-Click Execution Modes (Configurable under Global Defaults → `SHELL`):**
  - **Instant Background Mode (Default):** Immediately optimizes selected files using Global Defaults without stealing window focus; shows a single native Windows toast notification (`12 files · 48.2 MB → 7.1 MB (-85%)`) with an inline **`Undo`** button (restores originals from Recycle Bin if `Overwrite` was used) and **`Open`** button.
  - **Open in Slab Mode:** Launches/focuses the matte graphite slab pre-loaded with the selected files for live inspection or per-file overrides.
  - **Optional Submenu (`EnumSubCommands`, toggleable in Global Defaults):**
    - `Make Lighter` (1-click using Global Defaults)
    - `Make Lighter (Aggressive)`
    - `Open in Lighter…`
- **Clean Uninstall:** Uninstaller MUST unregister the Sparse MSIX package (`Remove-AppxPackage` / WinRT `PackageManager::RemovePackageAsync`) and remove all `HKCU` registry entries cleanly without requiring Explorer restart.

### 5.2 macOS & Linux Shell Parity
- **macOS:** Finder Quick Action / Services menu extension (`NSServices` + App Extension) exposing `Make Lighter` on right-click in Finder, plus Dock drop target.
- **Linux:** Native file-manager context menu integrations installed automatically by `.deb`/`.rpm`/Flatpak:
  - GNOME Files (Nautilus): Python-free native extension or `.desktop` / `nautilus-actions` script forwarding to `lighter --from-list`.
  - KDE Plasma (Dolphin): `kio/servicemenus/lighter.desktop` service menu.
  - XFCE (Thunar) & Cinnamon (Nemo): `uca.xml` / `.nemo_action` entry.

---

## 6. HYPER-MODULAR RUST ARCHITECTURE

### 6.1 Cargo Workspace Layout
```text
lighter/
├── Cargo.toml
├── crates/
│   ├── lighter-plugin-sdk/    # Zero-dep public traits: FileGroup, CodecPlugin, ParamDef, ResolvedConfig, ProgressSink
│   ├── lighter-core/          # Scheduler, 3-tier cascade resolver, target-size solver, atomic I/O, sandbox runner
│   ├── lighter-registry/      # Magic-byte sniffer + compile-time (`inventory`) & Wasmtime plugin loader
│   ├── lighter-ipc/           # Cross-platform single-instance IPC (Named Pipes on Win, Unix sockets on macOS/Linux)
│   ├── lighter-shell-win/     # Windows 11/10 COM IExplorerCommand DLL + Sparse MSIX manifest builder
│   ├── lighter-codecs/
│   │   ├── codec-images/      # PNG, JPEG, WebP, AVIF, JXL, GIF, HEIC, TIFF, SVG
│   │   ├── codec-video/       # FFmpeg FFI + HW adapters (VideoToolbox, NVENC, QSV, AMF, VAAPI)
│   │   ├── codec-docs/        # PDF, DOCX, PPTX, XLSX, ODT, EPUB
│   │   ├── codec-audio/       # Opus, AAC, FLAC, MP3, WAV, OGG
│   │   └── codec-misc/        # Zstd, Brotli, Zopfli, JSON, XML, WOFF2, WASM
│   ├── lighter-ui/            # 120 FPS GPU desktop app (GPUI / wgpu + WGSL shaders)
│   ├── lighter-cli/           # Standalone CLI (`lighter`) with auto-generated clap flags & shell completions
│   └── lighter-server/        # Embedded Axum HTTP/WebSocket server (`lighter serve`) + static WebGPU mirror
└── plugins/                   # External Wasmtime (WASM Component Model) community plugins
```

### 6.2 Plugin SDK Traits (Auto-Generating UI, CLI & API)
Every `ParamDef` declared by a `FileGroup` or `CodecPlugin` MUST automatically generate:
1. Desktop bottom-compartment inline controls (toggle, enum strip, scrubbable number, byte-size input).
2. CLI flags (`--{group}.{param}` and `--{codec}.{param}`).
3. Web server JSON schema and validation rules.

```rust
pub enum ParamKind {
    Enum { options: &'static [&'static str], default_idx: usize },
    Number { min: f64, max: f64, step: f64, default: f64, unit: &'static str },
    ByteSize { default: Option<u64> }, // e.g., MAX SIZE: 1 MB
    Bool { default: bool },
}

pub struct ParamDef {
    pub key: &'static str,
    pub label: &'static str,
    pub kind: ParamKind,
}

pub trait FileGroup: Send + Sync {
    fn id(&self) -> &'static str;
    fn display_name(&self) -> &'static str;
    fn canvas_tint(&self) -> [f32; 3];
    fn default_schema(&self) -> &'static [ParamDef];
}

pub trait CodecPlugin: Send + Sync {
    fn id(&self) -> &'static str;
    fn group_id(&self) -> &'static str;
    fn sniff(&self, header: &[u8]) -> u8; // 0 = no match, 1..=255 = confidence
    fn config_schema(&self) -> &'static [ParamDef];
    fn requires_sandbox(&self) -> bool;   // true for C/C++ FFI codecs (FFmpeg, Ghostscript, etc.)
    fn compress(
        &self,
        input: &InputSource,
        config: &ResolvedConfig,
        sink: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError>;
}
```

### 6.3 External Plugin Sandboxing
- Load optional `.wasm` plugins from `~/.config/lighter/plugins/` via **Wasmtime (WASM Component Model)** with strict fuel/memory limits and zero ambient filesystem access (input/output passed strictly as explicit byte streams/handles).

---

## 7. COMPRESSION ENGINES, TARGET-SIZE SOLVER & GUARANTEES

### 7.1 Best-in-Class Codec Matrix (Magic-Byte Routed)
| Group | Formats | Engines | Default Strategy |
| :--- | :--- | :--- | :--- |
| `images` | PNG, JPEG, WebP, AVIF, JXL, GIF, HEIC, TIFF | `oxipng` + `libimagequant`, `mozjpeg`, `libwebp`, `SVT-AV1`/`rav1e`, `libjxl`, `gifsicle`/`gifski` | Perceptually lossless (`SSIMULACRA2 >= 82`), strip EXIF/GPS/XMP, preserve ICC profile |
| `images` | SVG, SVGZ | `usvg` + Rust SVGO pass | Precision 2, simplify paths, collapse transforms, strip editor metadata |
| `video` | MP4, MOV, MKV, WebM, AVI, ProRes | `FFmpeg` (libav* FFI) + HW (`VideoToolbox`/`NVENC`/`QSV`/`AMF`/`VAAPI`) + `SVT-AV1`/`x265` | CRF 23–26 H.265/AV1, `-movflags +faststart`, audio copy or 128k Opus |
| `docs` | PDF | `qpdf` + `lopdf` + internal re-routing of embedded rasters via `codec-images` + font subsetting | Flate/Brotli stream recompression, 150 DPI raster downsample, strip metadata |
| `docs` | DOCX, PPTX, XLSX, ODT, EPUB | Native zip walker → route `/media/*` through `codec-images`/`codec-video` → `zopfli` re-pack | Lossless XML + media optimization (60–85% reduction) |
| `audio` | WAV, FLAC, MP3, AAC, OGG, M4A | `libopus`, native AAC / `fdk-aac`, `flac` (level 8), `lame` | 128–160 kbps Opus or VBR AAC |
| `misc` | ZIP, TAR, JSON, XML, WOFF2, WASM | `zstd`, `brotli`, `zopfli`, `woff2`, `wasm-opt` | High-ratio recompression / lossless minification |

### 7.2 Target-Size Convergence Solver (`MAX SIZE`)
1. Run initial pass at active intensity preset.
2. If `output_bytes > target_bytes`: execute bounded binary search (max 4 iterations) over quality/quantization parameter while enforcing a perceptual quality floor (`SSIMULACRA2 >= 65`).
3. If still `> target_bytes` at floor, downscale dimensions proportionally (`sqrt(target_bytes / current_bytes)`) and run final pass.
4. For video: compute `video_bps = (target_bytes * 8 / duration_sec) - audio_bps` and run hardware-accelerated constrained-VBR or 2-pass encode.

### 7.3 Zero-Regression Guarantee
- If `compressed_bytes >= original_bytes`, discard temp artifact, mark cell `AlreadyOptimal (0%)`, and leave original untouched.

---

## 8. CONCURRENCY, I/O, SAFETY & SECURITY

1. **Three Isolated Execution Pools:**
   - **I/O & Discovery (`tokio` + `jwalk`):** Parallel recursive directory walk, 4 KB header magic-byte sniffing, atomic writes.
   - **CPU Compute (`rayon`):** Pinned to `max(1, num_cpus - 1)` so 1 core stays reserved for 120 FPS UI loop. Optional Eco mode caps to 50% on battery.
   - **Hardware Video Queue (Bounded Semaphore):** Limits concurrent HW encoder sessions (default 2–4) so 4K video encodes never starve fast image/doc jobs.
2. **Lock-Free Telemetry:** Workers push compact `CellUpdate(u32_index, packed_u32)` into a `crossbeam` ring buffer drained once per VSync directly into the GPU staging buffer.
3. **Atomic Writes:** NEVER truncate in place. Write to sibling `.lighter.<uuid>.tmp`, `fsync`, atomic rename.
4. **Trash-Safe Overwrite:** When `OUTPUT = Overwrite`, move original to OS Trash/Recycle Bin (`trash` crate) and record in session undo stack.
5. **Untrusted-File Process Sandboxing:** Any plugin where `requires_sandbox() == true` (FFmpeg, Ghostscript, C/C++ decoders) MUST execute inside a short-lived, memory-capped, OS-sandboxed worker subprocess (`seccomp` on Linux, Seatbelt on macOS, Job Objects on Windows) communicating over shared memory / pipes.
6. **Malicious Input Defenses:** Enforce max decompression expansion ratio (zip-bomb guard), reject archive path traversal (`../`), detect symlink loops during directory traversal, handle Windows extended-length paths (`\\?\`), read-only dirs, and filename collisions (`name.min.ext`, `name.min (2).ext`).

---

## 9. CLI & EMBEDDED WEB SERVER CONTRACTS

### 9.1 CLI (`lighter`)
- Auto-generated flags from `lighter-registry` schemas + shell completions (`fish`, `zsh`, `bash`, `powershell`).
- Core commands:
  - `lighter <paths...> [--max-size 1MB] [--format webp] [--<group>.<param> <val>] [--overwrite] [--json] [--fail-on-error]`
  - `lighter --from-list <utf8_path_file> [--silent] [--toast]` (used by OS context menu handlers)
  - `lighter --stdin --format avif > out.avif`
  - `lighter watch <dir> [--overwrite]`
  - `lighter serve --bind 127.0.0.1:8080 [--auth-token <token>]`

### 9.2 Embedded Web Server (`lighter serve`)
- Built into CLI binary via `axum` (zero external runtime).
- `GET /` — Serves self-contained static WebGPU/Canvas mirror of the matte graphite slab UI.
- `POST /api/v1/compress` — Streaming multipart upload → compressed stream response (headers include `X-Lighter-Original-Bytes`, `X-Lighter-Compressed-Bytes`, `X-Lighter-Savings-Pct`).
- `WS /api/v1/sessions/:id` — Streams binary `CellUpdate` frames matching the desktop GPU buffer protocol.

---

## 10. PACKAGING & ZERO-FRICTION DISTRIBUTION

- All core encoders statically linked or bundled inside the release artifact (optional `--features system-codecs` for distro maintainers).
- **macOS:** Signed & notarized universal `.dmg` (ARM64 + x64), `brew install --cask lighter`, `brew install lighter`, Dock drop target + Finder Quick Action.
- **Windows:** Signed `.msi`/`.exe` (WiX/NSIS), `winget install lighter`, `scoop install lighter`, Windows 11 top-level `IExplorerCommand` + Sparse MSIX + Windows 10 legacy Explorer context menu + CLI `PATH` registration.
- **Linux:** `.deb` (APT), `.rpm` (DNF), `.AppImage`, Flatpak (Flathub), AUR (`lighter-bin`). Native **Wayland + X11** (zero GTK/Qt lock-in; identical on GNOME, KDE, Hyprland, Sway) + Nautilus/Dolphin/Thunar/Nemo context menu entries.
- **Release CI:** GitHub Actions matrix emitting signed binaries, SHA-256 checksums, and CycloneDX SBOMs.
