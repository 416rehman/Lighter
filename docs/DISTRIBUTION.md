# Lighter distribution plan

Status: binding for Phase 3. Written 2026-12-11; scope cut by the owner on 2026-12-12. Spec §10
is the floor, except where the owner decided otherwise (§2.1). `docs/ARCHITECTURE.md` §11 is a
summary of this file. If the two disagree, this file wins.

Scope, as the owner set it: Lighter is published only as files attached to GitHub Releases,
built by GitHub Actions. There is no store, package manager, hosted repository, container
registry, code-signing certificate or developer program, and no secret to manage. The owner holds
the GitHub repository and nothing else. The earlier requirements still stand: reach every user,
install and run completely offline, and work on machines without a GPU.

Notation:
- `<ver>` is the workspace version from `Cargo.toml`, for example `1.0.0`.
- `<owner>` is the GitHub account that hosts the repository. `Cargo.toml` points to `416rehman/Lighter`.
- **UNVERIFIED** marks anything not confirmed against a primary source on 2026-12-12. The
  implementing workstream must confirm it, or the test named next to it must prove it.

"Completely offline" means every artifact carries all binaries, workers, bundled tools (ffmpeg,
ffprobe, qpdf), fonts and shell integration. Downloading the file from GitHub is the only network
step. Installing it, and running Lighter afterwards, never opens a network connection.

There is one tier. Everything in the §2.3 matrix is built, verified (install, run, integrate,
upgrade, uninstall, leftovers) and attached to every GitHub Release by `release.yml`; a failure
blocks the release. Everything else is not shipped (§2.4).

---

## 1. Reach goal and how each axis is met

The goal: any person who wants Lighter can download it from the release page and install it in
the way their system expects, on any machine they are likely to have. That includes having no
administrator rights, being on a managed fleet, having no GPU, running headless and having no
network. They also need to be able to check what they downloaded.

| Axis | How it is met | Floor or limit |
|---|---|---|
| OS versions, Windows | The MSI launch condition is build 17763 or later: Windows 10 1809, Windows 10 Enterprise LTSC 2019 (extended support ends 2029-01-10 [S13]) and Server 2019/2022/2025. On Windows 11 the top-level "Make Lighter" entry comes from the sparse package, signed on the machine at install time (§4.1.3). Windows 10 and any build where registration fails get the legacy verbs; `lighter shell install` picks the path itself. | Server 2016 (14393) leaves extended support on 2027-01-13, with paid ESU to 2030-01-08 [S14], and is left out (§7). No hosted runner runs 17763 (the list starts at `windows-2022`, build 20348 [S1]), so 17763 is checked by hand (§6.3). Windows 7, 8 and 8.1 are rejected: Rust's tier-1 MSVC targets need Windows 10. S mode, Windows 11 SE and PCs with Smart App Control on are left out (§7). |
| OS versions, macOS | A universal `Lighter.app`. `LSMinimumSystemVersion` is computed by the Mach-O lint (§5.6) as the highest `minos` of any shipped Mach-O; the target is 12.0. macOS 12 to 14 are built for but not tested in CI, because the hosted runners are macOS 15 and 26 [S1]. INSTALL.md labels 12 to 14 "best effort, untested". | macOS 26 is the last release for Intel Macs [S19]. The x86_64 slice stays while Apple ships security updates for macOS 26 (D9). |
| OS versions, Linux | Everything is built in `manylinux_2_28` (AlmaLinux 8) containers. The ELF audit (§5.6) enforces at most `GLIBC_2.28` and `GLIBCXX_3.4.25` and an allowlist of DT_NEEDED. That covers RHEL/Alma/Rocky 8+, Debian 10+, Ubuntu 20.04+, Fedora 29+, Amazon Linux 2023, Arch, openSUSE Leap 16 and Tumbleweed, ChromeOS Crostini, WSL2 distros and SteamOS. | glibc older than 2.28 and musl get the OCI image only (§7). |
| Architectures | Windows x64 and ARM64 (a native ARM64 MSI, because an x64 shell DLL cannot load into ARM64 Explorer; the arm64 MSI carries only ARM64 PEs, including BtbN `winarm64` ffmpeg and qpdf `msvc-arm64`, so it also runs on Windows 10 on ARM, which cannot emulate x64). macOS arm64 and x86_64 in one universal binary. Linux x86_64 and aarch64; the aarch64 ELF LOAD alignment is at least 64 KiB, so it runs on 4K, 16K and 64K page kernels (Asahi, and the Raspberry Pi 5, whose default kernel uses 16K pages [S23]). | x86 32-bit, armv7, riscv64, ppc64le, s390x and loongarch64 are left out (§7). |
| Install methods | Windows: MSI and portable zip. macOS: DMG and CLI tarball. Linux: `.deb`, `.rpm`, AppImage, tarball, and an OCI image as a `docker load` file. Every one is a download from the release page; apt, dnf and zypper install the downloaded `.deb`/`.rpm` (§4.3.7). | No package-manager or store channel exists (§2.4), so nothing updates itself; `lighter update` prints what to download (§3). |
| No-admin users | Windows: the MSI installs per user by default (`%LOCALAPPDATA%\Programs\Lighter`, no UAC [S11]), and the zip needs no install. The installer registers the Explorer menu. Windows can fall back to the classic menu if it rejects the package certificate. The zip leaves Explorer unchanged. macOS: drag the app to `~/Applications`, or use the CLI tarball. Linux: AppImage, or the tarball followed by `lighter shell install`. | A PC with AppLocker's default rules (standard users run programs only from `%ProgramFiles%` and `%WINDIR%`), or with WDAC, blocks per-user installs and the zip from running. |
| Managed machines | Windows: per-machine MSI (`ALLUSERS=1`), a `-machine.mst` transform for GPO, and command lines for Intune (Win32 app) and SCCM in `docs/ENTERPRISE.md`. Files deployed by these tools carry no download mark, so SmartScreen does not prompt. macOS: MDM and Munki-style tools deploy the app from the DMG; ENTERPRISE.md gives the `pkgbuild --component` line for tools that want a package. Linux: configuration management copies the `.deb`/`.rpm` and installs it; ENTERPRISE.md shows how to put them in an internal repository. | Nothing carries a publisher signature, so AppLocker and WDAC need hash rules per release (or path rules, which the default rules already give `%ProgramFiles%`), and macOS privacy (PPPC) profiles cannot name a Team ID (§4.2.5). |
| No GPU | The desktop can rasterize directly on the CPU. Automatic mode falls back when a hardware adapter is unavailable. Set `LIGHTER_RENDERER=cpu` to select it from startup. The CLI needs no graphics device. | A desktop session and its platform libraries are still required to present a window. |
| Headless | The CLI and `lighter serve` have no GUI libraries in DT_NEEDED: winit and wgpu load them with dlopen. The GUI libraries are only `Recommends` in deb and rpm. A hardened systemd unit for `lighter serve` ships disabled (§4.3.1). The OCI image's default command is `serve --bind 0.0.0.0:8080`, which refuses to start without `LIGHTER_AUTH_TOKEN` (ARCHITECTURE §10). | Windows Server Core: the CLI only (UNVERIFIED whether the GUI starts). |
| Locked-down systems | Windows: SmartScreen asks once per downloaded version ("More info", "Run anyway") [S8]. Smart App Control in enforcement mode blocks unsigned code with no per-app override [S9, S10], and enterprise policy can remove "Run anyway" [S8]; those users are left out (§7). The sparse package needs "install trusted apps" (on by default) and falls back to the legacy verbs when policy forbids it. macOS: Gatekeeper blocks the first launch of each downloaded version until the user chooses "Open Anyway" (§4.2.4). Linux SELinux: packages install into `/usr/lib/lighter` (`lib_t`); the system `lighter-serve.service` under enforcing SELinux and the Wasmtime JIT's `execmem` are UNVERIFIED and checked by hand (§6.3). Immutable distros (Fedora Atomic, Bazzite, SteamOS, NixOS): AppImage or the tarball in `$HOME`; on Fedora Atomic also `rpm-ostree install ./lighter-app-*.rpm` (UNVERIFIED with an unsigned package and no network). | |
| Accessibility | The app exposes an AccessKit tree (DESIGN §6). The MSI uses the stock WixUI dialogs (standard Win32 controls) and installs silently from the command line. The DMG's drag step has a keyboard path (select `Lighter.app`, Cmd+C, Cmd+Shift+A, Cmd+V), and "Open Anyway" is a standard System Settings button; INSTALL.md spells both out. Narrator, VoiceOver and Orca are checked by hand (§6.3). | English only; the spec asks for no localization (§7). |
| Developers | `cargo install` from crates.io is impossible: every crate is `publish = false`, and the name `lighter` belongs to an unrelated crate [S32]. Developers build from git or from `lighter-<ver>-src.tar.xz`: `cargo install --locked --git https://github.com/<owner>/lighter --features system-codecs lighter-cli lighter-worker lighter-worker-gpl lighter-ui` (needs a C/C++ compiler, CMake and NASM; ffmpeg, ffprobe and qpdf come from PATH with `system-codecs`). W2, W4 and W9 forward the feature from every binary crate; W11's doc-test runs the command. | Documented only. |
| Air-gapped | Every artifact is self-contained. There is one offline bundle per OS (§5.7), each under the 2 GiB per-file limit [S20]. Gatekeeper's "Open Anyway" and SmartScreen's "Run anyway" need no network. Building from source offline works with the vendored source tarball plus the deps mirror (§5.3). | Checking provenance offline needs `gh` and a trusted-root file fetched beforehand on a connected machine (§5.7). |
| File managers | Windows: Explorer on Windows 11 (sparse `IExplorerCommand`) and Windows 10 (legacy verbs); the legacy verbs also show under "Show more options". macOS: Finder through `NSServices` in the bundle plus the Quick Action that `lighter shell install` writes, and the Dock drop. Linux: Nautilus (native extension, with a Nautilus Scripts fallback without root), Dolphin, Nemo, Thunar (registered per user at login by an XFCE-only autostart entry, §4.3.1), PCManFM-Qt (`file-manager/actions`), elementary Files (contractor), and "Open With" through the desktop file's MimeType. | Caja, COSMIC Files, PCManFM (GTK) and third-party Windows file managers: UNVERIFIED (§7). |
| Trust | Nothing carries a publisher signature (owner decision, §2.1). Integrity: `SHA256SUMS` covers every asset. Provenance: GitHub artifact attestations, free on public repositories only [S29], verifiable online or offline (§5.7). Optional immutable releases lock assets and tags (D2). Every artifact has a CycloneDX SBOM, and the GPL corresponding source ships with every release. Executables are ad-hoc signed on macOS (Apple silicon requires a signature of some kind [S17]) and unsigned on Windows. There is no telemetry and no network at runtime. | SmartScreen and Gatekeeper ask once per downloaded version; Smart App Control and signature-only policies block outright (§6.2, §7). |

---

## 2. Artifacts

The artifact names are binding: `xtask` produces exactly these names (§5.1). Build hosts are
GitHub runner labels [S1].

### 2.1 Deviations from LIGHTER_SPEC.md §10, decided by the owner

On 2026-12-12 the owner limited distribution to GitHub Releases and ruled out every store,
package-manager and developer program. These §10 items are therefore **not done**:

| Spec §10 asks for | Status | What ships instead |
|---|---|---|
| Signed and notarized universal `.dmg` | Not done. No Developer ID, no notarization, no stapling. | An ad-hoc signed universal DMG. Gatekeeper blocks the first launch of each downloaded version until the user chooses "Open Anyway" (§4.2.4). |
| `brew install --cask lighter` | Not done. No tap, no cask. | The DMG. |
| `brew install lighter` | Not done. No formula. | The macOS CLI tarball and the Linux tarball. |
| Signed `.msi` | Not done. The MSI and every PE in it are unsigned. | An unsigned MSI. SmartScreen shows "Windows protected your PC" once per downloaded version; Smart App Control blocks it (§4.1.4). |
| `winget install lighter` | Not done. No manifest is submitted. | The MSI. |
| `scoop install lighter` | Not done. No bucket. | The portable zip. |
| Flatpak (Flathub) | Not done. No Flathub submission and no Flatpak of any kind (§2.4). | AppImage and tarball. |
| AUR `lighter-bin` | Not done. No AUR package. | AppImage and tarball. |
| Release CI emitting signed binaries | Not done. No Authenticode, no Developer ID, no OpenPGP signature. | SHA-256 checksums, CycloneDX SBOMs and GitHub artifact attestations (§5.7). |

`.deb` (APT) and `.rpm` (DNF) ship as files that apt and dnf install locally; there is no hosted
APT or DNF repository, so neither updates Lighter by itself.

### 2.2 Other departures from §10, for technical reasons

| Spec §10 says | This plan | Why |
|---|---|---|
| `.msi`/`.exe` (WiX/NSIS) | An MSI only. No Burn `.exe`, no NSIS. | The spec allows either. Lighter has no prerequisites (static CRT, no .NET or VC++ redistributable), so a bootstrapper would add a second UI and a second elevation path and nothing else. |
| AUR `lighter-bin`, `.deb`/`.rpm` named `lighter` | Package name `lighter-app`, with `Conflicts: lighter` | Debian 11 to 14 and sid, Ubuntu 22.04 to 27.04, Kali, Raspbian and others ship an unrelated `lighter` 1.1.x [S4]. |
| Sparse MSIX "registered automatically during .msi installation" | Yes: a deferred custom action runs `lighter shell install`, which signs the package on the machine first (§4.1.3). | |
| Clean uninstall without an Explorer restart | Yes. The sparse package and its local certificate are removed before the files. | If the Windows 10 legacy menu still has the DLL loaded in `explorer.exe`, Windows Installer deletes it at the next reboot instead of restarting Explorer (§4.1.1). |
| SHA-256, CycloneDX | Yes, plus GitHub artifact attestations on a public repository. | |
| `--features system-codecs` for distro maintainers | Kept. W2, W4 and W9 forward it from every binary crate; today only `lighter-core` declares it. | |

### 2.3 Matrix

Common to every row: the artifact is complete (it installs and runs with no network), has a
`<artifact>.cdx.json` SBOM, is listed in `SHA256SUMS`, and is covered by the release attestation
on a public repository.

