# Security Policy

Lighter processes untrusted files locally (images, PDFs, Office documents, videos, audio, archives, and third-party WebAssembly plugins). Security and privacy boundaries are core parts of its design.

## Threat Model & Defenses

- **Offline by design**: Lighter never connects to the internet, sends telemetry, or downloads runtime updates.
- **Process sandboxing**: C/C++ codecs (`lighter-worker`), GPL engines (`lighter-worker-gpl`), and bundled tools (`ffmpeg`, `ffprobe`, `qpdf`) run out-of-process under Windows Job Objects / restricted Low-IL tokens and Linux Landlock / seccomp-bpf filters.
- **WebAssembly plugin isolation**: External `.wasm` plugins target WASI 0.2 (`wasm32-wasip2`) and run under Wasmtime with no preopened host directories, no environment variables, no sockets, fuel limits, memory caps (512 MiB default), and epoch timeouts.
- **Local Web UI (`lighter serve`)**: Binds to `127.0.0.1` by default, enforces strict CSP/origin headers, and refuses non-loopback bindings unless `--auth-token` (`LIGHTER_AUTH_TOKEN`) is configured.

## Verifying Releases

Public releases include:

- `SHA256SUMS` covering every installer, archive, and offline bundle.
- CycloneDX 1.5 Software Bills of Materials (`*.cdx.json`).
- GitHub artifact attestations verifiable online or offline with `gh attestation verify`.

See [`docs/INSTALL.md`](docs/INSTALL.md) and [`docs/RELEASING.md`](docs/RELEASING.md) for verification commands.

## Reporting a Vulnerability

**Please do not report security vulnerabilities through public GitHub issues.**

Report vulnerabilities privately through [GitHub Security Advisories](https://github.com/416rehman/Lighter/security/advisories/new).

Please include:

- A clear description of the vulnerability and its potential impact (e.g., sandbox escape, parser crash/RCE, path traversal, auth bypass in `lighter serve`).
- Minimal reproduction steps or a minimal proof-of-concept file.
- Your Lighter version, OS, and installation channel (`.msi`, `.dmg`, `.deb`, `.rpm`, `.AppImage`, source build).

We aim to acknowledge reports within 72 hours and provide status updates until a fix or mitigation is released.
