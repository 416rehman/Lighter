# Building and releasing Lighter

The product is distributed as GitHub Release assets. Build hosts need Rust and native build tools. Target computers can stay offline. The commands below describe manual maintainer procedures. Installer tests belong on disposable runners because they exercise registration, installation, and removal.

## Prepare a build

Use the toolchain in `rust-toolchain.toml`. Install a C/C++ compiler, CMake and NASM for x86-64. On Windows use Visual Studio C++ Build Tools and the Windows SDK. On macOS use Xcode command-line tools and target macOS 12. On Linux use the pinned manylinux image from the qpdf recipe for the distribution build.

```sh
cargo fetch --locked
cargo xtask deps lockhash
cargo xtask deps plan
cargo xtask fetch-deps
cargo xtask fetch-deps --offline
cargo xtask license-check --locked
```

The last fetch checks the local cache. The default location is the platform cache directory under `lighter-build/deps`. Set `LIGHTER_DEPS_CACHE` to override it. For an air-gapped builder transfer a prepared dependency cache, the matching Rust toolchain, the native toolchain and a populated Cargo cache or the vendored source archive. Set `CARGO_NET_OFFLINE=true` after preparation. Use an absolute `LIGHTER_DEPS_MIRROR` directory with `fetch-deps --mirror-only` when populating from removable media. Hash validation still applies.