| # | Artifact | Targets | File name | Build host | Min OS | Install without admin | Notes |
|---|---|---|---|---|---|---|---|
| WIN1 | MSI (dual scope) | x64, arm64 | `Lighter-<ver>-x64.msi`, `Lighter-<ver>-arm64.msi` | built on `windows-2025` (x64) and `windows-11-arm` (arm64), both packaged on `windows-2025` | Windows 10 1809 / Server 2019 | Yes (default) | Per machine with `ALLUSERS=1` or the transform. |
| WIN2 | Machine transform | x64, arm64 | `Lighter-<ver>-<arch>-machine.mst` | `windows-2025` | as WIN1 | n/a | Sets `ALLUSERS=1` and `LIGHTER_CHANNEL=gpo` for GPO. |
| WIN3 | Portable zip | x64, arm64 | `Lighter-<ver>-<arch>-portable.zip` | as WIN1 | as WIN1 | Yes | Unzip anywhere and open `lighter-app.exe`. Explorer integration requires the MSI. |
| M1 | DMG | universal | `Lighter-<ver>-universal.dmg` | `macos-15` | macOS 12.0 (lint-derived) | Yes (`~/Applications`) | Ad-hoc signed app. |
| M2 | CLI tarball | universal | `lighter-<ver>-macos-universal.tar.xz` | `macos-15` | 12.0 | Yes | CLI, codec host, workers and tools. |
| L1 | Tarball | x86_64, aarch64 | `lighter-<ver>-linux-x86_64.tar.xz`, `lighter-<ver>-linux-aarch64.tar.xz` | `ubuntu-24.04` / `ubuntu-24.04-arm`, container `quay.io/pypa/manylinux_2_28_{x86_64,aarch64}` | glibc 2.28 | Yes | `lighter shell install` for per-user integration. |
| L2 | `.deb` | amd64, arm64 | `lighter-app_<ver>-1_amd64.deb`, `lighter-app_<ver>-1_arm64.deb` | as L1 | Debian 10, Ubuntu 20.04 | No | `Depends` is only libc6 and libgcc-s1. |
| L3 | `.rpm` | x86_64, aarch64 | `lighter-app-<ver>-1.x86_64.rpm`, `lighter-app-<ver>-1.aarch64.rpm` | as L1 (rpmbuild in AlmaLinux 8) | RHEL 8, Fedora, Amazon Linux 2023, openSUSE | No | Unsigned; install commands in §4.3.7. |
| L4 | AppImage | x86_64, aarch64 | `Lighter-<ver>-x86_64.AppImage`, `Lighter-<ver>-aarch64.AppImage` | as L1 | glibc 2.28 | Yes | The static type2 runtime needs no libfuse2 [S21]; without FUSE, `--appimage-extract-and-run`. |
| L5 | OCI image (docker-archive) | linux/amd64, linux/arm64 | `lighter-<ver>-oci-amd64.tar`, `lighter-<ver>-oci-arm64.tar` | `ubuntu-24.04` (native) | any OCI runtime | Rootless Docker/Podman | `docker load -i`; image `localhost/lighter:<ver>`. CLI and `lighter serve` only. |
| X1 | Offline bundles | per OS | `lighter-<ver>-offline-windows.zip`, `lighter-<ver>-offline-macos.zip`, `lighter-<ver>-offline-linux-x86_64.tar`, `lighter-<ver>-offline-linux-aarch64.tar` | `ubuntu-24.04` | | | Each under 2 GiB [S20] (§5.7). |
| X2 | Checksums, SBOMs, provenance | all | `SHA256SUMS`, `<artifact>.cdx.json`, `lighter-<ver>.attestation.jsonl` (public repository only) | `ubuntu-24.04` | | | §5.7. |
| X3 | Source | | `lighter-<ver>-src.tar.xz` (with `cargo vendor`) | `ubuntu-24.04` | | | Builds offline together with the deps mirror. |
| X4 | GPL corresponding source | | `lighter-<ver>-third-party-src.tar.xz` | `ubuntu-24.04` | | | A legal duty: we distribute GPL ffmpeg and the GPL worker in object form. No release without it (§5.7). |

### 2.4 Not shipped

| What | Why |
|---|---|
| Microsoft Store (MSI listing and full MSIX), winget, Scoop, Chocolatey | Owner decision: needs accounts, programs or uploads outside GitHub Releases. |
| Homebrew (tap, cask, formula, homebrew-core, homebrew/cask), MacPorts, Mac App Store, Setapp, Installomator and AutoPkg recipes | Owner decision. |
| Apple Developer ID signing, notarization, stapling, a Developer ID Installer–signed `.pkg` | Owner decision: needs the Apple Developer Program. |
| Authenticode through Azure Artifact Signing, OV or EV certificates, HSM or token keys | Owner decision: needs a paid subscription or certificate. |
| OpenPGP release key, `SHA256SUMS.asc`, signed RPMs | Owner decision: needs a secret the owner would have to manage. |
| Hosted APT and DNF/Zypper repositories, keyring and release packages, Debian `extrepo` | Owner decision: hosting outside GitHub Releases. |
| AUR, Nix flake and nixpkgs, Flathub, Snap Store, COPR, OBS, Launchpad PPA, distro repositories | Owner decision. Distro maintainers may still package Lighter themselves with `system-codecs`. |
| GHCR or any container registry, cosign | Owner decision. The image ships as a file instead (L5). |
| Unsigned macOS `.pkg` | An unsigned package meets the same Gatekeeper block as the app, plus a second approval. Its extras are covered elsewhere: the CLI link by the app's "Install Command Line Tool…" (W9) and the CLI tarball; fleets build their own package from the app (§4.2.5). It reaches no one the DMG does not. |
| Self-hosted Flatpak bundle | Not offline-complete: it needs the `org.freedesktop.Platform` runtime from Flathub at install time. It cannot add host file-manager entries. Immutable and Flatpak-first distros run the AppImage or the tarball, so it reaches no one else. Dropping it also removes the Flatpak-only code paths (IPC endpoint, Trash portal). |
| Burn `.exe`, NSIS, MSIX App Attach, App-V, Windows container image | §2.2; App Attach and App-V cannot host the sparse registration; a Windows container has no Explorer (use the zip). |
| crates.io, npm or pip wrappers | Every crate is `publish = false`; the crates.io name `lighter` is taken [S32]; cargo cannot ship the bundled tools; spec §1 forbids Node and Python. |

---

## 3. Identifiers (never change after 1.0)

| What | Value | Notes |
|---|---|---|
| Product name | Lighter | |
| Publisher | `The Lighter Authors`: MSI `Manufacturer`, VERSIONINFO `CompanyName`, metainfo developer | Matches `Cargo.toml` `authors`. |
| Sparse package publisher | `CN=The Lighter Authors` (`DEFAULT_PUBLISHER` in `xtask/src/dist.rs`) | Baked into `lighter.exe`'s identity manifest and the package. Every machine's local certificate uses exactly this subject (§4.1.3). `LIGHTER_PUBLISHER` stays a development override only. |
| MSI UpgradeCode | `{5FFBB46D-C30A-4AA0-87B6-5C54556033DE}` | The same for x64 and arm64, so an arm64 install replaces an emulated x64 one. |
| MSI ProductCode | `*` (new for each build) | Major upgrades only. |
| Sparse package | `Lighter.ShellExtension`, file `Lighter.ShellExtension.msix` (shipped unsigned) | `Version` = `<major>.<minor>.<patch>.0`, so every release re-registers. |
| Local certificate marker | Friendly name `Lighter shell extension (this PC only)` | How uninstall finds certificates whose state record was lost (§4.1.3). |
| AUMID | `Lighter.Lighter` | Existing. |
| URI scheme | `lighter:` | Existing. |
| macOS bundle id | `io.github.lighter-app.lighter` | `CFBundleIdentifier` does not allow underscores. Owner decision D5. |
| Linux app id / desktop id | `io.github.lighter_app.lighter` (desktop file `io.github.lighter_app.lighter.desktop`; winit Wayland `app_id` and X11 `WM_CLASS` match it) | The metainfo already uses it (its `<launchable>` still says `lighter.desktop`). W2's identity commit renames the desktop file, both icons, the metainfo launchable, the notification `desktop-entry` hint and the Nautilus extension's icon names in one atomic commit, because `shell/linux.rs` embeds those files by path (the commit also updates the two icon paths in `crates/lighter-shell-win/tests/brand.rs`, which writes and checks them); W9 then changes the winit name. Uninstall also removes the old names. |
| Linux package | `lighter-app` (deb, rpm) | §2.2, D4. |
| OCI image name | `localhost/lighter:<ver>` and `localhost/lighter:latest`, inside the docker-archive | The `localhost/` prefix means a mistyped or missing image fails instead of pulling someone else's image from a public registry. |
| `LIGHTER_CHANNEL` | `msi`, `zip`, `gpo`, `intune`, `sccm`, `dmg`, `tar`, `deb`, `rpm`, `appimage`, `oci` | Recorded at install (§4). `gpo` comes from the `.mst`; `intune` and `sccm` from the documented command lines. `lighter update` (W2) is offline: it prints the release page URL and the file and command that match the channel, and tells `gpo`, `intune` and `sccm` users that IT manages updates. |

Version mapping: final versions are `X.Y.Z`. Pre-releases (`X.Y.Z-rc.N`) build every artifact
except the MSI and `.mst` (MSI versions cannot express `-rc.N`); deb and rpm use `X.Y.Z~rc.N-1`.
They are published as GitHub pre-releases, never marked latest.

---

## 4. Per-artifact specifications

Shared verification contract. Every artifact's `cargo xtask verify-install` (§5.1) runs these
steps on a clean runner or container and fails on any deviation:

- **V0 Snapshot.** Record the file trees, registry keys, certificate stores, packages and PATH
  listed for the artifact.
- **V1 Install.** Install silently, as the user type the artifact targets: a standard (non-admin)
  user for per-user installs, an administrator or root for per-machine installs.
- **V2 Run, offline.** Outbound network is blocked for the processes under test (how, per OS, is
  given after this list). Then:
  - `lighter --version` must print `<ver>`.
  - Convert the fixtures (one PNG, one JPEG, one MP4 through ffmpeg, one PDF through qpdf) and
    check that each output is smaller and valid.
  - `lighter-app --self-test` renders an offscreen frame with the selected backend. A render failure exits nonzero.
- **V3 Integrate.** Check the shell-integration artifacts and `lighter shell status`, and run the
  exact command line the file-manager entry would run on a fixture.
- **V4 Upgrade.** Install the previous release (fetched from GitHub in CI), then this one. Exactly
  one installed instance must remain, at `<ver>`.
- **V5 Uninstall.** Uninstall silently. The exit code is 0; on Windows, 3010 counts as a failure.
- **V6 Leftovers.** Diff against V0. The only allowed leftovers are the user data directories
  Lighter itself creates: config, cache and logs (for example `%APPDATA%\Lighter`,
  `%LOCALAPPDATA%\Lighter`, `~/.config/lighter`, `~/.cache/lighter`,
  `~/Library/Application Support/Lighter`).

How V2 blocks the network without cutting the runner off from GitHub:
- Linux containers: `--network none`. Linux host runner (AppImage, systemd): `sudo unshare --net --
  sudo -u "$USER" <test>`.
