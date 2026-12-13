# Contributing to Lighter

Thanks for your interest in contributing to Lighter.

## Prerequisites

- **Rust**: Use the pinned toolchain in [`rust-toolchain.toml`](rust-toolchain.toml) (`1.94.0` with `rustfmt` and `clippy`).
- **Native build tools**: A C/C++ compiler (`clang` or MSVC Build Tools + Windows SDK / Xcode CLI tools), `cmake`, and `nasm` on x86-64 hosts (for `mozjpeg` SIMD).
- **Linux GUI build dependencies**: `nasm`, `ninja-build`, `libwayland-dev`, `libxkbcommon-dev` (for tests and local builds).
- **Optional (bundled tools & offline packaging)**: Run `cargo xtask fetch-deps` to fetch pinned FFmpeg, `ffprobe`, and static `qpdf` archives into your dependency cache. See [`docs/RELEASING.md`](docs/RELEASING.md) for full details.

## Building & Testing

Lighter isolates native C/C++ codecs (`lighter-worker`) and GPL-3.0-or-later engines (`lighter-worker-gpl`) from the permissive MIT/Apache-2.0 binaries (`lighter` and `lighter-app`). Because Cargo unifies features across workspace-wide builds, build the workers separately when staging binaries:

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo clippy --locked -p lighter-cli --no-default-features --features bundled-host -- -D warnings
cargo test --locked --workspace
```

For packaging and license audits:

```sh
cargo xtask license-check --locked
cargo xtask dist --locked              # full offline bundle with bundled FFmpeg + qpdf
cargo xtask dist --locked --system-codecs   # slim build using ffmpeg/ffprobe/qpdf on PATH
cargo xtask audit
cargo xtask size-check
```

For web UI unit tests and browser probes (requires Node 22+):

```sh
node --test --test-concurrency=2 crates/lighter-server/web/test/*.test.mjs
node crates/lighter-server/web/test/probe/settings.mjs
```

## Architecture Guidelines

- Read [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) before modifying cross-crate contracts or worker boundaries.
- Keep GPL-3.0-or-later dependencies (`engine-gpl`) strictly confined to `lighter-worker-gpl`. Never introduce GNU copyleft dependencies into `lighter-cli`, `lighter-ui`, `lighter-worker`, or shell extensions (`cargo xtask license-check` enforces this).
- Keep `lighter` CLI binary size under the `15 MB` budget (`cargo xtask size-check`).
- Follow existing code conventions: `unsafe` blocks only at OS/FFI boundaries with `// SAFETY:` comments, `thiserror` in libraries, `anyhow` only in binaries/`xtask`, and clean single-line commit summaries matching `git log --oneline -15`.
- Never commit binary test fixtures larger than 64 KB (generate test inputs in code).

## Adding Formats with WebAssembly Plugins

You do not need to fork Lighter to add a new format. See [`plugins/README.md`](plugins/README.md) and [`plugins/example-jsonl-minify`](plugins/example-jsonl-minify) for a complete `wasm32-wasip2` codec plugin example.

## Pull Request Process

1. Open an issue or discuss large design changes in GitHub Discussions before writing extensive patches.
2. Ensure formatting, Clippy (`-D warnings`), and relevant tests pass locally.
3. Update `README.md`, `docs/USAGE.md`, `docs/INSTALL.md`, or `CHANGELOG.md` if your change affects user-facing behavior.
4. Keep PRs focused and well-scoped.
