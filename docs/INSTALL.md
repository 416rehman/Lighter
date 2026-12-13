# Installing Lighter

**Lighter 1.0.0 ships for Windows x64.** Instructions for other architectures and operating systems apply to builds that provide those packages. Use packages from the same GitHub Release. Each desktop package contains the CLI, workers, fonts, FFmpeg, ffprobe and qpdf. You can disconnect before installation. To transfer several installers together, use the offline ZIP for Windows or macOS, or the offline TAR for your Linux architecture. Read the included `INSTALL-OFFLINE.txt`.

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

* Open the MSI to install for your account. For all users see [managed deployment](ENTERPRISE.md). Start Lighter from the Start menu. Open a new terminal to pick up the PATH change.
* To run without installing, extract the **entire** portable ZIP to a permanent folder and launch `lighter-app.exe`. The portable copy leaves Explorer unchanged. Choose the MSI for Explorer integration.
* After installation, choose **Make Lighter** on supported files or folders. Windows 11 can show the entry in the main menu. Registration signs the included shell package locally. If policy prevents registration, check **Show more options**. Run `lighter shell status` to see which integration is available.
* The installer has no commercial publisher signature. SmartScreen may show a warning. Review the file and its provenance before deciding whether to proceed. Smart App Control and organization policy may block the executable or its workers entirely. Leave protections in place and consult your administrator if blocked.

To upgrade, close Lighter and install the newer MSI in the same scope. Remove it in **Settings → Apps**. To remove a portable copy, close Lighter and delete the extracted folder.

## macOS

The universal DMG is for Intel and Apple silicon on macOS 12 or later. Open it and drag Lighter to Applications, or to your own `~/Applications` folder. Eject the image and launch the installed copy. Lighter is ad-hoc signed and has no Apple notarization. If macOS cannot verify it, review the provenance, then use **System Settings → Privacy & Security → Open Anyway** if appropriate for your computer.

Drop files on the Dock icon or use **Finder → Services → Make Lighter**. Use the app menu's **Install Command Line Tool…** for terminal access. Alternatively unpack `lighter-1.0.0-macos-universal.tar.xz` with `tar -xf` and run `./lighter` in the extracted folder. Keep `lighter-app` beside it for SVG and WebAssembly processing, even on a headless machine.

To upgrade, quit and replace the app or extract the new tarball to a new folder. For a bundle installation use the bundled removal script in `Contents/Resources`. For a tarball run `./lighter shell uninstall` before deleting the folder and any symlink you created.

## Linux

The native packages target glibc 2.28 or later on x86_64 and aarch64. Check with `uname -m` and `getconf GNU_LIBC_VERSION`. Use `amd64` for Debian on x86_64 and `arm64` for Debian on aarch64. Run only the command matching your distribution. The system packages are named `lighter-app`.

```sh
sudo dpkg -i ./lighter-app_1.0.0-1_amd64.deb
sudo dnf install --disablerepo='*' --setopt=install_weak_deps=False ./lighter-app-1.0.0-1.x86_64.rpm
sudo zypper --no-refresh install --allow-unsigned-rpm ./lighter-app-1.0.0-1.x86_64.rpm
```

For a per-user installation extract the tarball in a permanent folder and run `./lighter shell install` from that folder. To run the AppImage use the following manual commands. Without FUSE, add `--appimage-extract-and-run` before the first argument.

```sh
chmod +x Lighter-1.0.0-x86_64.AppImage
./Lighter-1.0.0-x86_64.AppImage
./Lighter-1.0.0-x86_64.AppImage lighter --help
```

Nautilus, Dolphin, Nemo and Thunar expose **Make Lighter** through their actions or scripts menus. A per-user installation uses Nautilus Scripts. If your existing file manager has cached its menus, reopen it when convenient. For problems, run `lighter shell status` and `lighter shell install` in your desktop session.

Upgrade by installing the newer package or replacing the standalone folder. Remove user integrations with `lighter shell uninstall` first. Remove system packages with `sudo dpkg -r lighter-app`, `sudo dnf remove lighter-app` or `sudo zypper remove lighter-app`. Delete a standalone copy after removing any symlinks.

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

A developer who needs only a local CLI build can use `cargo install --path crates/lighter-cli --locked`, or `cargo install --git <repository-url> --tag <release-tag> --locked lighter-cli` against a published tag. Those commands build the CLI alone. For a complete offline installation including the sandbox workers and bundled tools use [the distribution build](RELEASING.md).