- Windows: `Set-NetFirewallProfile -All -Enabled True -DefaultOutboundAction Allow`, then an outbound
  block rule per installed `.exe` (the runner's own process is not one of them).
- macOS: run the tests as the local user `lightertest` and add the `pf` rule `block drop out quick
  proto { tcp udp } user lightertest` (UNVERIFIED on the hosted images; the fallback is
  `sandbox-exec` with `(deny network-outbound)` if nesting the workers' own sandbox under it works).

### 4.1 Windows

#### 4.1.1 MSI (WIN1, WIN2)

**Authoring:** `packaging/windows/wix/Lighter.wxs` (WiX v4+ schema
`http://wixtoolset.org/schemas/v4/wxs`). Pinned to WiX 6, which needs no EULA acceptance and gets
security fixes until 2027-02-05 [S3]; the source must also compile unchanged with WiX 7 so that
D3 is a pin change. Extensions: `WixToolset.Util.wixext` and `WixToolset.UI.wixext`, pinned in
`deps.lock.toml`.

**Package attributes:**
- `Name="Lighter"`, `Manufacturer="The Lighter Authors"`, `Version=<ver>`,
  `UpgradeCode={5FFBB46D-C30A-4AA0-87B6-5C54556033DE}`.
- `Scope="perUserOrMachine"`: ALLUSERS=2 and MSIINSTALLPERUSER=1, so per user is the default [S2,
  S11].
- `Compressed="yes"`, `InstallerVersion="500"`, platform `x64` or `arm64` (set by `-arch`).
- `<MediaTemplate EmbedCab="yes" CompressionLevel="high"/>`.
- `<MajorUpgrade Schedule="afterInstallInitialize" DowngradeErrorMessage="A newer version of Lighter
  is already installed."/>`. The old product is removed completely first, so its uninstall custom
  action removes the old sparse package and its certificate before any file is replaced.

**Directories:** `ProgramFiles64Folder\Lighter` = `INSTALLFOLDER`, which resolves to
`%LOCALAPPDATA%\Programs\Lighter` per user and `C:\Program Files\Lighter` per machine [S11];
`ProgramMenuFolder` for the shortcut; nothing in system folders (ICE105).

**Payload:** exactly the dist tree, flat, at `INSTALLFOLDER`:
- `lighter.exe`, `lighter-app.exe`, `lighter-worker.exe`, `lighter-worker-gpl.exe`;
- `lighter_shell_ext.dll`, `Lighter.ShellExtension.msix` (unsigned), `Assets\`;
- `tools\ffmpeg\*`, `tools\qpdf\*`;
- `LICENSE-MIT`, `LICENSE-APACHE`, `THIRD_PARTY_NOTICES.txt`, `licenses\`, `sbom\`.

`sparse\` (the loose developer layout) and `lighter.exe.manifest` (it is embedded) are not
installed. `package-windows` harvests the files into a generated `Files.wxs` (WiX `Files`
globbing is fine if it generates stable component GUIDs). One file per component, with a KeyPath,
so repair works. The installed MSIX is never modified: signing happens on a copy (§4.1.3), so
repair and patching see the file as installed.

**Registry (HKMU, which goes to HKCU per user and HKLM per machine [S11]),**
`Software\Lighter\Install`: `Dir` = `[INSTALLFOLDER]`, `Scope` = `user` or `machine`, `Channel` =
`[LIGHTER_CHANNEL]` (default `msi`), `Version` = `<ver>`.

**PATH:** two components, `<Environment Name="PATH" Value="[INSTALLFOLDER]" Part="last"
Action="set" Permanent="no" System="no"/>` with condition `NOT ALLUSERS=1`, and the same with
`System="yes"` and condition `ALLUSERS=1`. Both are gated by `ADDTOPATH` (default `1`). Windows
Installer broadcasts `WM_SETTINGCHANGE`.

**Shortcut:** `ProgramMenuFolder\Lighter.lnk` to `lighter-app.exe`, with `<ShortcutProperty
Key="System.AppUserModel.ID" Value="Lighter.Lighter"/>`, so toasts work and `lighter shell
install` sees an installer-owned shortcut and creates none. No desktop shortcut unless
`DESKTOPSHORTCUT=1`.

**ARP:** `ARPPRODUCTICON` (from `lighter-app.exe`), `ARPURLINFOABOUT`, `ARPHELPLINK`,
`ARPNOMODIFY=1`.

**UI:** `WixUI_Advanced`: one-click "Install" (per user) and an "Advanced" path to choose all
users. The license page shows `LICENSE.rtf`, generated by `package-windows` from `LICENSE-MIT`,
`LICENSE-APACHE` and a summary of the GPL components. The exit dialog has a "Launch Lighter"
checkbox (`WIXUI_EXITDIALOGOPTIONALCHECKBOX` with `WixShellExec`). Whether `WixUI_Advanced`
behaves this way with `perUserOrMachine` is UNVERIFIED; W5 confirms it, and the fallback is
`WixUI_Minimal` with the scope chosen only from the command line.

**Public properties (documented in `docs/ENTERPRISE.md`):** `ALLUSERS`, `MSIINSTALLPERUSER`,
`ADDTOPATH=1`, `SHELLINTEGRATION=1`, `DESKTOPSHORTCUT=0`, `LIGHTER_CHANNEL=msi`.
`MSIRESTARTMANAGERCONTROL=Disable`, so Windows Installer never offers to close Explorer.

**Launch conditions:**
1. A `RegistrySearch` reads `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\CurrentBuildNumber`
   into `WINBUILD`. Condition: `Installed OR WINBUILD >= 17763`. Message: "Lighter needs Windows 10
   version 1809 or later." Whether MSI compares a REG_SZ digit string numerically is UNVERIFIED;
   W5's test installs on `windows-2022` (build 20348) and checks the condition both ways with an
   override property.
2. Mixed scope: a per-machine install cannot see a per-user one, so `RegistrySearch`
   `HKCU\Software\Lighter\Install\Dir` is read into `LIGHTER_USER_INSTALL`. Condition: `NOT
   (ALLUSERS=1 AND LIGHTER_USER_INSTALL AND NOT Installed)`. Message: "Lighter is installed for
   your account only. Remove it in Settings > Apps, then install for all users."

**Custom actions:** all deferred, all through `WixQuietExec64`/`WixQuietExec`, so no console window
appears (W5 confirms the arm64 binary reference name, UNVERIFIED).

| Id | When | Condition | Impersonate | Command |
|---|---|---|---|---|
| `ShellInstallUser` | after `InstallFiles` | `NOT REMOVE~="ALL" AND SHELLINTEGRATION=1 AND NOT ALLUSERS=1` | yes | `"[INSTALLFOLDER]lighter.exe" shell install --quiet` |
| `ShellInstallMachine` | after `InstallFiles` | `NOT REMOVE~="ALL" AND SHELLINTEGRATION=1 AND ALLUSERS=1` | no (LocalSystem) | `"[INSTALLFOLDER]lighter.exe" shell install --all-users --quiet` |
| `ShellRegisterCurrentUser` | after `ShellInstallMachine` | same as the row above | yes | `"[INSTALLFOLDER]lighter.exe" shell install --quiet`. It sees the machine install and only registers the provisioned package for this user; a no-op under SYSTEM (GPO at boot). |
| `ShellUninstallUser` | before `RemoveFiles` | `REMOVE~="ALL" AND NOT ALLUSERS=1` (also runs during a major upgrade) | yes | `"[INSTALLFOLDER]lighter.exe" shell uninstall --quiet` |
| `ShellUninstallMachine` | before `RemoveFiles` | `REMOVE~="ALL" AND ALLUSERS=1` | no | `"[INSTALLFOLDER]lighter.exe" shell uninstall --all-users --quiet` |

All five use `Return="ignore"`. Shell integration failing must not abort the install, because the
CLI and GUI still work, and `lighter shell install` logs to `%LOCALAPPDATA%\Lighter\logs\shell.log`
(per machine: `%ProgramData%\Lighter\logs\shell.log`, written only by SYSTEM and administrators).
CI's V3 asserts that integration succeeded.

**CLI contract the custom actions rely on** (W2 adds the flags in its contract commit; W3
implements the Windows behaviour):
- `--quiet`: no output except errors to the log.
- Exit codes: 0 when "Make Lighter" is in place, through the sparse package or the legacy fallback
  (`lighter shell status` and the log say which and why); 1 on failure. Code 2 is not used,
  because ARCHITECTURE §9 gives it to "some files failed".
- `--all-users`: needs administrator rights. It refuses (exit 1) when the install directory can be
  written by non-administrators, because a provisioned package loads that directory's DLL into
  every user's Explorer. It signs the package (§4.1.3), stages it with `ExternalLocationUri` = the
  install directory, then provisions it for all users (`StagePackageByUriAsync`, then
  `ProvisionPackageForAllUsersAsync` [S5]), and writes the legacy verbs, the `lighter:` scheme and
  the AUMID under `HKLM\Software\Classes`.
- `uninstall --all-users`: `DeprovisionPackageForAllUsersAsync`, then `RemovePackageAsync(...,
  RemoveForAllUsers)` [S5], then removes the HKLM keys and the machine certificate (§4.1.3).
- Per-user `install` when `HKLM\Software\Lighter\Install\Scope=machine`: registers the provisioned
  package for the current user with `RegisterPackageByFamilyNameAsync`; no certificate work and no
  HKCU verbs, because HKLM provides both.
- It never removes registry values, shortcuts or certificates it did not create; the existing
  `Software\Lighter\Shell` state key records what it created, including certificate thumbprints.
- It unregisters an existing registration before registering again (existing; avoids 0x80073CF9
  [S5]).
- If the DLL stays locked after unregistering, it marks the DLL for deletion at reboot. Explorer is
  never restarted.

**Validation:** `wix msi validate` (ICE), or `MsiVal2` with `darice.cub` from the Windows SDK if the
pinned WiX lacks it (UNVERIFIED which). ICE105 must pass [S11].

**Transform (WIN2):** `Lighter-<ver>-<arch>-machine.mst` sets `ALLUSERS=1`, `MSIINSTALLPERUSER=""`
and `LIGHTER_CHANNEL=gpo`. `package-windows` builds it with `MsiTran.exe -g` (Windows SDK) from a
copy of the MSI whose Property table was edited through the Windows Installer API, or with `wix msi
transform` if that gives the same result.

**Verification (`verify-install --artifact *.msi --mode user|machine`) on `windows-2025` (x64,
Server 2025, build 26100, sparse path), `windows-2022` (x64, build 20348, legacy path) and `windows-11-arm`
(arm64):**
- **V0:** `reg export` of `HKCU\Software\Classes`, `HKCU\Software\Lighter`, `HKCU\Environment` and
  the HKLM equivalents; `Get-AppxPackage -AllUsers *Lighter*`; `Get-AppxProvisionedPackage -Online`
  filtered to Lighter; the `TrustedPeople` and `My` stores of CurrentUser and LocalMachine; the
  trees of both install roots and both Start Menu roots.
- **V1:** user mode creates a standard local user `lightertest` with a generated test password and
  runs `msiexec /i <msi> /qn /l*v <log>` as that user through `Start-Process -Credential
  -LoadUserProfile`; if AppX deployment refuses that secondary logon (UNVERIFIED), the same command
  runs as a one-shot scheduled task for `lightertest`. It asserts that no elevation happened.
  Machine mode runs as the runner administrator with `ALLUSERS=1`, then again with `TRANSFORMS=`
  the `.mst`.
- **V2:** read PATH from the registry into a new process; run `lighter --version`, the fixtures and
  `lighter-app --self-test`.
- **V3:**
  - On builds of 22000 and later: `lighter shell status` reports the sparse package as registered
    with `InstallLocation` equal to the install directory; exactly one certificate with the marker
    friendly name is in `CurrentUser\TrustedPeople` (user mode) or `LocalMachine\TrustedPeople`
    (machine mode); no certificate with the publisher subject and no matching private key exists
    in any `My` store or CNG key directory. On `windows-2022`: legacy verbs.
  - `HKMU\Software\Lighter\Install` values and the shortcut AUMID are correct.
  - Run the verb's command line on a fixture.
  - Machine mode also checks the provisioned package and the HKLM verbs, and that `--all-users`
    refuses an install directory that `Users` can write.
- **V4:** install the previous release, then the new one. One ARP entry; the sparse package version
  equals the new one; exactly one marker certificate remains (the old one is gone).
- **V5:** `msiexec /x <ProductCode> /qn` exits 0.
- **V6:** no difference except the allowed user data: no `Lighter*` Appx or provisioned package, no
  marker certificate, PATH equals the snapshot, neither install root exists.

Logon registration of a provisioned package for another existing user cannot be automated on hosted
runners (§6.3).

#### 4.1.2 Portable zip (WIN3)

Extract the folder and run `lighter-app.exe`. The ZIP contains the MSI payload,
`README-PORTABLE.txt` and a `channel` marker containing `zip`. The marker keeps
the portable copy from registering Explorer extensions, trusting certificates
or managing an installed copy’s shell integration. The Settings panel omits
the Shell tab. Close the application before moving or replacing its folder.

Verification checks that a portable copy refuses registration, leaves the
Explorer menu and certificate stores unchanged, and can be replaced or removed
without running an uninstaller. The MSI handles registration on installation,
repair and upgrade unless the installer explicitly opts out with `SHELLINTEGRATION=0`.

#### 4.1.3 Windows 11 top-level menu without a publisher certificate

Facts:
- Windows registers a package with external location only if it is signed with a certificate the
  machine trusts. For a self-signed certificate, Microsoft documents importing the public
  certificate into `Cert:\CurrentUser\TrustedPeople` for a per-user registration, and into
  `Cert:\LocalMachine\TrustedPeople` (elevated) for machine-wide installs; without it registration
  fails with `CERT_E_UNTRUSTEDROOT` (0x800B0109) [S5]. So CurrentUser trust is enough per user, and
  neither path needs the Root store.
- Windows 11 can install unsigned packages whose publisher carries the OID
  `2.25.311729368913984317654407730594956997722`, but those with executable content must be
  installed for all users by an administrator, and Microsoft says not to use this to distribute
  an app widely [S6].
- Any Windows 10 or 11 PC can sign a package without the SDK: `SignerSignEx2` in `MSSign32.dll`
  from System32 [S7].

Decision: every install signs the package on the machine with a key that exists only for the
moment of signing. Per-user installs (MSI default, zip) and per-machine installs both get the
top-level menu. Steps, in `lighter shell install` on Windows 11 (build 22000 and later; Windows 10
keeps the legacy verbs as today):

1. **Work folder.** Per user: a fresh directory under `%LOCALAPPDATA%\Lighter\shell\`. Per machine:
   a fresh directory inside the install directory (`C:\Program Files\Lighter`, writable only by
   administrators). Not `%ProgramData%`, where standard users can pre-create folders. Copy
   `Lighter.ShellExtension.msix` there and check that the copy's SHA-256 equals the source's.
2. **Certificate.** Create a self-signed certificate with `CertCreateSelfSignCertificate`:
   subject `CN=The Lighter Authors` (the package publisher, §3), RSA-3072, SHA-256, extended key
   usage code signing only, basic constraints `cA=false`, valid from one day ago to 2049-12-31
   (the last date that still encodes as UTCTime), friendly name `Lighter shell extension (this PC
   only)`. The key is an ephemeral CNG key (`NCryptCreatePersistedKey` with no name, never
   persisted, export not allowed). If `SignerSignEx2` turns out not to accept an ephemeral key
   (UNVERIFIED), the fallback is a persisted key in the user's (per user) or machine's (per machine)
   key store that step 4 deletes with `NCryptDeleteKey`.
3. **Sign** the copy with `SignerSignEx2`, SHA-256 (the block-map algorithm MakeAppx uses [S7]), no
   timestamp (that would need the network; the key no longer exists, so there is nothing to
   protect after expiry).
4. **Destroy the key**, then check that the certificate context has no key property left and that
   no `My` store holds the certificate.
5. **Trust** the public certificate: `CurrentUser\TrustedPeople` per user,
   `LocalMachine\TrustedPeople` per machine. Never `Root`. No consent prompt is expected for
   `TrustedPeople`, unlike the user's `Root` store (UNVERIFIED; W3's non-interactive standard-user
   test fails if one appears).
6. **Register**: per user `AddPackageByUriAsync` with `ExternalLocationUri`; per machine stage and
   provision (§4.1.1). Record the thumbprint and store in `Software\Lighter\Shell` (HKCU or HKLM).
7. **Clean up** the work folder. Whether a provisioned package still needs its source file after
   staging is UNVERIFIED; if V3 or the second-account check (§6.3) shows it does, the signed copy
   stays in the work folder until uninstall.

Any failure (policy forbids trusted-app installs, endpoint protection blocks the certificate-store
write, registration error) falls back to the legacy verbs with exit 0; `lighter shell status`
and the log say which step failed. The legacy verbs also show under "Show more options".

Upgrade: the MSI's major upgrade runs the old product's uninstall first, which removes the old
package and certificate. The new install creates a new certificate. Uninstall
unregisters or deprovisions the package, then removes the recorded certificate,
plus any certificate in that store with the marker friendly name and the publisher subject (which
covers a lost state record). V3, V4 and V6 check all of this.

What this trusts, and why it is safe:
- One end-entity certificate per user or per machine, in `TrustedPeople`, never a root, usable for
  code signing only. Its private key no longer exists, so it validates exactly the bytes signed
  during that install and nothing anyone could sign later.
- Nothing is shared between machines and there is no owner secret, so there is nothing to steal
  that would matter on another PC.
- The key lives in process memory for one signing call. Anything that can read that memory already
  runs as that user (per user) or as SYSTEM (per machine), and could add its own certificate to the
  same store without us. No privilege is gained.
- Per machine, every input comes from administrator-only folders, and `--all-users` refuses a
  user-writable install directory, so a standard user cannot get a package of their choosing
  provisioned for everyone.
- It confers no SmartScreen, Smart App Control, AppLocker or WDAC trust: those look at the
  executables, which stay unsigned.
- Risk: endpoint protection may flag an unsigned program that writes to a certificate store
  (UNVERIFIED; checked by hand on a default Windows 11 with Defender, §6.3). The fallback is the
  legacy menu, not a failed install.

Alternatives rejected:
- Unsigned package with the OID publisher [S6]: needs an administrator for every install, so
  per-user installs would lose the top-level menu, and Microsoft advises against it for wide
  distribution.
- One self-signed certificate per release, created in CI with its key discarded, `.cer` shipped
  and trusted at install: simpler, but every machine would trust the same certificate, so a
  compromised CI run that kept the key could sign packages trusted on every machine that ever
  installed Lighter. Machine-local keys cannot leak beyond one machine.
- Developer Mode and loose-manifest registration: changes a system security setting and needs an
  administrator; it stays a developer path only.
- "Show more options" only: spec §5.1 says the entry must not be buried there; it is the fallback.

#### 4.1.4 SmartScreen and Smart App Control

- **SmartScreen.** An unsigned download shows "Windows protected your PC"; the user must choose
  "More info", then "Run anyway". A self-signed file behaves the same. Unsigned files build
  reputation per file hash and start from zero with every new version, so every release prompts
  again for a while; there is no submission process for consumer reputation; enterprise policy can
  remove the "Run anyway" choice [S8]. The prompt appears when the downloaded MSI or a downloaded
  `.exe` is opened; files the MSI installs carry no download mark and do not prompt (UNVERIFIED;
  §6.3).
- **Smart App Control.** In enforcement mode it blocks unsigned code unless Microsoft's app
  intelligence service predicts it safe, and its signature checks apply to every executable, not
  only downloads [S8, S9]. There is no way to allow one app; the user can only turn Smart App
  Control off in Windows Security, and recent updates allow turning it back on without
  reinstalling Windows unless optional diagnostic data is off [S10]. Lighter, its workers and the
  shell DLL are unsigned, so on such a PC Lighter does not run until reputation accumulates, which
  may never happen for a niche app. INSTALL.md states this plainly and leaves the choice to the
  user; it does not tell people to turn protection off (§6.2, §7).

#### 4.1.5 Enterprise (documented in `docs/ENTERPRISE.md` by W11)

- GPO: computer-assigned software installation with the MSI plus `-machine.mst`.
- Intune: a Win32 app with `msiexec /i Lighter-<ver>-x64.msi ALLUSERS=1 LIGHTER_CHANNEL=intune /qn`
  in system context, detected by ProductCode or by UpgradeCode plus a version of at least `<ver>`.
  ARM64 fleets add a second Win32 app with the arm64 MSI, limited to ARM64 devices.
- SCCM/ConfigMgr: an MSI deployment type with the same command line but `LIGHTER_CHANNEL=sccm`;
  uninstall with `msiexec /x {ProductCode} /qn`.
- AppLocker and WDAC: no publisher rule is possible. Per-machine installs in `%ProgramFiles%` pass
  AppLocker's default path rules; otherwise IT adds hash rules per release (ENTERPRISE.md shows
  how to generate them from the MSI). AppLocker's default Windows Installer rules allow only signed
  MSIs for standard users, so IT deploys the MSI rather than users installing it.
- SmartScreen: IT-deployed files carry no download mark. IT can also submit files through the
  Microsoft Security Intelligence portal [S8].
- Smart App Control is usually off on managed PCs [S10]; where it is on, Lighter cannot run.
- Remote Desktop hosts and non-persistent VDI: per machine only; each user's sparse registration
  happens at their first logon after provisioning.
- Offline: the `lighter-<ver>-offline-windows.zip` bundle.

### 4.2 macOS

#### 4.2.1 Bundle layout and signing (shared by M1 and M2)

```
Lighter.app/Contents/
  Info.plist
  MacOS/lighter-app        CFBundleExecutable (universal)
  MacOS/lighter            CLI (universal)
  MacOS/lighter-worker, MacOS/lighter-worker-gpl
  Helpers/ffmpeg, Helpers/ffprobe, Helpers/qpdf     universal, flat
  Resources/Lighter.icns, LICENSE-MIT, LICENSE-APACHE, THIRD_PARTY_NOTICES.txt, licenses/, sbom/, uninstall.sh
  _CodeSignature/
```

`Lighter.icns` is written by W6 from `art::plated_mark` (crates/lighter-shell-win/src/art.rs,
DESIGN §11): PNG entries `icp4`, `icp5`, `ic07` to `ic10`, `ic11` to `ic14` (16 to 512 pt at 1x and
2x), so the Dock, Finder and the About panel show the same icon as Windows and Linux. The
About panel's credits are the licence line and a pointer to `THIRD_PARTY_NOTICES.txt`
(`Credits.rtf` in `Resources/`).

Nested code lives only in `MacOS/` and `Helpers/`, where codesign expects it. W2 adds
`<exe_dir>/../Helpers` (flat) as a ToolLocator root. The workers are found through `exe_dir`.
`current_exe` is canonicalized, so a symlink in `/usr/local/bin` resolves to the bundle.

**Universal binaries:**
- Our binaries: build `aarch64-apple-darwin` and `x86_64-apple-darwin` with
  `MACOSX_DEPLOYMENT_TARGET=12.0`, then `lipo -create`.
- ffmpeg and ffprobe: `lipo` of the pinned Martin Riedl arm64 and amd64 builds.
- qpdf: a static build from source (W1, recipe in `packaging/deps/qpdf/`) with
  `MACOSX_DEPLOYMENT_TARGET=12.0`, then `lipo`.
- The Mach-O lint (§5.6) fails if any slice is missing or any `minos` exceeds the target (D6).

**`Info.plist`:** `CFBundleIdentifier` = `io.github.lighter-app.lighter`; `CFBundleName` and
`CFBundleDisplayName` = `Lighter`; `CFBundleExecutable` = `lighter-app`; `CFBundlePackageType` =
`APPL`; `CFBundleShortVersionString` and `CFBundleVersion` = `<ver>`; `LSMinimumSystemVersion`
(lint-derived); `LSApplicationCategoryType` = `public.app-category.utilities`;
`NSHighResolutionCapable` = true; `CFBundleIconFile` = `Lighter`; `CFBundleDocumentTypes` with one
entry (`LSItemContentTypes` = [`public.item`], `CFBundleTypeRole` = `Viewer`, `LSHandlerRank` =
`Alternate`) for the Dock drop and "Open With"; `NSServices` with one entry (`NSMenuItem.default` =
"Make Lighter", `NSMessage` = `makeLighter`, `NSPortName` = `Lighter`, `NSSendFileTypes` =
[`public.item`], `NSRequiredContext` = {}), handled by the app (W9).

**Signing: ad-hoc, inside out.** Apple silicon runs only signed code, and an ad-hoc signature
satisfies that; the linker adds one automatically, but tools that modify a binary after linking
require re-signing, and ad-hoc signed code cannot pass Gatekeeper [S17]. `lipo` and the bundle
seal therefore require an explicit pass. Every Mach-O, ours and third-party, is re-signed:
1. `Helpers/*`
2. the workers
3. `MacOS/lighter` and `MacOS/lighter-app`, with the entitlements below
4. the bundle

each with `codesign --force --sign - --options runtime --timestamp=none [--entitlements <file>]`,
then `codesign --verify --deep --strict --verbose=2 Lighter.app`.

**Hardened runtime and entitlements: kept.** They cost nothing with an ad-hoc signature and keep
the runtime protections (no `DYLD_*` injection, no unsigned executable memory except where
granted):
- `lighter` and `lighter-app` carry `com.apple.security.cs.allow-jit` and
  `com.apple.security.cs.allow-unsigned-executable-memory` (existing, for Wasmtime). These are not
  restricted entitlements, so an ad-hoc signature can carry them.
- The workers and tools carry none. The worker sandbox uses `sandbox_init`, which needs no
  entitlement. Bundled tools are separate processes with their own ad-hoc signatures, so `exec`
  is unaffected.
- Library validation (implied by the hardened runtime) would refuse non-system dylibs from an
  ad-hoc signed process; the audit already forbids loading any dylib outside `/usr/lib` and
  `/System`, so nothing changes.
- V2 runs the fixtures and a Wasm plugin through the signed bundle on every macOS runner, which is
  the proof. If macOS 12 (untested) misbehaves with this combination, the fallback is dropping
  `--options runtime`.

#### 4.2.2 DMG (M1)

1. Staging folder: the signed `Lighter.app` plus an `Applications` symlink to `/Applications`.
2. `hdiutil create -volname "Lighter" -srcfolder <staging> -fs APFS -format ULFO
   Lighter-<ver>-universal.dmg`. ULFO needs macOS 10.11 or later.
3. The DMG itself is not signed: an ad-hoc signature on a disk image proves nothing to Gatekeeper.

**Install:** drag to `/Applications`, or `~/Applications` without admin rights. Keyboard and
VoiceOver path in INSTALL.md: in the DMG window select `Lighter.app`, Cmd+C, Cmd+Shift+A, Cmd+V.
Then the first-run approval (§4.2.4). The app menu "Install Command Line Tool…" (W9) creates
`/usr/local/bin/lighter` after an administrator prompt.

**Run from the DMG or from Downloads:** Gatekeeper translocates a quarantined app that was not
moved, so it runs from a random read-only path. W9 detects a read-only volume or a translocated
path (`SecTranslocateIsTranslocatedURL`) and offers to move the app to Applications before it
registers anything or creates the CLI link.

**Uninstall:** drag to the Bin. `Lighter.app/Contents/Resources/uninstall.sh` also removes
`/usr/local/bin/lighter` if it points into the bundle, and the user's `~/Library/Services/Make
Lighter.workflow`.

**Verification (`macos-15` arm64, `macos-26` arm64, `macos-15-intel` and `macos-26-intel`
x86_64):**
- V1: `hdiutil attach -nobrowse`, `ditto` into `/Applications`, set `com.apple.quarantine` with
  `xattr -w` to simulate a browser download, then `xattr -dr com.apple.quarantine` (the documented
  Terminal path, §6.2). The GUI "Open Anyway" path cannot be automated (§6.3).
- Checks: `codesign --verify --deep --strict`; `codesign -dv` shows `Signature=adhoc` and the
  runtime flag on every Mach-O; `spctl -a -t exec` rejects the app (expected; it proves the test
  does not run with Gatekeeper disabled).
- V2: through `/Applications/Lighter.app/Contents/MacOS/lighter`; `lighter-app --self-test`.
- V3: `lsregister -dump` lists `io.github.lighter-app.lighter` with `NSServices`.
- V5: `uninstall.sh`. V6: diff.

#### 4.2.3 CLI tarball (M2)

**Contents:** `lighter-<ver>-macos-universal/` holding `lighter`, `lighter-app` (headless codec host), `lighter-worker`,
`lighter-worker-gpl`, `tools/ffmpeg`, `tools/ffprobe`, `tools/qpdf` (all universal, ad-hoc signed
as in §4.2.1, with the same entitlements on `lighter`), licenses, `channel` (`tar`) and
`README.txt`. The layout matches the ToolLocator's `<exe_dir>/tools` root.

**Quarantine:** a browser download carries `com.apple.quarantine`, and Gatekeeper then blocks each
binary on first run. The README gives two ways around it: download with `curl -LO`, which sets no
quarantine attribute (UNVERIFIED for every curl build; V1 checks the shipped `/usr/bin/curl`), or
run `xattr -d com.apple.quarantine lighter-<ver>-macos-universal.tar.xz` before extracting.
Whether macOS's `tar` copies the attribute to extracted files is UNVERIFIED; the README's steps
work either way.

**Shell integration:** `lighter shell install` writes `Make Lighter.workflow` (existing).

**Verification:** extract to `~/lighter`, then V2, V3 (`shell install`, the workflow exists),
`shell uninstall`, and V6.

#### 4.2.4 Gatekeeper without Developer ID

- On macOS 15 and later, Control-click → Open no longer overrides Gatekeeper for software that is
  not notarized [S15]. The user opens the app once, dismisses the warning, then chooses System
  Settings → Privacy & Security → "Open Anyway" and confirms; the app is then saved as an
  exception [S16]. On macOS 12 to 14, Control-click → Open still works.
- The Terminal alternative is `xattr -dr com.apple.quarantine /Applications/Lighter.app`.
- Every update is a new download, so the approval repeats once per version.
- Whether helpers inside an approved bundle that still carry the quarantine attribute may be
  executed is UNVERIFIED and checked by hand (§6.3). If they are blocked, W9 adds: at launch (which
  means the user has already approved the bundle), the app removes `com.apple.quarantine` from the
  files inside its own bundle when the bundle is writable. Extended attributes are not part of the
  code signature seal, so this does not break the signature.
- An ad-hoc signature's designated requirement is its code hash, which changes with every build,
  so macOS privacy grants (Documents, Desktop, Downloads, removable volumes) are expected to be
  asked for again after each update (UNVERIFIED; §6.3).
- Finder integration: the Quick Action `Make Lighter.workflow` is written locally by `lighter shell
  install`, so it carries no quarantine attribute and needs no approval. The `NSServices` entry
  comes from the bundle and appears after the app has been approved and launched once. Whether
  `UNUserNotificationCenter` works for an ad-hoc signed app is UNVERIFIED (§6.3); the fallback is
  the existing `osascript` notification without buttons.

#### 4.2.5 Managed Macs (documented in `docs/ENTERPRISE.md`)

- MDM and Munki-style tools deploy the app from the DMG. A tool that needs a package gets one from
  `pkgbuild --component /Applications/Lighter.app --install-location /Applications
  Lighter-<ver>.pkg`, signed by the organization's own certificate if its tool requires it.
- Privacy (PPPC) profiles cannot name a Team ID, because there is none; a profile keyed to the
  code hash would have to change every release. A notifications payload keyed to the bundle id
  works.
- A Gatekeeper policy that removes the user override (`com.apple.systempolicy.managed`
  `DisableOverride` [S18]; whether it also hides "Open Anyway" is UNVERIFIED) leaves deployment to
  IT, which removes the quarantine attribute as part of the install.

### 4.3 Linux

#### 4.3.1 Shared layout (tarball root, deb, rpm, AppImage `usr/`)

```
/usr/lib/lighter/lighter, lighter-app, lighter-worker, lighter-worker-gpl
/usr/lib/lighter/tools/ffmpeg, ffprobe, qpdf          static
/usr/lib/lighter/libnautilus-lighter.so
/usr/lib/lighter/channel                               deb | rpm
/usr/bin/lighter -> ../lib/lighter/lighter
/usr/bin/lighter-app -> ../lib/lighter/lighter-app
<libdir>/nautilus/extensions-4/libnautilus-lighter.so -> /usr/lib/lighter/libnautilus-lighter.so
<libdir>/nautilus/extensions-3.0/libnautilus-lighter.so -> /usr/lib/lighter/libnautilus-lighter.so
/usr/share/applications/io.github.lighter_app.lighter.desktop   Exec=lighter-app %F, MimeType=…, StartupWMClass=io.github.lighter_app.lighter
/usr/share/metainfo/io.github.lighter_app.lighter.metainfo.xml
/usr/share/icons/hicolor/scalable/apps/io.github.lighter_app.lighter.svg
/usr/share/icons/hicolor/symbolic/apps/io.github.lighter_app.lighter-symbolic.svg
/usr/share/kio/servicemenus/io.github.lighter_app.lighter.desktop      (Dolphin, KF ≥ 5.85)
/usr/share/nemo/actions/io.github.lighter_app.lighter.nemo_action
/usr/share/file-manager/actions/io.github.lighter_app.lighter.desktop  (PCManFM-Qt; Caja UNVERIFIED)
/usr/share/contractor/io.github.lighter_app.lighter.contract           (elementary Files)
/etc/xdg/autostart/io.github.lighter_app.lighter-shell.desktop        OnlyShowIn=XFCE; (Thunar)
/usr/lib/systemd/system/lighter-serve.service                          disabled
/usr/lib/systemd/user/lighter-serve.service                            disabled
/usr/share/licenses/lighter-app/…  (rpm)  |  /usr/share/doc/lighter-app/copyright (deb)
```

`<libdir>` is `/usr/lib/<multiarch triplet>` on Debian and `/usr/lib64` on rpm distros. The
ToolLocator already searches `<prefix>/lib/lighter`.

**Thunar** reads only `~/.config/Thunar/uca.xml`, and no package may write into home directories,
so the per-user parts are added at the user's next login and at the first launch of `lighter-app`:
- `/etc/xdg/autostart/io.github.lighter_app.lighter-shell.desktop` (`OnlyShowIn=XFCE;`,
  `NoDisplay=true`, `Exec=lighter shell install --quiet --if-missing`) covers XFCE users who never
  open the app.
- W9 runs the same command on the first launch of `lighter-app` in any desktop.
- `--if-missing` (W2) writes nothing when the parts exist, and nothing after the user ran `lighter
  shell uninstall`, which records the opt-out. A removal is never undone behind the user's back.

`lighter shell uninstall` removes the per-user parts; a package removal cannot (§7).

**`lighter-serve.service`** (system unit; the user unit is the same without `DynamicUser`):
- `ExecStart=/usr/bin/lighter serve --bind ${LIGHTER_BIND}` with
  `Environment=LIGHTER_BIND=127.0.0.1:8080` and `EnvironmentFile=-/etc/lighter/serve.env`, where an
  administrator sets `LIGHTER_BIND` and `LIGHTER_AUTH_TOKEN`; a non-loopback bind without a token
  refuses to start (ARCHITECTURE §10).
- `DynamicUser=yes`, `StateDirectory=lighter-serve`, `CacheDirectory=lighter-serve`,
  `Environment=HOME=%S/lighter-serve`, `PrivateTmp=yes`, `ProtectSystem=strict`, `ProtectHome=yes`,
  `NoNewPrivileges=yes`.
- Not `MemoryDenyWriteExecute` (Wasmtime's JIT) and no `SystemCallFilter` (the workers install
  their own seccomp and Landlock filters, ARCHITECTURE §6).
- W7 verifies it on the `ubuntu-24.04` host runner: install the deb, `systemctl start
  lighter-serve`, `curl -sf http://127.0.0.1:8080/api/v1/schema`, `systemctl stop`, purge.

**Exec lines:** Dolphin, Nemo and file-manager/actions run `lighter --from-shell %F`. The Nemo
action drops `Dependencies=` when its `Exec` is absolute (W2). ARG_MAX limits the selection size;
see `packaging/linux/README.md`.

#### 4.3.2 `.deb` (L2)

**Writer:** `xtask` writes the `.deb` itself: an `ar` archive with `debian-binary`,
`control.tar.xz` and `data.tar.xz`, entries sorted, owner `root:root`, mtime =
`SOURCE_DATE_EPOCH`. Bit-reproducible, no `dpkg-deb` needed.

**control:**

```
Package: lighter-app
Version: <ver>-1
Architecture: amd64 | arm64
Maintainer: The Lighter Authors <maintainer address, D11>
Installed-Size: <KiB>
Depends: libc6 (>= 2.28), libgcc-s1 | libgcc1
Recommends: libvulkan1, libegl1, libgl1, libwayland-client0, libxkbcommon0, libxkbcommon-x11-0, libx11-6, libxcursor1, libxrandr2, libxi6, fontconfig, mesa-vulkan-drivers
Suggests: nautilus | dolphin | nemo | thunar
Conflicts: lighter
Section: graphics
Priority: optional
Homepage: https://github.com/<owner>/lighter
Bugs: https://github.com/<owner>/lighter/issues
Description: ...
```

`Depends` comes from the ELF audit's DT_NEEDED set, `Recommends` from the dlopen audit (W7
confirms the list with `strings`). A headless install uses `--no-install-recommends`. No
maintainer scripts: the dpkg triggers of `desktop-file-utils`, `hicolor-icon-theme` and
`shared-mime-info` refresh their caches. `md5sums` is included. There is no package signature;
apt authenticates repositories, not local files, so a local install needs none.

**Lint:** `lintian --fail-on error` in `debian:stable`, with overrides in
`packaging/linux/deb/lintian-overrides`.

**Verification:** each image on its own architecture:
- `almalinux:8` (rpm, glibc 2.28 floor), `almalinux:10` (rpm), `debian:10` (archived, glibc 2.28
  floor), `debian:12`, `debian:13`, `ubuntu:20.04`, `ubuntu:24.04`, `ubuntu:26.04`;
- `fedora:latest`, `opensuse/leap:16.0`, `opensuse/tumbleweed`, `archlinux:latest` (tarball and
  AppImage), `amazonlinux:2023`.

Raspberry Pi OS 64-bit is covered by the `debian:12` and `debian:13` arm64 runs; its 16K page size
by the alignment audit.

Steps: V1 runs the exact §4.3.7 command (`apt-get install --no-install-recommends
./lighter-app_*.deb` with `--network none`, which also proves no download is needed); V2 in the
container; V3 runs `desktop-file-validate` and `appstreamcli validate --no-net`, checks the files and
the Nautilus symlinks, and runs the Dolphin `Exec` line; a second, networked run with the
recommends installed runs `xvfb-run lighter-app --self-test`; V4 installs the previous release
first; V5 `apt-get purge lighter-app`; V6 checks that the `dpkg -L` files and `/usr/lib/lighter` are
gone and nothing else changed outside `/var/lib/dpkg` and `/var/log`.

#### 4.3.3 `.rpm` (L3)

**Build:** `rpmbuild -bb packaging/linux/rpm/lighter-app.spec` inside the `manylinux_2_28`
(AlmaLinux 8, rpm 4.14) container, which gives v4 packages that every supported distro reads.

**spec:** `Name: lighter-app`, `Version: <ver>`, `Release: 1`; `License: (MIT OR Apache-2.0) AND
GPL-3.0-or-later`; `Conflicts: lighter`; `Recommends:` the same libraries by rpm name,
`mesa-vulkan-drivers`, `mesa-dri-drivers`; `%global __provides_exclude_from ^/usr/lib/lighter/.*$`
(the bundled tools export no Provides; Requires stay automatic: glibc and libgcc only); `%global
_build_id_links none`; `%files` per §4.3.1; no scriptlets. **Unsigned.**

**Unsigned packages and RPM 6:**
- RPM 6.0 enforces signature checking by default [S25]. Fedora's change "Enforcing signature
  checking by default" targets Fedora 45: `rpm` then refuses packages without a verifiable
  signature unless overridden with `--nosignature` [S26]. Whether Fedora 45 shipped with it
  enforced is UNVERIFIED (the change page still said "Announced" on 2026-12-12).
- dnf installs a local unsigned package regardless: `localpkg_gpgcheck` defaults to off [S27], and
  dnf5 then lowers the verification level for that package to digests only, even under rpm's
  enforcing mode (`Package::is_pkg_gpgcheck_enabled` and `rpmteSetVfyLevel` in libdnf5 [S27]).
  RHEL, Alma and Rocky 8 to 10 use rpm 4, which does not enforce.
- zypper asks before installing an unsigned local package; `--allow-unsigned-rpm` skips the
  question [S28].
- So INSTALL.md uses dnf or zypper (§4.3.7) and gives `rpm -i --nosignature` only as the fallback.
  A machine whose policy requires signed packages is left out (§7).

**Lint:** `rpmlint` in `fedora:latest`, with no errors.

**Verification:** as for the deb, with the §4.3.7 commands: `dnf install
--setopt=install_weak_deps=False ./*.rpm` (on `fedora:latest`, `almalinux:8`, `almalinux:10`,
`amazonlinux:2023`), `zypper --non-interactive install --allow-unsigned-rpm ./*.rpm` (openSUSE), and
`rpm -i --nosignature` once on `fedora:latest`; then `dnf remove` / `zypper rm`.

#### 4.3.4 Tarball (L1)

`lighter-<ver>-linux-<arch>/`: `lighter`, `lighter-app`, `lighter-worker`, `lighter-worker-gpl`,
`tools/{ffmpeg,ffprobe,qpdf}`, `libnautilus-lighter.so`, `share/` (the §4.3.1 desktop, metainfo,
icons and file-manager entries), `channel` (`tar`), `LICENSE*`, `THIRD_PARTY_NOTICES.txt`,
`licenses/`, `sbom/`, and `README.txt` (extract anywhere, run `./lighter shell install`, add the
directory to PATH or link `~/.local/bin/lighter`).

`lighter shell install` from a tarball writes the per-user Dolphin, Nemo, Thunar and
file-manager/actions entries and the Nautilus Scripts fallback
(`~/.local/share/nautilus/scripts/Make Lighter`), the desktop file and icons under
`~/.local/share`, all with absolute `Exec` paths.

**Verification:** extract in each container, then V2, V3 (`shell install` in a fresh home, files
validated), `shell uninstall` plus `rm -r`, and V6 on `$HOME`.

#### 4.3.5 AppImage (L4)

**AppDir:** `AppRun` (POSIX sh: runs `"$APPDIR/usr/lib/lighter/lighter"` when `basename "$ARGV0"`
is `lighter` or the first argument is `lighter`, otherwise `lighter-app`); the desktop file, icon
and `.DirIcon`; `usr/` per §4.3.1 without the systemd units or the Nautilus `.so`; the metainfo.

**Build:** `mksquashfs AppDir payload -root-owned -noappend -comp zstd -mkfs-time
$SOURCE_DATE_EPOCH -all-time $SOURCE_DATE_EPOCH`, then `cat runtime-<arch> payload >
Lighter-<ver>-<arch>.AppImage` and `chmod 755`. The type2 runtime is pinned by sha256 in
`deps.lock.toml`; it is static and needs no libfuse2 [S21]. No embedded update information,
because Lighter does no network updates.

**Integration:** `lighter shell install`, run from inside an AppImage (`$APPIMAGE` is set), writes
entries whose `Exec` is `"$APPIMAGE" lighter --from-shell %F`, plus a desktop file pointing at
`$APPIMAGE` (W2).

**Verification:** on the host runner (FUSE available) and in containers with
`--appimage-extract-and-run`: V2, V3 (with `APPIMAGE` set), `shell uninstall`, delete the file, V6.

#### 4.3.6 OCI image as a file (L5)

The archive supports hosts with musl, older glibc and disconnected container clusters.
`cargo xtask package-oci` uses the verified distroless base layers cached by `fetch-deps`.
It adds one reproducible layer from the Linux tarball, with the CLI, headless codec host,
workers, tools and licenses under `/opt/lighter/`. The Nautilus extension stays outside the image.
No Docker daemon or target architecture emulation is needed to build the archive.

- `ENTRYPOINT ["/opt/lighter/lighter"]`, `CMD ["serve", "--bind", "0.0.0.0:8080"]`, `EXPOSE 8080`,
  `WORKDIR /data`, `USER nonroot` (uid 65532); `org.opencontainers.image.*` labels (source,
  version, revision, licenses).
- Without `LIGHTER_AUTH_TOKEN` the default command exits with the "non-loopback bind needs
  --auth-token" error, the intended safe default. CLI use: `docker run --rm --user "$(id -u):$(id
  -g)" -v "$PWD:/data" localhost/lighter:<ver> photo.jpg`. INSTALL.md explains `--user` (uid 65532
  cannot write to a bind mount owned by the host user) and that Kubernetes
  `readOnlyRootFilesystem` needs an `emptyDir` at `/tmp`.

Each architecture has its own archive with timestamps derived from `SOURCE_DATE_EPOCH`.
Load it with `docker load` or `podman load`. Both the versioned and `latest` tags are local.

**Verification:** `docker load -i` of each tar, then `docker run --rm --network none --user "$(id
-u):$(id -g)" -v "$PWD/fixtures:/data" localhost/lighter:<ver> <fixture conversions>` on amd64 and
arm64 runners; `serve` refuses to start without a token. Docker's default seccomp profile allows
the Landlock syscalls, `seccomp` and `prctl` [S24], so the full worker sandbox is expected; Podman's
profile and Kubernetes `RuntimeDefault` are UNVERIFIED, and V2 records the reported sandbox status.

#### 4.3.7 Install commands per distribution

| Distribution | Install | Remove |
|---|---|---|
| Debian 10+, Ubuntu 20.04+, Linux Mint, Pop!_OS, Kali, Raspberry Pi OS 64-bit | `sudo apt install ./lighter-app_<ver>-1_amd64.deb` (`arm64` on ARM). The `./` makes apt treat it as a file (UNVERIFIED against apt's man pages, which describe package names only; CI's V1 proves it). | `sudo apt purge lighter-app` |
| Fedora, RHEL, AlmaLinux, Rocky 8+, Amazon Linux 2023 | `sudo dnf install ./lighter-app-<ver>-1.x86_64.rpm` (`aarch64` on ARM). Works unsigned, including under RPM 6 enforcement (§4.3.3). | `sudo dnf remove lighter-app` |
| openSUSE Leap 16, Tumbleweed | `sudo zypper install --allow-unsigned-rpm ./lighter-app-<ver>-1.x86_64.rpm` | `sudo zypper rm lighter-app` |
| Any rpm distro without dnf or zypper | `sudo rpm -i --nosignature lighter-app-<ver>-1.x86_64.rpm` | `sudo rpm -e lighter-app` |
| Fedora Atomic (Silverblue, Kinoite, Bazzite) | AppImage. `rpm-ostree install ./lighter-app-<ver>-1.x86_64.rpm` and a reboot may also work (UNVERIFIED). | delete the file, or `rpm-ostree uninstall lighter-app` |
| Arch, Manjaro, EndeavourOS, SteamOS, Gentoo, any other glibc 2.28+ system | AppImage: `chmod +x Lighter-<ver>-x86_64.AppImage`, then run it (on NixOS through `appimage-run`). Or the tarball: extract, then `./lighter shell install`. | `lighter shell uninstall`, then delete the file or folder |
| Alpine and other musl systems, glibc older than 2.28, container hosts | `docker load -i lighter-<ver>-oci-amd64.tar` (or `podman load`), then `docker run … localhost/lighter:<ver>` | `docker rmi localhost/lighter:<ver>` |

A desktop's graphical installer may also open a downloaded `.deb` or `.rpm` on double-click; which
ones accept unsigned local packages is UNVERIFIED, so INSTALL.md leads with the commands.

---

## 5. Build and release pipeline

### 5.1 xtask commands

Outputs go under `<target-dir>`, cargo's target directory. Local runs set
`CARGO_TARGET_DIR=E:\Scratch\Lighter\target` and `LIGHTER_DEPS_CACHE=E:\Scratch\Lighter\deps`, so
every generated file lands under `E:\Scratch\Lighter\`. Existing commands keep their behaviour
except `sign` (below): `fetch-deps`, `fonts`, `dist`, `license-check`, `sbom`, `checksums`,
`bench`, `size-check`.

| Command | Inputs | Outputs | Host | Module (owner) |
|---|---|---|---|---|
| `sign [--target T]…` (changed) | `<target-dir>/dist/<T>/` | Windows: packs `Lighter.ShellExtension.msix` with MakeAppx and leaves it unsigned (§4.1.3); Authenticode only when `LIGHTER_SIGN_PFX` is set, for local or private-CA use, never in CI; the automatic development-certificate signing is removed. macOS: ad-hoc inside-out signing per §4.2.1. Hashes in the SBOMs and `SHA256SUMS` are refreshed as today. | the target's OS | `xtask/src/sign/mod.rs` (W0), `sign/windows.rs` (W5), `sign/macos.rs` (W6) |
| `package-windows [--target T]… [--format msi\|zip]…` | `dist/<T>/` after `sign` | `packages/<ver>/windows/Lighter-<ver>-<arch>.msi`, `…-machine.mst`, `…-portable.zip` | Windows | `xtask/src/package_windows.rs` (W5) |
| `package-macos [--format app\|dmg\|tar]…` | `dist/aarch64-apple-darwin/`, `dist/x86_64-apple-darwin/` | `packages/<ver>/macos/Lighter.app` (staging), `Lighter-<ver>-universal.dmg`, `lighter-<ver>-macos-universal.tar.xz` | macOS | `xtask/src/package_macos.rs` (W6) |
| `package-linux [--target T]… [--format tar\|deb\|rpm\|appimage]…` | `dist/<T>/`; rpmbuild and mksquashfs on PATH for those formats | `packages/<ver>/linux/` files named per §2.3 | Linux (tar and deb on any host) | `xtask/src/package_linux.rs` (W7) |
| `package-oci` | `packages/<ver>/linux/*.tar.xz` | `packages/<ver>/oci/lighter-<ver>-oci-{amd64,arm64}.tar` | Linux with cached base layers | `xtask/src/package_oci.rs` (W8) |
| `audit (--dist <dir> \| --package <file>)` | binaries or packages | report; non-zero exit on violation (§5.6) | any | `xtask/src/audit.rs` (W0) |
| `verify-install --artifact <file> [--mode user\|machine] [--previous <file>] [--fixtures <dir>]` | one artifact | V0–V6 report in `packages/<ver>/verify/<artifact>.json` | the artifact's OS | `xtask/src/verify.rs` dispatches to `package_*::verify` (W0 dispatcher, packaging workstreams for the bodies) |
| `release [--in <dir>]… [--offline-bundles] [--source]` | every package dir | `packages/<ver>/release/`: artifacts, `SHA256SUMS`, `<artifact>.cdx.json`, source tarballs, offline bundles | any (Linux in CI) | `xtask/src/release.rs` (W0) |

Common rules for all package commands (W0's `xtask/src/package/mod.rs`): version from
`Workspace`; naming helpers that implement §2.3 exactly (there is no `-unsigned` variant: unsigned
is the normal release); `SOURCE_DATE_EPOCH` = the commit time; every package is written to
`*.part` and renamed when complete; the scratch directory `<target-dir>/xtask/<command>/` is
removed on success.

### 5.2 Registering the commands without two workstreams editing `main.rs`

`xtask/src/main.rs` and `xtask/src/lib.rs` are being edited by workflow wf_5f3ec65f right now.

1. **W0 waits** until that workflow's xtask changes have landed. Nobody else in Phase 3 edits
   `main.rs`, `lib.rs` or `xtask/Cargo.toml`.
2. **W0 makes one commit that registers everything:** every `Command` variant from §5.1, every
   `pub mod` line, every new xtask dependency (`object` for the audit, `plist`, an `ar` writer; tar
   is already present), and stub modules `package_windows.rs`, `package_macos.rs`,
   `package_linux.rs`, `package_oci.rs`, `audit.rs`, `verify.rs`, `release.rs`. Each stub has the
   final clap `Args` and a `run` that fails with `"<command>: implemented by workstream Wn
   (docs/DISTRIBUTION.md §9)"`, and declares the `pub fn verify(...)` signature that `verify.rs`
   calls.
3. **After that commit, each stub file and its subdirectory belong to exactly one workstream**
   (§9). A workstream that needs a new crate dependency or a new flag on the shared `Command` asks
   W0, which owns the three shared files.
4. **Exit criterion:** `rg "implemented by workstream" xtask/` returns nothing, `cargo xtask
   --help` lists every command, and `cargo test -p xtask` passes, including the existing
   `the_command_line_is_consistent`.

### 5.3 Deps cache flow

1. **Lock.** `packaging/deps.lock.toml` pins every downloaded input by URL and sha256: the tools,
   fonts and existing build tools, plus, in Phase 3, WiX 6 (replacing 5.0.2), the AppImage type2
   runtime per architecture, the distroless base digest, the static qpdf builds for Linux and
   macOS, NASM for the `manylinux_2_28_x86_64` container and the `macos-15` runner building the
   `x86_64-apple-darwin` slice (the exact nasm.us artifact per host is UNVERIFIED; the fallback is
   `dnf install nasm` in the container with its version logged), and BtbN `gpl-shared` for Windows
   if D7 is accepted.
2. `lockhash` = the first 12 hex characters of `sha256(deps.lock.toml)`.
3. **`deps.yml`** (W1) runs on manual dispatch, on lock changes on `main`, and as a reusable
   workflow (`on: workflow_call`, input `lockhash`) that `release.yml` calls: `cargo xtask
   fetch-deps --all-targets --fonts`, then uploads every cache file to the pre-release
   `deps-<lockhash>`, which is never marked latest. It uses only `GITHUB_TOKEN`.
4. **From-source tools** (static qpdf, and ffmpeg if D8 says so): built by `deps.yml` from recipes
   in `packaging/deps/<tool>/`, uploaded to `toolsrc-<recipe-hash>`, recorded in the lock through
   a pull request, then consumed like any pinned archive.
5. **In every CI job:** `actions/cache` with key `deps-${{ runner.os }}-${{ matrix.target
   }}-<lockhash>` and path `${{ runner.temp }}/lighter-deps`; `LIGHTER_DEPS_CACHE` = that path;
   `LIGHTER_DEPS_MIRROR=https://github.com/<owner>/lighter/releases/download/deps-<lockhash>`;
   `cargo xtask fetch-deps --target <T>`, the only networked step (hashes are verified whatever the
   source); everything after it runs offline (`fetch-deps --offline` can assert it).
6. **Offline source builds:** extract `lighter-<ver>-src.tar.xz` (vendored crates), point
   `LIGHTER_DEPS_MIRROR` at a local copy of the `deps-<lockhash>` assets, run `cargo xtask
   fetch-deps`, then the normal commands.

### 5.4 `.github/workflows/ci.yml` (W10)

Triggers: `push` to `main`, `pull_request`. One concurrency group per ref; superseded runs are
cancelled. Third-party actions are pinned by commit SHA. `permissions: contents: read`. No secrets.

| Job | Runner | Steps |
|---|---|---|
| `lint` | `ubuntu-24.04` | `cargo fmt --check`; `cargo clippy --workspace --all-targets --locked -- -D warnings`; `cargo xtask license-check --locked`; `actionlint`; deps-lock schema check |
| `test` | matrix: `windows-2025` (x86_64-pc-windows-msvc), `windows-11-arm` (aarch64-pc-windows-msvc), `ubuntu-24.04`, `ubuntu-24.04-arm`, `macos-15` (arm64), `macos-15-intel` | `rustup target add`, then `cargo test --workspace --locked` |
| `package-smoke` | only when `packaging/**`, `xtask/**`, `crates/lighter-shell-win/**` or `.github/**` change; `windows-2025`, `ubuntu-24.04` (manylinux container), `macos-15` | deps cache, `dist`, `sign`, `package-*`, `audit`, `verify-install` for the MSI (user and machine), deb in `debian:12`, rpm in `almalinux:8`, AppImage, DMG |

### 5.5 `.github/workflows/release.yml` (W10)

Triggers:
- a tag push matching `v[0-9]+.[0-9]+.[0-9]+*`; the tag must equal `v` + the `Cargo.toml`
  version;
- `workflow_dispatch` on `main` (the "Run workflow" button) with input `dry_run` (default
  `false`). Not a dry run: the workflow creates the tag `v<Cargo.toml version>` at the dispatched
  commit (refusing if it exists) and publishes; a tag pushed with `GITHUB_TOKEN` does not start
  the workflow a second time. A dry run builds and verifies everything, keeps the files as
  workflow artifacts, and creates no tag or release.

No environments, no approvals, no secrets: the only credential is `GITHUB_TOKEN`. Default
`permissions: contents: read`; only the `release` job gets `contents: write`, `id-token: write`
and `attestations: write`. One concurrency group per version.

| Job | Runner | Needs | What it does |
|---|---|---|---|
| `prepare` | `ubuntu-24.04` | | Checks the tag or version; computes `lockhash`; makes sure `deps-<lockhash>` exists (otherwise calls `deps.yml`); outputs the matrix. |
| `windows-build` | `windows-2025` (x86_64-pc-windows-msvc), `windows-11-arm` (aarch64-pc-windows-msvc) | prepare | fetch-deps, `dist --locked --target T`, upload `dist-windows-<arch>`. |
| `windows-package` | `windows-2025` | windows-build | Downloads both dists; `sign --target` both (packs the unsigned MSIX); `package-windows --target` both (WiX builds the arm64 MSI on the x64 host); `audit`; upload `windows`. |
| `macos` | `macos-15` | prepare | fetch-deps for both Apple targets, `dist` both, `sign` (ad-hoc), `package-macos --format app,dmg,tar`, `audit`, upload `macos`. |
| `linux` | `ubuntu-24.04` and `ubuntu-24.04-arm`, container `quay.io/pypa/manylinux_2_28_{x86_64,aarch64}` | prepare | Installs `rpm-build`, `squashfs-tools` and (x86_64) `nasm` with dnf, and the pinned Rust toolchain through rustup; fetch-deps, `dist`, `package-linux --format tar,deb,rpm,appimage`, `audit`, upload `linux-<arch>`. |
| `oci` | `ubuntu-24.04` | linux | `package-oci` for both architectures; upload. |
| `verify-windows` | `windows-2025`, `windows-2022`, `windows-11-arm` | windows-package | `verify-install` for the MSI (user, machine, `.mst`) and the zip. |
| `verify-macos` | `macos-15`, `macos-26`, `macos-15-intel`, `macos-26-intel` | macos | `verify-install` for the DMG and the CLI tarball. |
| `verify-linux` | `ubuntu-24.04`, `ubuntu-24.04-arm`; containers from §4.3.2 | linux, oci | `verify-install` for the tarball, deb, rpm, AppImage and the OCI tars. |
| `release` | `ubuntu-24.04` | all `verify-*` | `cargo xtask release --offline-bundles --source`; on a public repository, `actions/attest` (pinned by SHA) over every asset, saving the bundle as `lighter-<ver>.attestation.jsonl`; skipped with a notice on a private one. Not on a dry run: create a draft GitHub Release, upload every asset, then publish it, marked pre-release for `-rc.N` versions and latest otherwise. |

`repro.yml` (W10, weekly, `ubuntu-24.04`) rebuilds the last release's Linux tarball and deb and
diffs them. It reports only.

### 5.6 Binary and package audit (`cargo xtask audit`, W0)

The audit runs after `dist`, after `sign` and after every package command. It fails on:
- **ELF:** a `GLIBC_` version above 2.28 or a `GLIBCXX_` version above 3.4.25; a DT_NEEDED outside
  the allowlist (`libc.so.6`, `libm.so.6`, `libgcc_s.so.1`, `libdl.so.2`, `libpthread.so.0`,
  `librt.so.1`, `ld-linux-*.so.*`); an RPATH or RUNPATH; an executable stack; on aarch64, a LOAD
  segment alignment below `0x10000`.
- **Mach-O:** a missing arm64 or x86_64 slice; an `LC_BUILD_VERSION` `minos` above
  `LSMinimumSystemVersion`; a dylib loaded from outside `/usr/lib` and `/System`; a file without a
  valid signature or without the hardened-runtime flag after `sign`; entitlements on anything other
  than `lighter` and `lighter-app`.
- **PE:** the wrong machine type (every PE in the arm64 packages must be ARM64); a missing
  VERSIONINFO or manifest in any of our executables; a dependency on `VCRUNTIME*`/`MSVCP*` in any of
  our executables (qpdf's folder carries its own Microsoft runtime DLLs, which is allowed); an
  identity manifest in `lighter.exe` whose publisher differs from the MSIX `Publisher` or from
  `CN=The Lighter Authors`; an MSIX that carries a signature (`AppxSignature.p7x`).
- **Size:** reports every package's size; the CLI budget from spec §1 is checked by `size-check`.

### 5.7 Checksums, SBOMs, provenance, source, offline bundles

- **`SHA256SUMS`** covers every release asset in `sha256sum` format. It proves integrity against
  the release page, not authorship.
- **SBOMs:** `<artifact>.cdx.json` (CycloneDX 1.5, as `xtask sbom` writes today) for every
  artifact, merging the per-executable SBOMs with components for the bundled tools (name, version,
  license, sha256, source URL) and the package's own hashes.
- **Provenance:** GitHub artifact attestations sign, through the workflow's OIDC identity and
  Sigstore, which repository, workflow and commit built each file. They need no secret and are
  free for public repositories on every current plan; private repositories need GitHub Enterprise
  Cloud [S29]. Hence: **public repository only** (D1). Users run `gh attestation verify <file>
  --repo <owner>/lighter`. Offline, they verify against the shipped
  `lighter-<ver>.attestation.jsonl` with `--bundle` and `--custom-trusted-root trusted_root.jsonl`,
  where the trusted root comes from `gh attestation trusted-root` on a connected machine, never from
  the release itself [S30]. Whether one attestation over many subjects verifies per file with
  `--bundle` is UNVERIFIED; the fallback is one bundle per asset.
- **Immutable releases** (D2) lock the assets and the tag once published and add a release
  attestation [S31]; the draft-upload-publish order in §5.5 is what they require.
- **Reproducibility:** `SOURCE_DATE_EPOCH`, `--remap-path-prefix` for the workspace and cargo home,
  `/Brepro` on MSVC (UNVERIFIED with lld-link and rustc), sorted archive entries; the weekly job
  checks the Linux tarball and deb.
- **Source:** `lighter-<ver>-src.tar.xz` is `git archive` plus `cargo vendor` plus a
  `.cargo/config.toml` pointing at `vendor/`. `lighter-<ver>-third-party-src.tar.xz` is the GPLv3
  §6 corresponding source for what we distribute in object form: the FFmpeg source at the pinned
  commit; the BtbN FFmpeg-Builds scripts at the pinned autobuild and the source of every library
  they statically link; the Martin Riedl build scripts and sources; qpdf (Apache-2.0, included for
  convenience). libimagequant (GPL-3.0) is in the vendored crates. W1 produces this tarball. A
  release without it is blocked, because it would not comply with the GPL. GPLv3 §6(d) also asks
  for clear directions next to the object code, so `THIRD_PARTY_NOTICES.txt` gets a "Corresponding
  source" section naming both source assets of the same release (W1, `xtask/src/notices.rs`); that
  text travels inside every artifact.
- **Offline bundles:** stored, uncompressed containers (the payloads are already compressed), each
  with `INSTALL-OFFLINE.txt` (the §6.2 instructions), `SHA256SUMS` and the attestation bundle:
  - `-offline-windows.zip`: both MSIs, both `.mst`, both zips, SBOMs;
  - `-offline-macos.zip`: the DMG, the CLI tarball, SBOMs;
  - `-offline-linux-<arch>.tar`: the tarball, deb, rpm, AppImage, the OCI tar for that
    architecture, SBOMs.

  Each must stay under 2 GiB [S20]; `release` fails if one is larger, and the fix is to drop the
  OCI tar from the bundle (it stays a separate asset).

---

## 6. What the owner does, and what users see

### 6.1 The owner

The project lives at [416rehman/Lighter](https://github.com/416rehman/Lighter).
See [Building and releasing Lighter](RELEASING.md) for the Windows x64 release procedure
and the separate workflow for a full distribution.

Optional one-time choices are in §8 (D2 immutable releases, D3 WiX EULA when WiX 6 support ends).

### 6.2 First run, per OS (what README.md and docs/INSTALL.md say)

Each OS section starts with which file to download and ends with how to verify it (`sha256sum`
against `SHA256SUMS`; `gh attestation verify` on a public repository).

**Windows, MSI:**
1. Download `Lighter-<ver>-x64.msi`, or `-arm64.msi` on Windows on Arm (Settings → System → About →
   System type).
2. The browser may warn that the file is not commonly downloaded; keep it. The exact wording varies
   by browser and version (UNVERIFIED; §6.3).
3. Open it. "Windows protected your PC" appears: choose "More info", check that the file name is
   the one you downloaded, then "Run anyway" [S8]. This happens once per new version.
4. "Install" installs for your account without administrator rights. "Advanced" → all users asks
   for an administrator, and Windows shows the publisher as unknown.
5. Right-click a supported file or folder → "Make Lighter". Unsupported-only selections hide the command. On Windows 11 it is in the top-level menu; on Windows 10,
   and if the top-level entry could not be set up, it is in the classic menu ("Show more options"
   on Windows 11); `lighter shell status` says which and why.
6. If Windows says Smart App Control blocked Lighter: Lighter cannot run while Smart App Control is
   on, and Windows has no per-app exception [S10]. Turning Smart App Control off is a system-wide
   security decision that INSTALL.md describes but does not recommend; it can be turned back on
   later on current Windows versions unless optional diagnostic data is off [S10].

**Windows, zip:** before extracting, right-click the zip → Properties → "Unblock", or run
`Unblock-File .\Lighter-<ver>-x64-portable.zip`; this removes the downloaded-from-the-internet mark
so the extracted files do not each prompt [S12]. Which extractors copy the mark to every extracted
file varies (UNVERIFIED per tool), so INSTALL.md always says to unblock first. Extract anywhere,
then run `lighter shell install` from that folder.

**macOS, DMG:**
1. Open the DMG and drag Lighter to Applications (or to `~/Applications`).
2. Open Lighter. macOS says it cannot verify the app; click "Done", not the button that moves it
   to the Trash.
3. Open System Settings → Privacy & Security, scroll to Security, click "Open Anyway", confirm, and
   click "Open" [S16]. Control-click → Open does not work on macOS 15 and later [S15]; on 12 to 14
   it does.
4. Or, in Terminal: `xattr -dr com.apple.quarantine /Applications/Lighter.app`.
5. Each update repeats the approval (steps 2 and 3, or step 4), and macOS may ask again for access
   to Documents, Desktop or Downloads (§4.2.4).

**macOS, CLI tarball:** `curl -LO https://github.com/<owner>/lighter/releases/download/v<ver>/lighter-<ver>-macos-universal.tar.xz`,
`tar -xf lighter-<ver>-macos-universal.tar.xz`, then `./lighter-<ver>-macos-universal/lighter
shell install`. If the file came from a browser, first run `xattr -d com.apple.quarantine` on it.

**Linux:** the §4.3.7 table. The AppImage needs the executable bit (Files → Properties →
"Executable as Program", or `chmod +x`); without FUSE, run it with `--appimage-extract-and-run`.

### 6.3 Checks CI cannot automate

These are not owner duties and not release gates. They are listed in `docs/RELEASING.md` (W11)
and recorded there with the date and machine whenever someone with the hardware runs them:
- A real Mac on macOS 15 or later: the "Open Anyway" path; that the workers and bundled tools run
  after approval (quarantined helpers, §4.2.4); the Finder Services entry and the Quick Action;
  notifications with Undo/Open; whether privacy prompts return after an update; a launch on macOS
  12 if a machine is available.
- Windows: the SmartScreen and browser download prompts as worded today, and that the files the
  MSI installs start without one; logon registration of a provisioned package on a second account; the Windows 10 legacy menu on a real 1809 (17763)
  machine; the local-certificate step on a default Windows 11 with Microsoft Defender (no
  detection, §4.1.3).
- Narrator through install, first run and one conversion; VoiceOver the same; Orca on GNOME.
- Fedora with SELinux enforcing: `lighter-serve.service` and one GUI conversion.

---

## 7. Who is still left out, and why

| Who | Why | What they can do |
|---|---|---|
| PCs with Smart App Control on (enforcement mode) | It blocks unsigned code without cloud reputation and has no per-app exception [S9, S10]. Lighter, its workers and its shell DLL are unsigned. | Turn Smart App Control off (their decision, §6.2), or use the OCI image under WSL2 or Docker for the CLI. |
| Anyone whose policy requires signed software | No publisher signature exists: WDAC or AppLocker publisher rules, AppLocker's default MSI rule for standard users, SmartScreen with "Run anyway" disabled by policy [S8], macOS with the Gatekeeper override disabled by MDM [S18], rpm systems with `localpkg_gpgcheck=1` or a policy against `--nosignature`. | IT deploys with hash or path rules, or removes the quarantine attribute during deployment. Otherwise none. |
| Users who expect winget, Scoop, Chocolatey, the Microsoft Store, Homebrew, the Mac App Store, AUR, Flathub, Snap, Nix or an APT/DNF repository | Owner decision (§2.1, §2.4). | Download from the release page. Nothing updates automatically; `lighter update` prints the next step. |
| Windows in S mode, Windows 11 SE | Only Store apps run, and there is no Store listing. | Leave S mode (free, one way). |
| Windows 7, 8 and 8.1; Windows 10 before 1809 | Rust's MSVC targets need Windows 10; 17763 is the floor (§1). | Nothing supported. |
| Windows Server 2016 and Windows 10 LTSB 2016 (build 14393) | Below the floor; Server 2016 extended support ends 2027-01-13, with paid ESU to 2030-01-08 [S14]. Lighter probably runs there, but nothing tests it. | Nothing supported. |
| Standard users on AppLocker or WDAC machines without a rule for Lighter | Default rules let standard users run programs only from `%ProgramFiles%` and `%WINDIR%`; per-user installs and the zip land in the profile. | IT deploys per machine (§4.1.5). |
| Windows x86 (32-bit), Windows on ARM32 | Not built. | Nothing supported. |
| Users who need a language other than English | UI, installer dialogs and docs are English only. | None yet. |
| Third-party Windows file managers (Directory Opus, Total Commander, Files) | They show the classic shell menu, which includes our legacy verbs; UNVERIFIED for each. | The CLI and drag-to-window. |
| macOS 11 and earlier | Deployment target 12.0. | Nothing supported. |
| Intel Macs after Apple drops macOS 26 security updates | Apple's last Intel release is macOS 26 [S19]. | The last release with an x86_64 slice keeps working. |
| macOS 12 to 14 users who hit a bug | Built for and audited, but no hosted runner runs them. | Report it. |
| glibc before 2.28 (CentOS/RHEL 7, Amazon Linux 2, Debian 9, Ubuntu 18.04) | `manylinux_2_28` floor. | The OCI image on Docker or Podman. |
| musl distros (Alpine, Void-musl, Chimera) | glibc binaries; gcompat is UNVERIFIED. | The OCI image. |
| armv7/armhf (Raspberry Pi OS 32-bit), riscv64, ppc64le, s390x, loongarch64, i686 | Not built. | Build from the source tarball (unsupported). |
| FreeBSD and other BSDs, illumos, Haiku | Not targeted by spec §1. | None. |
| People who have the unrelated `lighter` package installed | Both install `/usr/bin/lighter`; `Conflicts: lighter`. | AppImage, tarball or OCI. |
| Users of `apt install lighter` or `dnf install lighter` who expect our app | Debian's and Ubuntu's `lighter` is a different program [S4]. | INSTALL.md says `lighter-app` and the file name everywhere. |
| Flatpak-only systems | No Flatpak is shipped (§2.4). | The AppImage, which needs no installation. |
| Snap-only systems (Ubuntu Core) | No Snap. | The OCI image through the Docker snap. |
| Users who want Lighter from their distro's repositories | Distro policies need source builds with system codecs and often exclude patent-encumbered encoders. | Up to distro maintainers, through `system-codecs`. |
| Thunar, Nautilus Scripts and COSMIC users after `apt remove` or `dnf remove` | Per-user entries created at login or first launch cannot be removed by root package operations. The entries stay and fail when clicked (Nemo hides its entry through `Dependencies=`). | Run `lighter shell uninstall` before removing. The docs say so. |
| PCManFM (GTK), Caja and COSMIC Files context menus | Whether they read `file-manager/actions` entries is UNVERIFIED. | "Open With" and the CLI. |
| Users of a private fork or private repository | Attestations need a public repository or GitHub Enterprise Cloud [S29]. | `SHA256SUMS` only. |
| Every user, until the GPL corresponding-source tarball exists | Releases are blocked (§5.7). | |

---

## 8. Open decisions for the owner

- **D1. Public repository?** Recommended: public. It makes artifact attestations free [S29] and
  gives the `windows-11-arm` and `ubuntu-24.04-arm` runners 4 vCPUs at no cost; private
  repositories get 2 vCPUs billed against included minutes [S1] and no attestations, and the
  workflow skips that step.
- **D2. Immutable releases?** One repository setting. Assets and the tag cannot change after
  publishing, and GitHub adds a release attestation [S31]. Recommended: on, since nothing else
  signs the files.
- **D3. WiX after 2027-02-05.** WiX 6 needs no EULA and gets security fixes until 2027-02-05. After
  that, either accept the WiX 7 Open Source Maintenance Fee EULA (`-acceptEula wix7`; no account;
  the fee applies only to revenue-generating use above US$10,000 a year [S3]) or keep building with
  an unsupported WiX 6. Recommended: WiX 7, once the owner has read and accepted the EULA; it is a
  legal act only the owner can take. Until then nothing changes.
- **D4. Linux package name.** Recommended: `lighter-app`, matching the GitHub org. Any name other
  than `lighter` works.
- **D5. Reverse-DNS identity.** `io.github.lighter-app.lighter` on macOS and
  `io.github.lighter_app.lighter` on Linux, or an owned domain. Decide before 1.0; these never
  change afterwards. W2's identity commit uses the recommended value and is repeated before 1.0 if
  the owner picks a domain.
- **D6. macOS floor if a bundled tool's `minos` exceeds 12.0:** rebuild the tool from source, or
  raise the floor.
- **D7. Windows ffmpeg:** keep the static GPL build, or switch to BtbN `gpl-shared` (about half the
  size, because ffmpeg and ffprobe share DLLs). Switch only if the Job Object and Low-IL sandbox
  tests pass with the DLLs.
- **D8. Build ffmpeg ourselves?** Our own build makes the GPL corresponding source trivial and
  allows trimming encoders. Recommended: start by collecting BtbN's sources (§5.7), then move to our
  own build.
- **D9. Keep the x86_64 macOS slice** until Apple's macOS 26 security updates end (recommended), or
  drop it earlier.
- **D10. ARM64 Windows asm** (rav1e/rav1d `.S` files): build them with clang (recommended; LLVM is
  on the Windows images), or disable asm for that target at a speed cost.
- **D11. Contact address in the `.deb` `Maintainer` field**, which Debian's format requires.
  Default with no setup: the owner account's GitHub no-reply address
  (`<id>+<owner>@users.noreply.github.com`, filled in by CI from `github.repository_owner_id`;
  whether such an address exists for an organization is UNVERIFIED), with bug reports pointed at
  the issue tracker through `Bugs:`. Or any real address the owner wants to publish.

---

## 9. Phase 3 implementation breakdown

The rules:
- **Disjoint ownership.** Each path is owned by exactly one workstream at a time. "After X" means
  the workstream starts only when the named running workflow has landed its edits to those paths.
- **Shared xtask files have one owner.** `xtask/src/main.rs`, `xtask/src/lib.rs` and
  `xtask/Cargo.toml` belong to W0 alone (§5.2).
- **Crate files** belong to their workstream only after the current crate workflows (wf_3a59cedf
  for the UI and desktop, wf_5f3ec65f for the server, Nautilus, contracts and xtask) have landed.
- **The desktop-ID rename is one atomic commit** (W2's identity commit, §3).

| WS | Name | Owns (writes only these) | Depends on | Deliverables | Verify | Build host |
|---|---|---|---|---|---|---|
| W0 | release-core | `xtask/src/main.rs`, `xtask/src/lib.rs`, `xtask/Cargo.toml`, `xtask/src/package/**`, `xtask/src/audit.rs`, `xtask/src/verify.rs`, `xtask/src/release.rs`, `xtask/src/sign/mod.rs`, `xtask/fixtures/**` (new); creates the stub files that W5 to W8 then own | wf_5f3ec65f landed | Registration commit (§5.2); naming and version helpers without `-unsigned`; `sign/mod.rs` dispatch with no secret handling; `audit` (§5.6); the `verify-install` dispatcher and the conversion fixtures; `release` (SHA256SUMS, per-artifact SBOM merge, source and third-party-source assembly hooks, offline bundles with the attestation bundle, 2 GiB check) | `cargo test -p xtask`; `cargo xtask --help`; `audit` passes on current dist trees and fails on a planted GLIBC_2.34 binary and on a signed MSIX; `release` on fixture packages produces a correct `SHA256SUMS` | `windows-2025`, `ubuntu-24.04` |
| W1 | deps-pipeline | `packaging/deps.lock.toml`, `packaging/deps/**`, `xtask/src/fetch.rs`, `xtask/src/lock.rs`, `xtask/src/cache.rs`, `xtask/src/tools.rs`, `xtask/src/notices.rs`, `.github/workflows/deps.yml` | wf_5f3ec65f landed | §5.3 pins (WiX 6, AppImage runtime, distroless digest, static qpdf, NASM); static qpdf recipes for Linux (manylinux_2_28) and macOS (12.0); the `deps-<lockhash>` mirror release; `deps.yml` callable as a reusable workflow; the third-party corresponding-source tarball and the "Corresponding source" section of `THIRD_PARTY_NOTICES.txt` (§5.7); the D7 switch behind a lock change | `fetch-deps --all-targets` from the mirror only (upstream blocked); `audit` shows qpdf at GLIBC ≤ 2.28 and minos ≤ 12.0; the third-party source tarball builds qpdf | `ubuntu-24.04`, `macos-15` |
| W2 | product-reach-core | `crates/lighter-core/src/tools.rs`, `crates/lighter-core/Cargo.toml`, `crates/lighter-cli/src/main.rs`, `crates/lighter-cli/src/cli.rs`, `crates/lighter-cli/src/update.rs` (new), `crates/lighter-cli/Cargo.toml`, `crates/lighter-cli/src/shell/{mod,linux,macos}.rs`, `crates/lighter-cli/src/toast/linux.rs`, `crates/lighter-shell-nautilus/src/{menu,module}.rs`, `crates/lighter-shell-nautilus/tests/packaging.rs`, `packaging/linux/share/**`, `packaging/linux/thunar/**`; and `crates/lighter-cli/src/shell/win.rs` for the contract commit only, after which W3 owns it | wf_5f3ec65f and wf_3a59cedf landed | (1) **Contract commit, first:** `shell install\|uninstall` flags `--quiet`, `--all-users`, `--if-missing`; a `ShellOptions` value passed to every platform's `install`/`uninstall`; the opt-out record for `--if-missing`; `lighter update` registered. (2) The `Helpers` tool root; `system-codecs` forwarded from lighter-cli; `shell install` detects `APPIMAGE`; Nautilus Scripts fallback; file-manager/actions and contractor entries; Nemo `Dependencies` rule; `lighter update` (offline: the release URL plus the file and command for the recorded `LIGHTER_CHANNEL`, §3). (3) **Identity commit**, atomic (§3) | `cargo test -p lighter-core -p lighter-cli -p lighter-shell-nautilus`; Linux container test of `shell install`/`uninstall` in AppImage and tarball modes; `--if-missing` writes nothing after an uninstall | `ubuntu-24.04`, `macos-15` |
| W3 | windows-shell | `crates/lighter-shell-win/src/win/{deploy,install,legacy,registry,tools,mod}.rs`, `crates/lighter-shell-win/src/win/local_sign.rs` (new), `crates/lighter-shell-win/src/lib.rs`, `crates/lighter-shell-win/Cargo.toml`, `crates/lighter-shell-win/tests/**`, `crates/lighter-cli/src/shell/win.rs` (after W2's contract commit), `packaging/windows/sparse/README.md` | W2's contract commit; wf_5f3ec65f landed | Windows behaviour behind W2's flags (§4.1.1 CLI contract): `--quiet`, `--all-users` (stage, provision, HKLM; refuses a user-writable install directory), `--if-missing`, machine-aware per-user registration, exit codes 0 and 1, installer-owned values respected, unregister then delete-on-reboot; **local signing per §4.1.3** (ephemeral key, `CertCreateSelfSignCertificate`, `SignerSignEx2`, TrustedPeople per scope, thumbprints in the state key, removal on uninstall and upgrade, legacy fallback with the reason in `shell status`); the README updated to match | `cargo test -p lighter-shell-win`; on `windows-2025` and `windows-11-arm`: `shell install` as a standard user registers the package with CurrentUser trust only; as admin, `shell install --all-users`, `Get-AppxProvisionedPackage`, `shell uninstall --all-users`; afterwards no package, no marker certificate, no key | `windows-2025`, `windows-11-arm` |
| W4 | windows-resources | `crates/lighter-cli/build.rs`, `crates/lighter-cli/build/winres.rs` (new), `crates/lighter-ui/build.rs` (new), `crates/lighter-worker/build.rs` (new), `crates/lighter-worker-gpl/build.rs` (new), `crates/lighter-worker/Cargo.toml`, `crates/lighter-worker-gpl/Cargo.toml` | wf_3a59cedf and wf_5f3ec65f landed | Moves `lighter-cli/build.rs`'s `.res` writer into `build/winres.rs`, which the other build scripts include with `#[path = "../lighter-cli/build/winres.rs"]`; VERSIONINFO (`CompanyName` "The Lighter Authors"), application manifest (supportedOS, long paths, UTF-8) and icon for `lighter-app.exe` and the workers; `system-codecs` forwarding in the worker crates | `audit` PE checks pass; Explorer Properties shows the version; `cargo build -p lighter-cli` output unchanged | `windows-2025` |
| W5 | windows-packaging | `packaging/windows/wix/**`, `xtask/src/package_windows.rs`, `xtask/src/package_windows/**`, `xtask/src/sign/windows.rs` | W0, W1 (WiX 6 pin); W3 for green verification | `sign/windows.rs`: pack the MSIX unsigned, Authenticode only with `LIGHTER_SIGN_PFX`, development-certificate auto-signing removed; `Lighter.wxs` per §4.1.1 (Manufacturer, custom actions, launch conditions); `LICENSE.rtf`; MSI, `.mst` and zip for both architectures on the x64 host; ICE validation; `package_windows::verify` (V0–V6 for MSI and zip, including certificate stores) | `verify-install` user, machine and `.mst` on `windows-2025`, `windows-2022` and `windows-11-arm`; ICE clean | `windows-2025` (packaging), `windows-11-arm` (verify) |
| W6 | macos-packaging | `packaging/macos/**`, `xtask/src/package_macos.rs`, `xtask/src/package_macos/**`, `xtask/src/sign/macos.rs` | W0, W1, W2, W9 | `sign/macos.rs`: ad-hoc inside-out signing with the hardened runtime and the two entitlements; Developer ID, keychain and notarization code removed; `Info.plist` template, lipo, bundle assembly, DMG, CLI tarball with README, `uninstall.sh`, `package_macos::verify` | `verify-install` on `macos-15`, `macos-26`, `macos-15-intel`, `macos-26-intel`, including a Wasm plugin conversion under the signed bundle | `macos-15` |
| W7 | linux-packaging | `packaging/linux/**` except `packaging/linux/share/**` and `packaging/linux/thunar/**` (W2's, because the CLI embeds them); new files under `packaging/linux/{deb,rpm,appimage,system}/`; `xtask/src/package_linux.rs`, `xtask/src/package_linux/**` | W0, W1, W2 (identity commit) | Tarball, deb writer (`Maintainer` per D11, `Bugs:`), rpm spec (unsigned), AppImage; the XFCE autostart entry and the hardened `lighter-serve.service` units under `system/`; `package_linux::verify` with the container matrix and the exact §4.3.7 commands | `verify-install` on every §4.3.2 image, both architectures; lintian and rpmlint clean; `systemctl start lighter-serve` and `curl` on the host runner | `ubuntu-24.04`, `ubuntu-24.04-arm` |
| W8 | oci-image | `packaging/oci/**`, `xtask/src/package_oci.rs` | W0, W7 | Copy-only Dockerfile (§4.3.6), per-architecture docker-archive tars named `localhost/lighter:<ver>`, labels | `docker load` of each tar, then `docker run --network none --user` conversions on amd64 and arm64; `serve` refuses to start without a token; worker sandbox status reported | `ubuntu-24.04`, `ubuntu-24.04-arm` |
| W9 | product-reach-ui | `crates/lighter-ui/src/render.rs`, `crates/lighter-ui/src/app.rs`, `crates/lighter-ui/src/main.rs`, `crates/lighter-ui/src/platform/{macos,linux,windows}.rs`, `crates/lighter-ui/Cargo.toml` | wf_3a59cedf landed; W2 (identity commit) | Hardware and CPU rendering with device-loss recovery; `--self-test`; winit `app_id`/`WM_CLASS` = the W2 identity; `system-codecs` forwarding; macOS `makeLighter` Services handler, `openURLs` Dock drop, "Install Command Line Tool…", the "Move to Applications" offer (§4.2.2), and the quarantine fallback of §4.2.4 if the manual check shows it is needed; first-launch per-user registration on Linux (`lighter shell install --quiet --if-missing`) | `lighter-app --self-test` under Xvfb, on `windows-2025` (CPU and WARP) and on `macos-15` | all |
| W10 | ci-release-workflows | `.github/workflows/ci.yml`, `.github/workflows/release.yml`, `.github/workflows/verify.yml` (reusable), `.github/workflows/repro.yml`, `.github/actions/**` | W0 (command names), W1 (`deps.yml` as `workflow_call`); green runs need W3 and W5 to W8 | §5.4 and §5.5 exactly: runner labels, tag and dispatch triggers, dry run, per-job permissions, no environments and no secrets, caches, SHA-pinned actions, attestations on public repositories only, draft-upload-publish; the weekly reproducibility job | `actionlint`; a `workflow_dispatch` dry run of `release.yml` produces every §2.3 artifact and creates no tag or release; a test tag on a fork publishes a complete release | `ubuntu-24.04` |
| W11 | user-docs | `README.md` (new, repository root), `docs/INSTALL.md`, `docs/ENTERPRISE.md`, `docs/RELEASING.md`, `docs/DISTRIBUTION.md` (follow-up edits), `docs/ARCHITECTURE.md` (§8 for the local-signing step, §11) | everything | README with a "which download do I need" table and verification; INSTALL.md with §6.2 per OS and §4.3.7, upgrade and uninstall, keyboard-only paths, offline instructions, the Smart App Control facts, and the `cargo install --git` developer path; ENTERPRISE.md per §4.1.5 and §4.2.5 (GPO, Intune Win32, SCCM, hash rules, RDS/VDI, `pkgbuild --component`, notifications payload, internal Linux repositories); RELEASING.md with §6.1 and the §6.3 checks | Every command in the docs is run by a doc-test job, or marked manual | any |

**Order:**
1. W0, W1, W2 (contract commit first), W4 and W9 start as soon as their blocking workflows land.
2. W3 starts after W2's contract commit.
3. W2's identity commit lands before W7 and W9 close.
4. W5, W7 and W8 author against the W0 contracts immediately and close once their dependencies
   land.
5. W6 waits for W2 and W9 to verify.
6. W10 last for green runs.
7. W11 closes Phase 3.

**Landed early (2026-12-12), with the application icon (DESIGN §11):**
- W4's resource work: `crates/lighter-cli/build/winres.rs` is shared by the build scripts of
  `lighter.exe`, `lighter-app.exe` and both workers. Each now has the application icon
  (16-256 px), VERSIONINFO (`FileDescription` Lighter, Lighter worker, Lighter worker (GPL)) and
  a manifest (`packaging/windows/lighter-app.exe.manifest`, `lighter-worker.exe.manifest`).
  W4 keeps the `system-codecs` forwarding and its verification row.
- W9's window icon: `lighter-app` loads the small and large icons on Windows and sets
  `_NET_WM_ICON` on X11.
- The Finder Quick Action's template icon (W2's `shell/macos.rs`).

---

## 10. Sources

Checked on 2026-12-11 or 2026-12-12.

- [S1] GitHub-hosted runners reference: https://docs.github.com/en/actions/reference/runners/github-hosted-runners
- [S2] WiX `PackageScopeType`: https://docs.firegiant.com/wix/schema/wxs/packagescopetype/
- [S3] WiX support lifecycle (v6 security fixes to 2027-02-05, v7 to 2028-02-05): https://docs.firegiant.com/wix/ ; Open Source Maintenance Fee (EULA acceptance from v7 with `-acceptEula wix7`, none for v6; fee for revenue-generating use at US$10,000 a year or more): https://docs.firegiant.com/wix/osmf/
- [S4] Repology, `lighter`: https://repology.org/project/lighter/versions
- [S5] Grant package identity by packaging with external location (signing, `CurrentUser\TrustedPeople` per user, `LocalMachine\TrustedPeople` machine-wide, 0x800B0109, staging and provisioning, removal): https://learn.microsoft.com/en-us/windows/apps/desktop/modernize/grant-identity-to-nonpackaged-apps
- [S6] Create an unsigned MSIX package (Windows 11, OID publisher, `-AllowUnsigned`, admin for executable content, not for wide distribution): https://learn.microsoft.com/en-us/windows/msix/package/unsigned-package
- [S7] How to programmatically sign an app package (`SignerSignEx2`, `MSSign32.dll`, hash must match the package): https://learn.microsoft.com/en-us/windows/win32/appxpkg/how-to-programmatically-sign-a-package
- [S8] SmartScreen reputation for app developers (unsigned and self-signed: "Windows protected your PC", "Run anyway"; per-version reputation; no consumer submission; policy can block continuing; Smart App Control applies to all executables): https://learn.microsoft.com/en-us/windows/apps/package-and-deploy/smartscreen-reputation
- [S9] Smart App Control for developers (evaluation and enforcement modes; unknown unsigned code blocked): https://learn.microsoft.com/en-us/windows/apps/develop/smart-app-control/overview
- [S10] Smart App Control FAQ (no per-app bypass; can be re-enabled without a clean install on current Windows unless optional diagnostic data is off): https://support.microsoft.com/en-us/windows/smart-app-control-frequently-asked-questions-285ea03d-fa88-4d56-882e-6698afdb7003
- [S11] Windows Installer single package authoring (dual-purpose packages): https://learn.microsoft.com/en-us/windows/win32/msi/single-package-authoring
- [S12] `Unblock-File` (removes the Zone.Identifier stream; same as the Unblock button): https://learn.microsoft.com/en-us/powershell/module/microsoft.powershell.utility/unblock-file
- [S13] Windows 10 Enterprise LTSC 2019 lifecycle: https://learn.microsoft.com/en-us/lifecycle/products/windows-10-enterprise-ltsc-2019
- [S14] Windows Server 2016 lifecycle: https://learn.microsoft.com/en-us/lifecycle/products/windows-server-2016
- [S15] Apple developer news, 2024-08-06 (Control-click no longer overrides Gatekeeper in macOS Sequoia): https://developer.apple.com/news/?id=saqachfa
- [S16] Apple Support, open an app from an unknown developer ("Open Anyway" in Privacy & Security): https://support.apple.com/en-us/102445
- [S17] macOS Big Sur 11.0.1 Universal Apps release notes (Apple silicon requires signed executables, ad-hoc is sufficient, the linker signs automatically, re-sign after post-link tools, ad-hoc signatures cannot pass Gatekeeper): https://developer.apple.com/documentation/macos-release-notes/macos-big-sur-11_0_1-universal-apps-release-notes
- [S18] Device management, `SystemPolicyManaged` (`DisableOverride`): https://developer.apple.com/documentation/devicemanagement/systempolicymanaged
- [S19] macOS Tahoe 26 is the last Intel release (secondary reporting of WWDC 2025): https://9to5mac.com/2025/06/09/apple-will-end-support-for-intel-macs/
- [S20] GitHub releases ("Each file included in a release must be under 2 GiB"): https://docs.github.com/en/repositories/releasing-projects-on-github/about-releases
- [S21] AppImage type2 runtime (static, no libfuse2): https://github.com/AppImage/type2-runtime
- [S22] Distroless images (`cc-debian13`, amd64 and arm64): https://github.com/GoogleContainerTools/distroless
- [S23] Raspberry Pi kernel (Pi 5 default `kernel_2712` with 16K pages): https://www.raspberrypi.com/documentation/computers/linux_kernel.html
- [S24] Moby default seccomp profile: https://raw.githubusercontent.com/moby/profiles/main/seccomp/default.json
- [S25] RPM 6.0.0 release notes ("RPM defaults to enforcing signature checking"): https://rpm.org/releases/6.0.0
- [S26] Fedora change "Enforcing signature checking by default" (targets Fedora 45; `rpm` refuses unsigned packages unless `--nosignature`): https://fedoraproject.org/wiki/Changes/Enforcing_signature_checking_by_default
- [S27] dnf5 configuration (`localpkg_gpgcheck`, default false): https://dnf5.readthedocs.io/en/latest/dnf5.conf.5.html ; dnf5 source, command-line packages use `localpkg_gpgcheck`: https://github.com/rpm-software-management/dnf5/blob/main/libdnf5/rpm/package.cpp ; digest-only verification level when the check is off: https://github.com/rpm-software-management/dnf5/blob/main/libdnf5/rpm/transaction.cpp
- [S28] zypper(8) (`--allow-unsigned-rpm`): https://man.archlinux.org/man/zypper.8
- [S29] GitHub artifact attestations (public repositories on all current plans, private and internal need GitHub Enterprise Cloud; permissions `id-token: write`, `attestations: write`; `actions/attest`): https://docs.github.com/en/actions/how-tos/secure-your-work/use-artifact-attestations/use-artifact-attestations ; concepts: https://docs.github.com/en/actions/concepts/security/artifact-attestations
- [S30] Verifying attestations offline (`--bundle`, `gh attestation trusted-root`, `--custom-trusted-root`): https://docs.github.com/en/actions/how-tos/secure-your-work/use-artifact-attestations/verify-attestations-offline
- [S31] Immutable releases (locked assets and tag, release attestation, draft then publish): https://docs.github.com/en/code-security/supply-chain-security/understanding-your-software-supply-chain/immutable-releases
- [S32] crates.io, `lighter` (an unrelated crate): https://crates.io/api/v1/crates/lighter
