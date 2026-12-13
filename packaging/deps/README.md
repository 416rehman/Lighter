# Dependency recipes

Each folder builds files that `packaging/deps.lock.toml` then pins like any download
(docs/DISTRIBUTION.md §5.3, §5.7):

| Recipe | Output | Lock section |
|---|---|---|
| `qpdf` | static qpdf for Linux (manylinux_2_28, glibc 2.28) and macOS 12.0 | `[[tool]]` |
| `ffmpeg-btbn-src` | the library sources of BtbN's Windows and Linux FFmpeg builds | `[[source]]` |
| `ffmpeg-riedl-src` | the library sources of Martin Riedl's macOS FFmpeg builds | `[[source]]` |
| `nasm` | NASM for Linux and macOS build hosts, built by `fetch-deps` | `[[build_tool]]` `build` |

`recipe.toml` names the inputs (`[[source]]` entries of the lock), the script, the runner and,
for container builds, the digest-pinned image. The recipe hash covers this folder and the input
pins; outputs are published on the `toolsrc-<recipe hash>` release.

```sh
cargo xtask deps plan                                   # outputs, and whether the lock records them
cargo xtask deps build qpdf --target x86_64-unknown-linux-gnu --out out/
cargo xtask deps record --dir out/                      # pin the outputs in the lock
```

The deps workflow (`.github/workflows/deps.yml`) builds what the lock does not record yet, publishes
it and opens the pull request that records it. The qpdf builds run without network and are
bit-reproducible: rebuilding reports `Reproduced` when the bytes match the lock and fails when they
do not, so an output recorded from a local build is rebuilt and published by the workflow when its
release lacks it. The source collections need the network (each library's own git, svn or download
server) and never give the same bytes twice, so only the workflow records them, from what it
published.

The third-party source tarball (`cargo xtask deps third-party-source`) holds every `[[source]]`
file, the lock and this folder, so `deps build qpdf --sources <extracted tarball>` rebuilds qpdf
from it alone. It refuses to run while the lock lacks a source collection.
