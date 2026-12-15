# Changelog

All notable changes to Lighter are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [1.1.0] - 2026-12-15

### Added

- Select PDF pages, preview them, and choose a format and compression level in one export. For example, extract page 2 and save it as a compressed JPEG.
- Resize images, animated GIFs, and videos with resolution presets. See the output dimensions and the edges a crop will remove before saving.
- Add files from the toolbar or with Ctrl+O (⌘O on macOS). Hover over Save or focus it with Tab to review the export.
- Click a saved filename or the small + beside it to keep editing the copy. You can also reopen a whole batch of results at once.
- Preview a saved GIF in motion, including portrait crops from video. Reduced motion keeps the first frame still.

### Fixed

- Saving a new version beside the original keeps earlier exports, including when switching formats. Repeated names receive a number.
- The desktop distinguishes pending edits from completed results and shows the actual saved format, size, and dimensions when available.
- Stopped and paused visual files retain their preview. The comparison keeps the proportions of cropped results.
- Maximizing or resizing during a panel transition cancels pending window size changes.
- The web server reports oversized uploads more reliably on Windows. The next upload starts on a fresh connection.

## [1.0.2] - 2026-12-14

### Fixed

- **Linux Startup Hang on Wayland**: Fixed an issue where Lighter could fail to open or hang on startup on Linux Wayland desktops (such as CachyOS, Arch, KDE Plasma, and Hyprland).
- **Linux Graphics Detection**: Improved startup graphics detection and fallback on Linux so the window opens immediately without stalling, and automatically rechecks graphics support after updating.

## [1.0.1] - 2026-12-14

### Fixed

- **Windows Titlebar Controls While Running**: Preserved full toolbar state (run state, selection, and tile grouping) across the Windows `WM_NCHITTEST` non-client hook and event-loop updates so **Stop**, **Start**, **Remove selected**, and **Group by type** remain clickable while batches are running or files are selected.
- **Tile Grouping & File Removal**: Preserved active tile grouping, group summaries, and tile previews across single-file removal and renumbering, added group-chip click-to-deselect, clipped grouped tiles cleanly below the group bar, and tightened inter-group dividers.

### Changed

- **Context Menu Mode Default (`App` / `Background`)**: Renamed the shell click mode setting from `Slab` / `Instant` to `App` / `Background` and made `App` (opening the Lighter window with selected files) the default (`"slab"` and `"instant"` remain accepted config and CLI aliases).
- **Direct Release Download Links**: Replaced inline code filenames with direct installer, package, and archive download links in the GitHub Release table.

## [1.0.0] - 2026-12-14

### Added

- **Native GPU Desktop App (`lighter-app`)**: Frameless dark matte-graphite slab built in Rust with `winit`, `wgpu` (DX12, Metal, Vulkan, GLES), custom WGSL shaders, and an automatic CPU raster fallback (`LIGHTER_RENDERER=cpu`). Handles single files, proportional category groups with click-to-select-group headers, `Shift+Click` multi-selection with mixed-value editing, pending edit indicators, manual or automatic start, stop and restart workflow, and 1,000,000+ item micro-mosaics with `Space`-hold Before/After split loupe and SSIMULACRA2 scoring.
- **136 Built-in Input Formats Across 5 Categories (Never Larger Than Original)**:
  - **Images (19)**: PNG/APNG (`oxipng`, `libimagequant`), JPEG (`mozjpeg`), WebP, AVIF (`ravif`/`rav1d`), JPEG XL (`libjxl`), GIF, HEIC/HEIF, TIFF, BMP, and SVG/SVGZ (`usvg`/`resvg`). Includes resize/crop (`Percent`, `Fit`, `Crop`, `Smaller only`), raster/vector format conversion, images-to-PDF conversion, and animated GIF timeline trimming.
  - **Documents (26)**: PDF stream recompression (`qpdf`, Flate/Brotli), embedded image optimization, Office Open XML (DOCX, PPTX, XLSX), OpenDocument (ODT, ODS, ODP, ODG), EPUB, and reflowable text/page-break conversion between PDF, DOCX, ODT, and UTF-8 TXT without signing restrictions. Desktop PDF page tools for Extract, Split, multi-file Combine, and PDF-to-PNG/JPEG rendering.
  - **Video (10)**: H.265-first video compression (MP4, MOV, MKV, WebM AV1, AVI H.264) plus video-to-MP4, video-to-animated-GIF, and audio track extraction (MP3, WAV, FLAC) or mute via sandboxed FFmpeg, with interactive timeline trim.
  - **Audio (20)**: MP3, AAC (M4A), Opus, FLAC, WAV, Ogg, and AIFF conversion and compression with bitrate tuning and timeline trimming.
  - **Archives, Data & Fonts (61)**: ZIP/JAR/APK/CBZ recompression, TAR/GZ/XZ/Zstd (`.tar.zst`), JSON/JSONL/GeoJSON/HAR, XML/XLIFF/KML, WOFF/WOFF2/TTF/OTF font optimization and desktop unwrapping, and WebAssembly (`wasm`).
- **Flexible Output & Naming**: Configurable output folder, filename template defaulting to `{name}.lighter` (for example `photo.lighter.png`), and customizable original modified/created timestamp preservation, alongside Trash/Recycle Bin overwrite protection with instant `Ctrl+Z` undo.
- **Command Line (`lighter`)**: Batch path and folder compression, `--max-size` targets (fixed byte sizes or `1%` to `100%`), `--stdin` streaming, `--json` NDJSON output, `watch`, `serve`, `undo` (trash-backed), `config`, `completions` (`powershell`, `bash`, `zsh`, `fish`), `shell`, and `update`.
- **Embedded Local Web UI & API (`lighter serve`)**: Zero-dependency Axum HTTP + WebSocket server serving an offline WebGPU/Canvas 2D mirror of the desktop slab with `POST /api/v1/compress`, batch sessions, optional `--auth-token`, and systemd unit files on Linux.
- **OS File-Manager Integration ("Make Lighter")**:
  - Windows 11/10 Explorer COM shell extension (`lighter_shell_ext.dll`) with in-app install/uninstall controls, customizable per-type Explorer quick actions (including direct video-to-GIF or format conversion presets), sparse MSIX top-level registration, and classic submenu fallback.
  - macOS Finder Quick Action / Services and Dock drag-and-drop.
  - Linux native GNOME Files extension (`libnautilus-lighter.so` for Nautilus 3.x and 43+) plus Dolphin, Nemo, Thunar, PCManFM-Qt, and elementary Files entries.
- **WebAssembly Codec Plugins**: WASI 0.2 (`wasm32-wasip2`) plugin host powered by Wasmtime with compiled-code disk caching, memory caps, fuel limits, and wall-clock timeouts (`plugins/wit/lighter-plugin.wit`).
- **Sandboxed Execution & Packaging**: Separate `lighter-worker` (permissive) and `lighter-worker-gpl` (GPL-3.0-or-later `libimagequant`) processes confined with Windows Job Objects / Low-IL restricted tokens and Linux Landlock / seccomp-bpf, with CycloneDX SBOMs, `SHA256SUMS`, GitHub artifact attestations, offline bundles, and `--system-codecs` support for distro packaging.

[1.1.0]: https://github.com/416rehman/Lighter/compare/v1.0.2...v1.1.0
[1.0.1]: https://github.com/416rehman/Lighter/compare/v1.0.0...v1.0.1
[1.0.0]: https://github.com/416rehman/Lighter/releases/tag/v1.0.0
