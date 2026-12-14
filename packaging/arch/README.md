# Arch Linux packaging

Two `PKGBUILD` recipes live here:

| File | Package | How it builds | Installed footprint |
| --- | --- | --- | --- |
| [`PKGBUILD`](PKGBUILD) | `lighter-app` | Builds from source with `system-codecs` using system `ffmpeg` and `qpdf` | Slim (no bundled FFmpeg/qpdf copy) |
| [`PKGBUILD-bin`](PKGBUILD-bin) | `lighter-app-bin` | Repackages the self-contained GitHub Release tarball | Self-contained (bundles pinned FFmpeg + qpdf) |

Both recipes name the package `lighter-app` (providing and conflicting with `lighter`) and install the CLI, desktop app, sandboxed workers, GNOME Files extension, and desktop/file-manager integrations into `/usr/lib/lighter/` with symlinks in `/usr/bin/`.

## Signed Pacman repository (recommended)

Add the signed GitHub Pages repository once to install with `pacman` and receive automatic updates via `pacman -Syu`:

```sh
curl -fsSL https://blog.ahmadz.ai/Lighter/arch/lighter.gpg | sudo pacman-key --add -
sudo pacman-key --lsign-key "$(curl -fsSL https://blog.ahmadz.ai/Lighter/arch/key-fingerprint.txt)"
printf '\n[lighter]\nSigLevel = Required DatabaseRequired\nServer = https://blog.ahmadz.ai/Lighter/arch/$arch\n' | sudo tee -a /etc/pacman.conf >/dev/null
sudo pacman -Sy lighter-app
```

(Or run the one-line installer `scripts/install.sh`, which configures this automatically.)

> [!NOTE]
> Automated AUR pushes in `.github/workflows/publish-packages.yml` are paused while new AUR account registration is closed. Once registration reopens and the public key is added to your AUR profile, set repository variable `AUR_PUBLISH_ENABLED=true` on GitHub to push `lighter-app` and `lighter-app-bin` automatically (`yay -S lighter-app`).

## Build and install locally

### Slim source build (uses system `ffmpeg` and `qpdf`)

```sh
git clone https://github.com/416rehman/Lighter.git
cd Lighter/packaging/arch
makepkg -si
```

### Prebuilt release tarball

```sh
makepkg -p PKGBUILD-bin -si
```

> [!NOTE]
> `sha256sums` are set to `SKIP` in the checkout while a release tag is prepared. Before publishing to the AUR, bump `pkgver`, regenerate `.SRCINFO`, and populate real SHA-256 digests:
>
> ```sh
> updpkgsums PKGBUILD
> makepkg --printsrcinfo > .SRCINFO
> ```
