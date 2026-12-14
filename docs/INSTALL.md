# Installing Lighter

Lighter ships self-contained release packages for **Windows (x64 & ARM64)**, **macOS (Universal: Apple Silicon & Intel)**, **Linux (x86_64 & ARM64)**, and **OCI containers**, plus a slim `--system-codecs` build path for Linux distributions. Use packages from the same GitHub Release. Each standard desktop package bundles the CLI, sandboxed workers, fonts, FFmpeg, `ffprobe`, and `qpdf` so you can install and run completely offline. To transfer several installers together, use the offline ZIP for Windows or macOS, or the offline TAR for your Linux architecture, and read the included `INSTALL-OFFLINE.txt`.

## Check the download

Compare the digest against the entry for the exact filename in the release's `SHA256SUMS`. Use an independently trusted copy of the checksums when transferring files by removable media.

| System | Manual command |
| --- | --- |
| Windows PowerShell | `Get-FileHash .\Lighter-1.0.0-x64.msi -Algorithm SHA256` |
| macOS | `shasum -a 256 Lighter-1.0.0-universal.dmg` |
| Linux | `sha256sum lighter-1.0.0-linux-x86_64.tar.xz` |

The examples use version 1.0.0. Substitute your downloaded version. A matching digest detects a changed file. To verify the release files against their GitHub attestations, use the [provenance instructions](RELEASING.md#verification) for public releases. If the digest differs, stop and obtain a fresh copy.

## Windows

Use Windows 10 version 1809 or later. Find **System type** in **Settings → System → About**. Choose x64 on an Intel or AMD PC. Native Explorer integration on an ARM PC requires a separate ARM64 build.

* Install via Winget or Scoop:
  ```powershell
  winget install 416rehman.Lighter
  # or portable via Scoop:
  scoop install https://raw.githubusercontent.com/416rehman/Lighter/main/packaging/scoop/lighter.json
  ```
* Or open the MSI from [GitHub Releases](https://github.com/416rehman/Lighter/releases/latest) to install for your account. For all users see [managed deployment](ENTERPRISE.md). Start Lighter from the Start menu. Open a new terminal to pick up the PATH change.
* To run without installing, extract the **entire** portable ZIP to a permanent folder and launch `lighter-app.exe`. The portable copy leaves Explorer unchanged. Choose the MSI for Explorer integration.
* After installation, choose **Make Lighter** on supported files or folders. Windows 11 can show the entry in the main menu. Registration signs the included shell package locally. If policy prevents registration, check **Show more options**. Run `lighter shell status` to see which integration is available.
* The installer has no commercial publisher signature. SmartScreen may show a warning. Review the file and its provenance before deciding whether to proceed. Smart App Control and organization policy may block the executable or its workers entirely. Leave protections in place and consult your administrator if blocked.

To upgrade, close Lighter and install the newer MSI in the same scope. Remove it in **Settings → Apps**. To remove a portable copy, close Lighter and delete the extracted folder.

## macOS

The universal DMG (or `brew install --cask 416rehman/tap/lighter`) is for Intel and Apple silicon on macOS 12 or later. Download from [GitHub Releases](https://github.com/416rehman/Lighter/releases/latest), open the DMG, and drag Lighter to Applications, or to your own `~/Applications` folder. Eject the image and launch the installed copy. Lighter is ad-hoc signed and has no Apple notarization. If macOS cannot verify it, review the provenance, then use **System Settings → Privacy & Security → Open Anyway** if appropriate for your computer.

Drop files on the Dock icon or use **Finder → Services → Make Lighter**. Use the app menu's **Install Command Line Tool…** for terminal access. Alternatively unpack `lighter-1.0.0-macos-universal.tar.xz` with `tar -xf` and run `./lighter` in the extracted folder. Keep `lighter-app` beside it for SVG and WebAssembly processing, even on a headless machine.

To upgrade, quit and replace the app or extract the new tarball to a new folder. For a bundle installation use the bundled removal script in `Contents/Resources`. For a tarball run `./lighter shell uninstall` before deleting the folder and any symlink you created.

## Linux

### Quick install (configures APT/DNF repo or installs verified release asset)

```sh
curl -fsSL https://raw.githubusercontent.com/416rehman/Lighter/main/scripts/install.sh | sh
```

When the signed APT, RPM, or Arch Pacman repository on GitHub Pages is active, the script configures it automatically so future updates come through `sudo apt upgrade`, `sudo dnf upgrade`, or `sudo pacman -Syu`. Otherwise it downloads and verifies the package from [GitHub Releases](https://github.com/416rehman/Lighter/releases/latest). Pass `--user` for a rootless home installation under `~/.local/lib/lighter`, or `--appimage` to install the AppImage into `~/.local/bin`.

### Signed APT / DNF repositories & native packages (Debian, Ubuntu, Fedora, RHEL, openSUSE)

The native packages target glibc 2.28 or later on `x86_64` and `aarch64`. Check with `uname -m` and `getconf GNU_LIBC_VERSION`. Use `amd64` for Debian/Ubuntu on x86_64 and `arm64` on aarch64.

> [!NOTE]
> The package is named **`lighter-app`** (rather than `lighter`) because Debian and Ubuntu repositories already ship an unrelated `lighter` package that installs `/usr/bin/lighter`. Both binaries (`lighter` and `lighter-app`) are included in `lighter-app`.

```sh
# Debian / Ubuntu (signed APT repository, enables apt upgrade)
curl -fsSL https://blog.ahmadz.ai/Lighter/apt/lighter.gpg | sudo tee /usr/share/keyrings/lighter.gpg >/dev/null
echo "deb [arch=amd64,arm64 signed-by=/usr/share/keyrings/lighter.gpg] https://blog.ahmadz.ai/Lighter/apt stable main" | sudo tee /etc/apt/sources.list.d/lighter.list >/dev/null
sudo apt update && sudo apt install -y lighter-app

# Or install a downloaded .deb / .rpm directly from GitHub Releases
sudo apt install ./lighter-app_1.0.0-1_amd64.deb

# Fedora / RHEL / AlmaLinux / Rocky
sudo dnf config-manager addrepo --from-repofile=https://blog.ahmadz.ai/Lighter/rpm/lighter-app.repo
sudo dnf install -y lighter-app
# or local .rpm:
sudo dnf install --disablerepo='*' --setopt=install_weak_deps=False ./lighter-app-1.0.0-1.x86_64.rpm

# openSUSE
sudo zypper --no-refresh install --allow-unsigned-rpm ./lighter-app-1.0.0-1.x86_64.rpm
```

### Arch Linux (signed Pacman repo or slim `system-codecs` build)

Install via the signed GitHub Pages Pacman repository (automated on release), or build locally from [`packaging/arch/`](../packaging/arch/README.md):

```sh
# Signed Pacman repository (precompiled package, updates with pacman -Syu)
curl -fsSL https://blog.ahmadz.ai/Lighter/arch/lighter.gpg | sudo pacman-key --add -
sudo pacman-key --lsign-key "$(curl -fsSL https://blog.ahmadz.ai/Lighter/arch/key-fingerprint.txt)"
printf '\n[lighter]\nSigLevel = Required DatabaseRequired\nServer = https://blog.ahmadz.ai/Lighter/arch/$arch\n' | sudo tee -a /etc/pacman.conf >/dev/null
sudo pacman -Sy lighter-app
```

- **`PKGBUILD` (`lighter-app`, slim)**: Builds from source with `--features system-codecs`, using your system `ffmpeg` and `qpdf` packages instead of bundling a 336 MB FFmpeg copy.
- **`PKGBUILD-bin` (`lighter-app-bin`, self-contained)**: Repackages the prebuilt offline tarball.

```sh
cd packaging/arch
makepkg -si                      # slim source build (uses system ffmpeg + qpdf)
# or: makepkg -p PKGBUILD-bin -si
```

### Portable AppImage, tarball, and OCI container

For a per-user installation extract the tarball in a permanent folder and run `./lighter shell install` from that folder. To run the AppImage use the following manual commands. Without FUSE, add `--appimage-extract-and-run` before the first argument.

```sh
chmod +x Lighter-1.0.0-x86_64.AppImage
./Lighter-1.0.0-x86_64.AppImage
./Lighter-1.0.0-x86_64.AppImage lighter --help
```

Nautilus, Dolphin, Nemo and Thunar expose **Make Lighter** through their actions or scripts menus. A per-user installation uses Nautilus Scripts. If your existing file manager has cached its menus, reopen it when convenient. For problems, run `lighter shell status` and `lighter shell install` in your desktop session.

Upgrade by installing the newer package or replacing the standalone folder. Remove user integrations with `lighter shell uninstall` first. Remove system packages with `sudo apt remove lighter-app` (or `sudo apt purge lighter-app`), `sudo dnf remove lighter-app`, `sudo zypper remove lighter-app`, or `sudo pacman -R lighter-app`. Delete a standalone copy after removing any symlinks.

For an existing Docker or Podman host, use `docker load -i lighter-1.0.0-oci-amd64.tar` or its arm64 equivalent. Use the image name printed by the load command. The image includes the CLI and server. A container runtime is needed only for this distribution.

## Keyboard and troubleshooting

Use Ctrl on Windows and Linux, Command on macOS.

| Task | Shortcut |
| --- | --- |
| Pick files, paste files or an image | Ctrl+O, Ctrl+V |
| Open defaults or search the batch | Ctrl+, or Ctrl+K / Ctrl+F |
| Move focus and select | Tab, Shift+Tab, arrow keys, Enter |
| Compare a visual result | Hold Space |
| Close the compartment | Escape |
| Undo | Ctrl+Z |
| Change text size or reset | Ctrl+Plus, Ctrl+Minus, Ctrl+0 |

Run `lighter config path` to locate your settings. Personal settings and completed outputs survive uninstall. `lighter config reset --all` resets the defaults. For a graphics problem, run `lighter-app --self-test`. To force the CPU renderer, set `LIGHTER_RENDERER=cpu` for the process. Hardware video encoding and window rendering are separate settings.

A developer who needs only a local CLI build can use `cargo install --path crates/lighter-cli --locked` (or add `--features system-codecs` to resolve `ffmpeg`, `ffprobe`, and `qpdf` from `PATH`), or `cargo install --git <repository-url> --tag <release-tag> --locked lighter-cli` against a published tag. Those commands build the CLI alone.

For a slim Linux distribution tree without bundled FFmpeg/qpdf (relying on system `ffmpeg`, `ffprobe`, and `qpdf`), run:

```sh
cargo xtask dist --locked --system-codecs
```

For a complete offline installation including the sandbox workers and bundled tools use [the distribution build](RELEASING.md).
