<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/brand/lighter-logo-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="docs/brand/lighter-logo-light.svg" />
  <img src="docs/brand/lighter-logo-light.svg" alt="Lighter" height="64" />
</picture>

<h3>Compress, optimize, convert, resize, crop, trim, split &amp; combine 136 file formats &mdash; 100% locally.</h3>

<p>
  <a href="https://github.com/416rehman/Lighter/actions/workflows/ci.yml"><img src="https://github.com/416rehman/Lighter/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="https://github.com/416rehman/Lighter/releases"><img src="https://img.shields.io/github/v/release/416rehman/Lighter?include_prereleases&amp;display_name=tag" alt="Releases" /></a>
  <a href="LICENSE-APACHE"><img src="https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue" alt="MIT or Apache-2.0 License" /></a>
  <img src="https://img.shields.io/badge/platforms-Linux%20%7C%20macOS%20%7C%20Windows-informational" alt="Platforms: Linux, macOS, Windows" />
  <img src="https://img.shields.io/badge/rust-1.94%2B-orange" alt="Rust 1.94+" />
  <img src="https://img.shields.io/badge/100%25-Offline%20%26%20Private-2ea44f" alt="100% Offline and Private" />
</p>

<p>
  <a href="#screenshots">Screenshots</a> &middot;
  <a href="#what-it-does">What It Does</a> &middot;
  <a href="#how-lighter-compares">Compare</a> &middot;
  <a href="#lightweight--fast-by-measurement">Benchmarks</a> &middot;
  <a href="#install">Install</a> &middot;
  <a href="#cli--local-server">CLI &amp; API</a> &middot;
  <a href="docs/USAGE.md">Manual</a>
</p>

<br />

<img src="docs/screenshots/hero.png" alt="Lighter desktop app compressing 24 files across images, audio, documents and video with live per-file savings" width="900" />

</div>

**Lighter** is a native desktop app, CLI, file-manager extension, and local web server for shrinking, converting, and editing files on your own hardware &mdash; built in Rust with a custom 120 FPS `wgpu` interface and zero Electron, Node.js, telemetry, or cloud uploads.

---

## What It Does

- **Compress &amp; optimize 136 formats** with `Lossless`, `Balanced`, or `Aggressive` intensity, optional `--max-size` targets (`2 MB` or `60%`), PDF `Flate`/`Brotli` streams, and SVG coordinate precision/path simplification.
- **Convert between formats** cleanly: raster images (`WebP`, `AVIF`, `JXL`, `JPEG`, `PNG`, `GIF`), SVG to raster `PNG`/`GIF`, video (`MP4`, `MOV`, `MKV`, `WebM`, `AVI`, silent `GIF`, or extract `MP3`/`WAV`/`FLAC`), audio (`Opus`, `AAC`/`M4A`, `FLAC`, `MP3`, `WAV`), web &amp; desktop fonts (`WOFF2`, `WOFF`, `TTF`/`OTF`), reflowable documents (`PDF`, `DOCX`, `ODT`, `TXT`), and tarballs to `.tar.zst`.
- **Resize &amp; crop** images by percentage, pixel fit box, or center crop (`--images.smaller-only` prevents accidental upscaling).
- **Trim** video, audio, and animated GIF timelines interactively in the desktop app or via `--trim-start` / `--trim-end`.
- **Split, extract &amp; combine PDFs** losslessly (`1, 3-5` page selections, reorder multi-PDF merges, or split one PDF per range/page).
- **Safe defaults &amp; system integration**: writes `.min.ext` beside originals by default or moves replaced originals to the Trash/Recycle Bin with `--overwrite` and instant `lighter undo` / `Ctrl+Z`; strips EXIF/camera metadata while preserving ICC color profiles; integrates into Windows Explorer, macOS Finder Services, and Linux file managers (Nautilus, Dolphin, Nemo, Thunar, PCManFM-Qt, elementary Files); supports `--stdin`, folder watching (`lighter watch`), a built-in web UI/HTTP API (`lighter serve`), visual split loupe inspection with SSIMULACRA2 scoring (`Space`), and sandboxed WASI 0.2 plugins.

<details>
<summary><strong>All 136 built-in input formats (5 groups)</strong></summary>

