<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/brand/lighter-logo-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="docs/brand/lighter-logo-light.svg" />
  <img src="docs/brand/lighter-logo-light.svg" alt="Lighter" height="64" />
</picture>

<h3>Compress, convert, resize, trim, split, and combine 136 file types in one click. 100% private and offline.</h3>

<p>
  <a href="https://github.com/416rehman/Lighter/releases/latest"><img src="https://img.shields.io/badge/Download-Latest%20Release-2ea44f?style=for-the-badge" alt="Download Latest Release" /></a>
  <a href="https://github.com/416rehman/Lighter/actions/workflows/ci.yml"><img src="https://github.com/416rehman/Lighter/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="LICENSE-APACHE"><img src="https://img.shields.io/badge/License-MIT%20%2F%20Apache--2.0-blue" alt="License" /></a>
  <img src="https://img.shields.io/badge/Works%20On-Windows%20%7C%20macOS%20%7C%20Linux-informational" alt="Windows, macOS, Linux" />
</p>

<p>
  <a href="#download--install">Download &amp; Install</a> &middot;
  <a href="#one-click-compress">One-Click Compress</a> &middot;
  <a href="#what-you-can-do">What You Can Do</a> &middot;
  <a href="#why-lighter">Why Lighter</a> &middot;
  <a href="#supported-file-types">136 File Types</a>
</p>

<br />

<img src="docs/screenshots/hero.png" alt="Lighter compressing 24 files across photos, audio, documents, and video with live savings" width="900" />

</div>

**Lighter** shrinks photos, videos, PDFs, audio, and documents right on your computer. No accounts, no file size caps, and nothing ever leaves your device.

---

## Download &amp; Install

Download the installer for your system from [Latest Releases](https://github.com/416rehman/Lighter/releases/latest), or install from your package manager:

### Windows

- **Direct download:** [Download Windows Installer (.msi)](https://github.com/416rehman/Lighter/releases/latest) (adds right-click **Make Lighter** to File Explorer) or [Download Portable ZIP](https://github.com/416rehman/Lighter/releases/latest)
- **Winget:**
  ```powershell
  winget install 416rehman.Lighter
  ```
- **Scoop:**
  ```powershell
  scoop install https://raw.githubusercontent.com/416rehman/Lighter/main/packaging/scoop/lighter.json
  ```

### macOS

- **Direct download:** [Download for Mac (.dmg)](https://github.com/416rehman/Lighter/releases/latest) (works on Apple Silicon &amp; Intel; adds **Finder &rarr; Services &rarr; Make Lighter**)
- **Homebrew:**
  ```sh
  brew install --cask 416rehman/tap/lighter
  ```

### Linux

- **One-line install** (configures automatic APT/DNF updates on Debian, Ubuntu, Fedora, and openSUSE, or installs the right package for your distro):
  ```sh
  curl -fsSL https://raw.githubusercontent.com/416rehman/Lighter/main/scripts/install.sh | sh
  ```
- **Direct packages:** Download [Debian / Ubuntu (`.deb`)](https://github.com/416rehman/Lighter/releases/latest), [Fedora / openSUSE (`.rpm`)](https://github.com/416rehman/Lighter/releases/latest), or [Universal `.AppImage`](https://github.com/416rehman/Lighter/releases/latest)
- **Arch Linux (AUR):**
  ```sh
  yay -S lighter-app        # slim build using system ffmpeg + qpdf
  # or
  yay -S lighter-app-bin    # standalone prebuilt package
  ```

<details>
<summary><strong>Manual APT / DNF setup commands</strong></summary>

```sh
# Debian / Ubuntu (signed APT repo for automatic apt upgrade)
curl -fsSL https://blog.ahmadz.ai/Lighter/apt/lighter.gpg | sudo tee /usr/share/keyrings/lighter.gpg >/dev/null
echo "deb [arch=amd64,arm64 signed-by=/usr/share/keyrings/lighter.gpg] https://blog.ahmadz.ai/Lighter/apt stable main" | sudo tee /etc/apt/sources.list.d/lighter.list >/dev/null
sudo apt update && sudo apt install -y lighter-app

# Fedora / RHEL (signed DNF repo)
sudo dnf config-manager addrepo --from-repofile=https://blog.ahmadz.ai/Lighter/rpm/lighter-app.repo
sudo dnf install -y lighter-app
```

</details>

Need offline bundles, uninstall steps, or ARM64 details? See the [full installation guide](docs/INSTALL.md).

---

## One-Click Compress

- **Right-click anywhere:** Select any file or folder in File Explorer (Windows), Finder Services (macOS), or your Linux file manager (Nautilus, Dolphin, Nemo, Thunar) and choose **Make Lighter**.
- **Or drag, browse, and paste:** Drop folders or paste copied screenshots straight into Lighter.
- **Originals stay safe:** Lighter saves a smaller copy right next to your file by default, or sends replaced originals to your Trash/Recycle Bin with instant Undo (`Ctrl+Z`).

<br />

<img src="docs/screenshots/compress.png" alt="Lighter showing 71% size savings with one-click Open result, folder reveal, and quality controls" width="900" />

---

## What You Can Do

<table>
  <tr>
    <td width="50%">
      <img src="docs/screenshots/convert.png" alt="Convert images cleanly between WebP, AVIF, JXL, JPEG, and PNG" />
      <p align="center"><strong>Convert formats</strong><br />Switch photos between JPEG, PNG, WebP, AVIF, and JXL, extract MP3/WAV audio from videos, or turn clips into silent GIFs.</p>
    </td>
    <td width="50%">
      <img src="docs/screenshots/resize.png" alt="Resize and crop images by percentage or exact dimensions" />
      <p align="center"><strong>Resize &amp; crop</strong><br />Shrink oversized photos by percentage, fit inside exact dimensions, or center-crop without stretching.</p>
    </td>
  </tr>
  <tr>
    <td width="50%">
      <img src="docs/screenshots/trim.png" alt="Trim videos and animated GIFs with an interactive timeline" />
      <p align="center"><strong>Trim video, audio &amp; GIFs</strong><br />Drag the timeline handles to snip the exact moment you need before saving.</p>
    </td>
    <td width="50%">
      <img src="docs/screenshots/pdf-pages.png" alt="Extract, split, reorder, and combine PDF pages locally" />
      <p align="center"><strong>Split, extract &amp; combine PDFs</strong><br />Pull out specific pages, split ranges, or merge multiple PDFs cleanly without uploading sensitive files.</p>
    </td>
  </tr>
</table>

---

## Why Lighter?

| Feature | Lighter | Online compressors | Single-purpose tools |
| --- | :---: | :---: | :---: |
| **100% offline &amp; private** | **Yes** | No (uploads required) | Usually |
| **Photos, PDFs, Office docs, video &amp; audio in one app** | **Yes** | Rare | No (need 3 to 4 apps) |
| **Right-click integration in File Explorer / Finder / Linux** | **Yes** | No | Rare |
| **Trim, resize, crop, convert &amp; edit PDF pages** | **Yes** | Limited / paid | Separate apps |
| **No file size limits, watermarks, or subscriptions** | **Yes** | Paid tiers | Usually |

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