Build each worker separately. A workspace-wide build unifies Cargo features and can include GPL engines in the permissive worker. The distribution task separates those invocations and records a dependency graph for each program. A source build of the CLI has Wasmtime in-process. The packaged CLI uses the headless codec host beside it.

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo build --locked -p lighter-worker
cargo build --locked -p lighter-worker-gpl
cargo test --locked --workspace
cargo xtask dist --locked
cargo xtask audit
cargo xtask size-check
```

For tests that use external codecs, point `LIGHTER_TOOLS_DIR` to the prepared `target/lighter-tools/<triple>` directory and `LIGHTER_WORKER_DIR` to a directory holding the independently built workers. Test Windows clipboard and drag operations only on an isolated desktop. See [CI](../.github/workflows/ci.yml) for the full test commands.

## Package a platform

* **Windows** — run `cargo xtask sign --target x86_64-pc-windows-msvc` then `cargo xtask package-windows --target x86_64-pc-windows-msvc`. The sign step packs the sparse MSIX for local installation. The release MSI and EXEs do not require a commercial certificate. Repeat with the ARM64 dist on an x64 packaging host. Pre-release versions emit portable ZIPs only.
* **macOS** — set `MACOSX_DEPLOYMENT_TARGET=12.0`. For each of `aarch64-apple-darwin` and `x86_64-apple-darwin`, run `rustup target add <triple>`, then `cargo xtask fetch-deps --target <triple>`, `cargo xtask dist --locked --target <triple>`, and `cargo xtask sign --target <triple>`. Run `cargo xtask package-macos` on the Mac to assemble the universal app, DMG, and tarball.
* **Linux** — run `bash .github/scripts/linux-build.sh` on an Ubuntu host of the desired architecture with Docker, rpm and squashfs-tools. The build container supplies the glibc baseline. The host creates the AppImage. The OCI tar contains the locally assembled, pinned base layers and the Lighter executables.

Use `cargo xtask audit` after packaging. The output is under `target/packages/<version>/` or the equivalent `CARGO_TARGET_DIR`. On disposable VMs, run `cargo xtask verify-install --artifact <file>` for each deliverable, also using `--mode machine` for the all-users MSI. Keep the matching MST beside its MSI. Review the JSON reports in the version's `verify` folder. To test an upgrade add `--previous <older-file>`.

## Windows x64 releases

Lighter 1.0.0 targets Windows x64. CI runs on pushes to main and pull requests. Check all three jobs before publishing. The native clipboard and drag tests are available on an isolated Windows runner by choosing **Run workflow** and enabling the interactive tests.

1. Build both workers separately and run the Windows packaging steps above. Keep the MSI, machine transform, portable ZIP and their CycloneDX sidecars together.
2. Collect the sources for the exact bundled builds of qpdf, FFmpeg and their libraries. Include build scripts and the dependency lock, check the upstream hashes and record provenance. Name the archive `lighter-<version>-third-party-src.tar.xz` and supply its matching CycloneDX sidecar in a separate input directory.
3. From a clean checkout of the release commit, set the two input paths and assemble the core assets.

~~~sh
cargo xtask release --locked --windows-x64 --source --in "$WINDOWS_PACKAGES" --in "$TOOL_SOURCES"
~~~

4. Check the installers, portable and source archives. Tag the tested commit on main. Upload the ten files and SHA256SUMS to an unpublished draft. A tag alone does not publish a release.
5. Run **Attest Windows x64 draft** with the existing tag and the **core** phase on main. The workflow validates the draft against the tag, checks the hashes and attaches a GitHub attestation covering the assets. This attests that the workflow checked the submitted files. Compilation and packaging run on the Windows build host.
6. Download the attestation to a separate directory. Use the signed files from the first assembly and point SOURCE_PACKAGES at its sibling source directory. Use a fresh release directory for the final assembly or keep the original inputs outside the release directory.

~~~sh
cargo xtask release --locked --windows-x64 --in "$WINDOWS_PACKAGES" --in "$TOOL_SOURCES" --in "$SOURCE_PACKAGES" --attestation "$BUNDLE" --offline-bundles
~~~

7. Check every entry in SHA256SUMS. Upload the offline ZIP and its SBOM to the same draft, replace its checksums and dispatch the **offline** phase. This verifies the prior attestations and embedded copies and attests the offline ZIP, SBOM and final checksums. Compare the names, sizes and digests on GitHub before publishing. For private releases, assemble with --unattested instead of --attestation and skip the public attestation steps.

## Full distribution

1. Run **deps** on main and review its lock update. The recipes build qpdf and collect corresponding FFmpeg sources. Merge the recorded pins and confirm that `cargo xtask deps plan` reports every output recorded.
2. Run **Full distribution** from main with **dry_run** selected. The workflow builds, audits, installs and tests all targets. Review the [manual checks](#manual-acceptance) and reports.
3. To publish a new version, run **Full distribution** again with **dry_run** cleared. It creates the tag and a draft, uploads every asset, and publishes after successful upload. A pre-release version is marked accordingly.

Release assembly uses `git archive HEAD` and Cargo vendoring. Public releases include attestations. Private repositories and dry runs use `--unattested` while retaining the complete artifact checks. `--partial` is for local inspection only. Never publish partial output.

## Verification

With a separate trusted connection, download the release's checksums and verify the artifact against them. For a public release you can also check the build provenance online or transport the trusted root and attestation bundle to an offline computer.

```sh
gh attestation verify FILE --repo OWNER/REPO
gh attestation trusted-root > trusted_root.jsonl
gh attestation verify FILE --repo OWNER/REPO --bundle lighter-VERSION.attestation.jsonl --custom-trusted-root trusted_root.jsonl
```

The included attestation bundle covers the package files **inside** the offline bundle. Verify the outer archive separately using the published checksum and release provenance. The manual Linux reproducibility workflow rebuilds the published x86-64 Linux tarball and DEB, compares bytes and reports differences.

## Manual acceptance

* Start from a clean standard account with networking disabled. Verify the shell icon and menu for one file, a mixed selection, and a folder. Check notifications and Undo after closing the app.
* On Windows check Windows 11 top-level registration, legacy fallback and complete removal in both scopes. Check that a link launches without a console flash. Review SmartScreen behavior for a browser download.
* On macOS check Gatekeeper, Services, Dock drops and the CLI link from a user-writable installation. Check both architectures.
* On Linux check GNOME, Plasma, Nemo and Thunar, under X11 and Wayland, plus AppImage execution without FUSE.
* Test CPU-only rendering on a VM and a remote session. Exercise viewport resizing, mixed-DPI displays, a large batch, comparison and clipboard round-trips while measuring frame times and throughput.
