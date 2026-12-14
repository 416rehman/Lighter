<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/brand/lighter-logo-light.svg" />
  <source media="(prefers-color-scheme: light)" srcset="docs/brand/lighter-logo-dark.svg" />
  <img src="docs/brand/lighter-logo-dark.svg" alt="Lighter" height="64" />
</picture>

<p><strong>A lightweight app that makes your files smaller in one click. Simple, private, and stays out of your way.</strong></p>

<p>
  <a href="https://github.com/416rehman/Lighter/releases/latest"><img src="https://img.shields.io/badge/Download-Latest%20Release-2ea44f" alt="Download Latest Release" /></a>
  <a href="https://github.com/416rehman/Lighter/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/416rehman/Lighter/ci.yml?label=CI" alt="CI" /></a>
  <a href="LICENSE-APACHE"><img src="https://img.shields.io/badge/License-MIT%20%2F%20Apache--2.0-blue" alt="License" /></a>
  <img src="https://img.shields.io/badge/Platforms-Windows%20%7C%20macOS%20%7C%20Linux-informational" alt="Windows, macOS, Linux" />
</p>

<p>
  <a href="#download--install">Install</a> &middot;
  <a href="#what-you-can-do">What You Can Do</a> &middot;
  <a href="#why-lighter">Why Lighter</a> &middot;
  <a href="#supported-file-types">136 File Types</a>
</p>

<br />

<img src="docs/screenshots/hero.gif" alt="Right-clicking a video in Windows File Explorer to compress it locally in Lighter" width="900" />

</div>

**Lighter** shrinks and converts photos, videos, GIFs, PDFs, audio, and documents on your computer. No accounts, no file size caps, no uploads, and no background clutter.

- **Lightweight &amp; quiet:** Opens fast, skips background services, accounts, and popups, and closes cleanly when you finish.
- **One right-click from anywhere:** Select any file or folder in File Explorer, Finder Services, or your Linux file manager and click **Make Lighter** (or assign your own favorite per-type actions, like converting videos to MP4 or GIF), or drop and paste files into the window.
- **Originals stay safe &amp; flexible:** Saves smaller copies beside your originals or in your chosen folder and filename template, keeps file dates customizable, lets you stop and restart anytime, and moves replaced files to your Trash/Recycle Bin with instant Undo (`Ctrl+Z`).

---

## Download &amp; Install

