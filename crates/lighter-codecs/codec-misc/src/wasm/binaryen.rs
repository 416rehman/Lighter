//! In-memory bridge to Binaryen, the optimizer behind wasm-opt (compiled by wasm-opt-sys).

// Links the Binaryen static library; the crate has no Rust items of its own.
use wasm_opt_sys as _;

#[cxx::bridge(namespace = "lighter_binaryen")]
mod ffi {
    unsafe extern "C++" {
        include!("codec-misc/src/wasm/binaryen_shim.h");

        fn optimize(
            input: &[u8],
            features: u32,
            optimize_level: i32,
            shrink_level: i32,
            debug_info: bool,
        ) -> Result<Vec<u8>>;
    }
}

/// wasm-opt `-Os` (`shrink_level` 1) or `-Oz` (2) on a core module.
pub(crate) fn optimize(input: &[u8], features: u32, shrink_level: i32, debug_info: bool) -> Result<Vec<u8>, String> {
    ffi::optimize(input, features, 2, shrink_level, debug_info).map_err(|e| e.what().to_owned())
}
