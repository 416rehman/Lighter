//! Reference Lighter plugin: lossless JSON Lines (NDJSON) minification.
//!
//! Build with `cargo build --release --target wasm32-wasip2` and copy
//! `target/wasm32-wasip2/release/example_jsonl_minify.wasm` into Lighter's plugin directory.
//! See `plugins/README.md` for the contract.

wit_bindgen::generate!({
    path: "../wit/lighter-plugin.wit",
    world: "codec-plugin",
});

#[cfg(not(feature = "hostile"))]
mod minify;

#[cfg(not(feature = "hostile"))]
mod jsonl;
#[cfg(not(feature = "hostile"))]
use jsonl::JsonlPlugin as Plugin;

#[cfg(feature = "hostile")]
mod hostile;
#[cfg(feature = "hostile")]
use hostile::HostilePlugin as Plugin;

export!(Plugin);