| System | Direct download | Quick command |
| --- | --- | --- |
| **Windows** | [Download Installer (.msi)](https://github.com/416rehman/Lighter/releases/latest) or [Portable ZIP](https://github.com/416rehman/Lighter/releases/latest) | `scoop install https://raw.githubusercontent.com/416rehman/Lighter/main/packaging/scoop/lighter.json` |
| **macOS** | [Download for Mac (.dmg)](https://github.com/416rehman/Lighter/releases/latest) | `brew install --cask 416rehman/tap/lighter` |
| **Linux** | [Download `.deb`, `.rpm`, or `.AppImage`](https://github.com/416rehman/Lighter/releases/latest) | `curl -fsSL https://raw.githubusercontent.com/416rehman/Lighter/main/scripts/install.sh \| sh` |

The quick Linux command sets up signed APT, DNF, or Arch Pacman updates when available, or downloads and verifies the right package for your distro.

<details>
<summary><strong>More package managers (APT, DNF, Arch Pacman)</strong></summary>

```sh
# Debian / Ubuntu (signed APT repo for automatic apt upgrade)
curl -fsSL https://blog.ahmadz.ai/Lighter/apt/lighter.gpg | sudo tee /usr/share/keyrings/lighter.gpg >/dev/null
echo "deb [arch=amd64,arm64 signed-by=/usr/share/keyrings/lighter.gpg] https://blog.ahmadz.ai/Lighter/apt stable main" | sudo tee /etc/apt/sources.list.d/lighter.list >/dev/null
sudo apt update && sudo apt install -y lighter-app

# Fedora / RHEL (signed DNF repo)
sudo dnf config-manager addrepo --from-repofile=https://blog.ahmadz.ai/Lighter/rpm/lighter-app.repo
sudo dnf install -y lighter-app

# Arch Linux (signed Pacman repo)
curl -fsSL https://blog.ahmadz.ai/Lighter/arch/lighter.gpg | sudo pacman-key --add -
sudo pacman-key --lsign-key "$(curl -fsSL https://blog.ahmadz.ai/Lighter/arch/key-fingerprint.txt)"
printf '\n[lighter]\nSigLevel = Required DatabaseRequired\nServer = https://blog.ahmadz.ai/Lighter/arch/$arch\n' | sudo tee -a /etc/pacman.conf >/dev/null
sudo pacman -Sy lighter-app
```

</details>

Need offline bundles or uninstall steps? See the [full installation guide](docs/INSTALL.md).

---

## What You Can Do

<table>
  <tr>
    <td width="50%">
      <img src="docs/screenshots/optimize.png" alt="Compress and optimize photos, PDFs, videos, and audio locally" />
      <p align="center"><strong>Compress &amp; optimize size</strong><br />Shrink photos, PDFs, videos, audio, and office files with Lossless, Balanced, or Aggressive presets, or target a specific size or percentage without ever bloating originals.</p>
    </td>
    <td width="50%">
      <img src="docs/screenshots/explorer-menu.png" alt="Right-click Make Lighter in Windows File Explorer context menu" />
      <p align="center"><strong>One right-click from anywhere</strong><br />Right-click files or folders in File Explorer, Finder, or Linux, and pick custom per-type quick actions in Settings.</p>
    </td>
  </tr>
  <tr>
    <td width="50%">
      <img src="docs/screenshots/convert.png" alt="Convert images cleanly between formats" />
      <p align="center"><strong>Convert formats</strong><br />Turn videos into <strong>MP4, WebM, MOV, MKV, animated GIF, or MP3/WAV/FLAC audio</strong>, convert photos between <strong>HEIC, PNG, JPEG, WebP, AVIF, JXL, GIF, and SVG</strong>, turn <strong>images to PDF</strong> and <strong>PDF pages to PNG/JPEG</strong>, and convert audio between <strong>MP3, M4A, Opus, FLAC, and WAV</strong>.</p>
    </td>
    <td width="50%">
      <img src="docs/screenshots/resize.png" alt="Resize and crop images cleanly" />
      <p align="center"><strong>Resize &amp; batch control</strong><br />Scale photos cleanly by percent or pixels, multi-select files (<code>Shift+Click</code>) to edit together, stop or re-run jobs, and customize output folders and naming.</p>
    </td>
  </tr>
  <tr>
    <td width="50%">
      <img src="docs/screenshots/trim.png" alt="Trim videos and animated GIFs with an interactive timeline" />
      <p align="center"><strong>Trim clips</strong><br />Snip the exact part of a video, animated GIF, or audio file you want to keep, and export trimmed videos straight to MP4 or animated GIF.</p>
    </td>
    <td width="50%">
      <img src="docs/screenshots/pdf-pages.png" alt="Extract, split, and combine PDF pages locally" />
      <p align="center"><strong>PDF pages &amp; documents</strong><br />Extract, split, or combine any PDF, convert PDF pages to PNG or JPEG, switch between PDF, DOCX, ODT, and TXT, and compress Office files without arbitrary limits.</p>
    </td>
  </tr>
</table>

**Popular conversions**

- **Video:** MKV, MOV, AVI, or WebM to **MP4**, Video to **animated GIF**, Video to **MP3 / WAV / FLAC** audio, or Mute audio track
- **Photos:** **HEIC**, **PNG**, **JPEG**, **WebP**, **AVIF**, **JXL**, **GIF**, **BMP**, **TIFF**, and **SVG** conversions or export to **PDF**
- **PDF &amp; Docs:** **Images to PDF**, **PDF to PNG / JPEG**, Extract / Split / Combine PDF pages, and **PDF / DOCX / ODT / TXT** conversion
- **Audio:** **MP3**, **M4A (AAC)**, **Opus**, **FLAC**, and **WAV** conversion and clip trimming

---

## Self-Hosted Web UI &amp; CLI

Run `lighter serve` to host an offline web interface and HTTP API (`POST /api/v1/compress`, optional `--auth-token`) on your own machine or homelab, or load the AMD64/ARM64 OCI image from [GitHub Releases](https://github.com/416rehman/Lighter/releases/latest). The `lighter` CLI also supports batch folders, `--max-size`, `--stdin`, `--json`, and `watch`.

<div align="center">
  <img src="docs/screenshots/web-ui.png" alt="Lighter local web interface served with lighter serve" width="900" />
</div>

---

## Why Lighter?

| Feature | Lighter | Online compressors | Single-purpose tools |
| --- | :---: | :---: | :---: |
| **100% offline &amp; private** | **Yes** | No (uploads files) | Usually |
| **Lightweight native desktop app** | **Yes** | Web browser only | Varies |
| **Right-click compress anywhere** | **Yes** | No | Rare |
| **Photos, PDFs, Office docs, video &amp; audio** | **Yes** | Limited | Separate apps |
| **No size caps, watermarks, or sign-ups** | **Yes** | Paid tiers | Usually |

---

## Supported File Types

<details>
<summary><strong>136 supported formats across photos, documents, videos, audio, and more</strong></summary>

| Category | Count | Formats |
| --- | ---: | --- |
| **Images** | 19 | `png`, `apng`, `jpg`, `jpeg`, `jpe`, `jfif`, `webp`, `avif`, `jxl`, `gif`, `tif`, `tiff`, `heic`, `heif`, `hif`, `bmp`, `dib`, `svg`, `svgz` |
| **Documents** | 26 | `pdf`, `docx`, `docm`, `dotx`, `dotm`, `pptx`, `pptm`, `potx`, `potm`, `ppsx`, `ppsm`, `xlsx`, `xlsm`, `xltx`, `xltm`, `xlsb`, `odt`, `ott`, `ods`, `ots`, `odp`, `otp`, `odg`, `otg`, `epub`, `txt` |
| **Video** | 10 | `mp4`, `m4v`, `3gp`, `3g2`, `mov`, `qt`, `mkv`, `mk3d`, `webm`, `avi` |
| **Audio** | 20 | `mp3`, `mp2`, `mpa`, `aac`, `adts`, `m4a`, `m4b`, `m4r`, `ogg`, `oga`, `spx`, `opus`, `flac`, `wav`, `wave`, `bwf`, `rf64`, `aiff`, `aif`, `aifc` |
| **Archives, Fonts &amp; More** | 61 | Archives (`zip`, `gz`, `gzip`, `tar`, `tgz`, `txz`, `tzst`, `xz`, `zst`, `jar`, `apk`, `ipa`, `cbz`, `kmz`, `whl`, `xpi`, `vsix`, `nupkg`, `war`, `ear`, `aar`, `appx`, `msix`), Fonts (`ttf`, `otf`, `woff`, `woff2`), Web &amp; Data (`json`, `geojson`, `topojson`, `webmanifest`, `map`, `jsonl`, `ndjson`, `jsonld`, `har`, `gltf`, `xml`, `rss`, `atom`, `kml`, `gpx`, `plist`, `xsd`, `xsl`, `xslt`, `wsdl`, `resx`, `xaml`, `dae`, `x3d`, `musicxml`, `xlf`, `xliff`, `csproj`, `vbproj`, `vcxproj`, `props`, `targets`, `nuspec`, `wasm`) |

</details>

---

[All Releases](https://github.com/416rehman/Lighter/releases) &middot; [User Manual &amp; Shortcuts](docs/USAGE.md) &middot; [Detailed Install Guide](docs/INSTALL.md) &middot; [Contributing](CONTRIBUTING.md) &middot; [Security](SECURITY.md) &middot; [Changelog](CHANGELOG.md)
