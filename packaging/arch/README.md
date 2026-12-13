# Arch Linux packaging

Two `PKGBUILD` recipes live here:

| File | Package | How it builds | Installed footprint |
| --- | --- | --- | --- |
| [`PKGBUILD`](PKGBUILD) | `lighter-app` | Builds from source with `system-codecs` using system `ffmpeg` and `qpdf` | Slim (no bundled FFmpeg/qpdf copy) |
| [`PKGBUILD-bin`](PKGBUILD-bin) | `lighter-app-bin` | Repackages the self-contained GitHub Release tarball | Self-contained (bundles pinned FFmpeg + qpdf) |

Both recipes name the package `lighter-app` (providing and conflicting with `lighter`) and install the CLI, desktop app, sandboxed workers, GNOME Files extension, and desktop/file-manager integrations into `/usr/lib/lighter/` with symlinks in `/usr/bin/`.

## AUR installation

When published to the Arch User Repository, install either package with your AUR helper:

```sh
yay -S lighter-app       # slim source build using system ffmpeg + qpdf
# or
yay -S lighter-app-bin   # prebuilt self-contained bundle
```

New releases are pushed automatically via `.github/workflows/publish-packages.yml` when `AUR_SSH_PRIVATE_KEY` is configured.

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
