#!/usr/bin/env bash
set -euo pipefail
rustup target add wasm32-wasip2
cargo build --manifest-path plugins/example-jsonl-minify/Cargo.toml --target-dir target/plugin \
    --target wasm32-wasip2 --release --locked
python3 .github/scripts/check-distribution.py "target/dist/$1" \
    target/plugin/wasm32-wasip2/release/example_jsonl_minify.wasm