| Group | Count | Built-in extensions |
| --- | ---: | --- |
| **Images** | 19 | `png`, `apng`, `jpg`, `jpeg`, `jpe`, `jfif`, `webp`, `avif`, `jxl`, `gif`, `tif`, `tiff`, `heic`, `heif`, `hif`, `bmp`, `dib`, `svg`, `svgz` |
| **Documents** | 26 | `txt`, `pdf`, `docx`, `docm`, `dotx`, `dotm`, `pptx`, `pptm`, `potx`, `potm`, `ppsx`, `ppsm`, `xlsx`, `xlsm`, `xltx`, `xltm`, `xlsb`, `odt`, `ott`, `ods`, `ots`, `odp`, `otp`, `odg`, `otg`, `epub` |
| **Video** | 10 | `mp4`, `m4v`, `3gp`, `3g2`, `mov`, `qt`, `mkv`, `mk3d`, `webm`, `avi` |
| **Audio** | 20 | `wav`, `wave`, `bwf`, `rf64`, `aiff`, `aif`, `aifc`, `flac`, `mp3`, `mp2`, `mpa`, `aac`, `adts`, `m4a`, `m4b`, `m4r`, `ogg`, `oga`, `spx`, `opus` |
| **Misc** | 61 | Archives: `zip`, `jar`, `war`, `ear`, `aar`, `xpi`, `whl`, `nupkg`, `vsix`, `cbz`, `kmz`, `apk`, `ipa`, `appx`, `msix`, `gz`, `gzip`, `tar`, `tgz`, `txz`, `tzst`, `xz`, `zst`<br>JSON &amp; 3D: `json`, `geojson`, `topojson`, `webmanifest`, `map`, `jsonl`, `ndjson`, `jsonld`, `har`, `gltf`<br>XML &amp; projects: `xml`, `rss`, `atom`, `kml`, `gpx`, `plist`, `xsd`, `xsl`, `xslt`, `wsdl`, `resx`, `xaml`, `dae`, `x3d`, `musicxml`, `xlf`, `xliff`, `csproj`, `vbproj`, `vcxproj`, `props`, `targets`, `nuspec`<br>Fonts &amp; Wasm: `ttf`, `otf`, `woff`, `woff2`, `wasm` |

</details>

---

## Screenshots

<table>
  <tr>
    <td width="50%">
      <img src="docs/screenshots/override.png" alt="Per-file compartment override and live savings" />
      <p align="center"><strong>Per-file &amp; group overrides</strong> &mdash; tune max size, metadata, DPI, or format per file or session.</p>
    </td>
    <td width="50%">
      <img src="docs/screenshots/convert.png" alt="Image format conversion with instant savings percentage" />
      <p align="center"><strong>Format conversion &amp; resize</strong> &mdash; switch between WebP, AVIF, JXL, JPEG, and PNG in one click.</p>
    </td>
  </tr>
  <tr>
    <td width="50%">
      <img src="docs/screenshots/trim.png" alt="Video and GIF trim timeline inside Lighter" />
      <p align="center"><strong>Interactive trim timeline</strong> &mdash; visually trim video, audio, and animated GIF clips.</p>
    </td>
    <td width="50%">
      <img src="docs/screenshots/pdf-pages.png" alt="PDF page extract, split, and combine workspace" />
      <p align="center"><strong>PDF page tools</strong> &mdash; extract, split ranges, reorder, and combine PDFs losslessly.</p>
    </td>
  </tr>
</table>

---

## How Lighter Compares

| Capability | **Lighter** | Single-purpose image tools<br><sub>ImageOptim, Curtail</sub> | Video &amp; PDF tools<br><sub>HandBrake, LosslessCut, Stirling-PDF</sub> | Cloud compressors<br><sub>TinyPNG, CloudConvert</sub> |
| --- | :---: | :---: | :---: | :---: |
| **Images, Docs, Video, Audio &amp; Misc (136 formats)** | Yes | Images only | Media or PDF only | Varies by service |
| **Convert + Resize/Crop + Trim + PDF Pages** | Yes | Basic / partial | Separate apps | Upload required |
| **100% offline &amp; private (zero uploads)** | Yes | Yes | Mostly local (web containers for some) | No |
| **Native GPU UI + CLI + Context Menu + HTTP API** | Yes | Desktop UI (limited CLI/server) | Desktop UI or web service | Web / API |
| **Trash undo + metadata strip + WASI plugins** | Yes | Trash/metadata only | Manual | Limited / none |

---

## Lightweight &amp; Fast, By Measurement

<img src="docs/screenshots/mosaic.png" alt="Lighter GPU mosaic rendering 1,000,000 files at 120 FPS" width="900" />

All numbers below come directly from recorded Linux and Windows measurements on this repository:

| Metric | Measured result |
| --- | --- |
| **CLI binary size (`lighter.exe`)** | **14.0 MB** (`13,985,792` bytes, zero Electron or runtime bloat) |
| **Desktop app memory footprint** | **28.9 MiB** idle RSS &middot; **32.5 MiB** active small batch (Linux CPU renderer) |
| **1,000,000-file directory walk** | **1.15M files/s** at **57.9 B/file** |
| **1,000,000 real PNG/JPEG queue** | **6.35 s** total (**157,528 entries/s**) at **77.9 MiB** peak RSS |
| **UI architecture** | Native Rust + custom `wgpu` renderer targeting 120 FPS |

**Why are offline installers ~145&ndash;186 MB while the app itself is tiny?**  
Offline release bundles prioritize zero-setup reliability: they ship self-contained static `ffmpeg` + `ffprobe` (`335.65 MB` uncompressed across both executables), `qpdf`, bundled fonts, and isolated worker processes (`lighter-worker` and GPL-isolated `lighter-worker-gpl`) so nothing touches your system `PATH` or requires a network download. If you already have `ffmpeg` and `qpdf` installed on Linux, building with `--system-codecs` (or using the Arch [`PKGBUILD`](packaging/arch/PKGBUILD)) drops all bundled tools and links directly to your system codecs.

---

## Install

Prebuilt packages and checksums are published on [GitHub Releases](https://github.com/416rehman/Lighter/releases) ([latest release](https://github.com/416rehman/Lighter/releases/latest)) whenever a release tag is cut. Between releases or on Linux distros using system codecs, you can build straight from source below.

### Linux Quick Install (verifies `SHA256SUMS`)

```sh
curl -fsSL https://raw.githubusercontent.com/416rehman/Lighter/main/scripts/install.sh | sh
```

Optional flags: `--user` installs per-user into `~/.local` without `sudo`; `--appimage` installs the AppImage to `~/.local/bin`; `--version X.Y.Z` pins a specific release.

<details>
<summary><strong>Linux distributions, containers &amp; portable archives</strong></summary>

- **Debian / Ubuntu (`apt`)**: Download `lighter-app_<VERSION>-1_amd64.deb` (or `_arm64.deb`) from [Releases](https://github.com/416rehman/Lighter/releases/latest) and run:
  ```sh
  sudo apt install ./lighter-app_<VERSION>-1_amd64.deb
  ```
  > Use `sudo apt install ./` rather than `dpkg -i` so dependencies resolve automatically. The package is named `lighter-app` because Debian/Ubuntu ship an unrelated `lighter` package; both `lighter` and `lighter-app` binaries are installed cleanly.

- **Arch Linux (`PKGBUILD` / `PKGBUILD-bin`)**: Ready-to-use manifests live in [`packaging/arch/`](packaging/arch/README.md):
  - `lighter-app` ([`packaging/arch/PKGBUILD`](packaging/arch/PKGBUILD)): lightweight source build with `--features system-codecs` against distro `ffmpeg` and `qpdf`.
  - `lighter-app-bin` ([`packaging/arch/PKGBUILD-bin`](packaging/arch/PKGBUILD-bin)): repacks the verified upstream release tarball.

- **Fedora / RHEL / openSUSE (`dnf` / `zypper`)**:
  ```sh
  sudo dnf install ./lighter-app-<VERSION>-1.x86_64.rpm
  # or on openSUSE:
  sudo zypper install ./lighter-app-<VERSION>-1.x86_64.rpm
  ```

- **AppImage &amp; Portable `.tar.xz`**:
  - `chmod +x Lighter-<VERSION>-x86_64.AppImage && ./Lighter-<VERSION>-x86_64.AppImage`
  - Or unpack `lighter-<VERSION>-linux-x86_64.tar.xz` (`aarch64` also provided) and run `./lighter` or `./lighter-app`.

- **OCI Container (`docker` / `podman`)**: Load `lighter-<VERSION>-oci-amd64.tar` or `-arm64.tar` from Releases via `docker load -i`.

</details>

### Windows &amp; macOS

- **Windows (`x64` &amp; `arm64`)**: Download `Lighter-<VERSION>-x64.msi` (includes Explorer right-click **Make Lighter**) or `Lighter-<VERSION>-x64-portable.zip` (`arm64` equivalents also built) from [Releases](https://github.com/416rehman/Lighter/releases/latest).
- **macOS (Apple Silicon &amp; Intel Universal)**: Download `Lighter-<VERSION>-universal.dmg` (drag to Applications; Finder Services menu included) or `lighter-<VERSION>-macos-universal.tar.xz`.

### Build Slim from Source (System FFmpeg &amp; qpdf)

Requires Rust `1.94+`. On Linux with `ffmpeg`, `ffprobe`, and `qpdf` on `PATH`:

```sh
# Build the lightweight CLI (without bundling FFmpeg or qpdf)
cargo build --release -p lighter-cli --no-default-features --features bundled-host,system-codecs

# Or package a slim distribution layout with system codecs:
cargo xtask dist --system-codecs
```

See [docs/INSTALL.md](docs/INSTALL.md) for offline bundles, checksum verification (`gh attestation verify`), upgrades, and removal.

---

## CLI &amp; Local Server

```sh
# Compress files and folders (writes photo.min.jpg beside originals)
lighter photos/ report.pdf clip.mp4

# Losslessly optimize and overwrite originals (originals go to system Trash; undo anytime)
lighter photos/ --intensity lossless --overwrite
lighter undo

# Convert, resize/fit, target a file size, or switch PDF streams to Brotli
lighter banner.png --format webp --images.resize fit --images.resize-width 1920 --images.resize-height 1080
lighter clip.mp4 --video.trim-start 2.5 --video.trim-end 18.0 --max-size 8MB
lighter report.pdf --pdf.streams brotli

# Pipe through stdin/stdout, watch folders, integrate shell menus, or run local HTTP API/Web UI
cat photo.png | lighter --stdin --format avif > photo.avif
lighter watch ~/Downloads
lighter shell install
lighter serve --bind 127.0.0.1:8080
```

Run `lighter --help` for the complete list of per-group flags (`--images.*`, `--docs.*`, `--video.*`, `--audio.*`, `--misc.*`, `--pdf.*`, `--font.*`, `--svg.*`), and read [docs/USAGE.md](docs/USAGE.md) for the full desktop and CLI guide.

---

## Architecture, Privacy &amp; Plugins

- **Process-isolated codecs**: The desktop UI and CLI stay lightweight (`lighter`, `lighter-app`) while heavy C codecs run out-of-process in [`lighter-worker`](crates/lighter-worker) and copyleft `libimagequant` quantization stays isolated inside GPL [`lighter-worker-gpl`](crates/lighter-worker-gpl). See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).
- **WASI 0.2 plugin host**: Extend Lighter with sandboxed WebAssembly components loaded with zero filesystem or network escape. See [plugins/README.md](plugins/README.md).
- **Supply-chain transparency**: Every release asset includes a CycloneDX SBOM (`*.cdx.json`), `SHA256SUMS`, complete third-party license notices, corresponding source tarballs, and GitHub artifact attestations.

## Documentation &amp; Community

- [User Manual](docs/USAGE.md) &mdash; desktop shortcuts, PDF page tools, trimming, pasting, CLI &amp; server reference
- [Installation Guide](docs/INSTALL.md) &mdash; platform packages, checksums, offline bundles, and uninstallation
- [Arch Linux Packaging](packaging/arch/README.md) &mdash; `PKGBUILD` and `PKGBUILD-bin`
- [Contributing](CONTRIBUTING.md) &middot; [Security Policy](SECURITY.md) &middot; [Changelog](CHANGELOG.md) &middot; [Code of Conduct](CODE_OF_CONDUCT.md)
