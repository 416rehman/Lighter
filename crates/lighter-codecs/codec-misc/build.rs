fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(feature = "engine-native")]
    binaryen_bridge();
}

/// Binaryen's vendored LLVM namespace and entry points, renamed exactly as wasm-opt-sys renames
/// them so that the headers this crate includes describe the library that gets linked.
#[cfg(feature = "engine-native")]
const LLVM_RENAMES: &[(&str, &str)] = &[
    ("llvm", "binaryen_llvm"),
    ("LLVMInstallFatalErrorHandler", "binaryen_LLVMInstallFatalErrorHandler"),
    ("LLVMResetFatalErrorHandler", "binaryen_LLVMResetFatalErrorHandler"),
    ("LLVMGetErrorTypeId", "binaryen_LLVMGetErrorTypeId"),
    ("LLVMConsumeError", "binaryen_LLVMConsumeError"),
    ("LLVMGetErrorMessage", "binaryen_LLVMGetErrorMessage"),
    ("LLVMDisposeErrorMessage", "binaryen_LLVMDisposeErrorMessage"),
    ("LLVMGetStringErrorTypeId", "binaryen_LLVMGetStringErrorTypeId"),
];

/// Compiles the in-memory Binaryen driver against the headers wasm-opt-sys exports.
#[cfg(feature = "engine-native")]
fn binaryen_bridge() {
    for file in ["src/wasm/binaryen.rs", "src/wasm/binaryen_shim.h", "src/wasm/binaryen_shim.cc"] {
        println!("cargo:rerun-if-changed={file}");
    }
    let msvc = std::env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|env| env == "msvc");
    // The defines wasm-opt-sys compiles Binaryen with, so inline header code agrees (ODR).
    let flags: &[&str] = if msvc {
        &["/std:c++20", "/w", "/EHsc", "/DTHROW_ON_FATAL", "/DBUILD_LLVM_DWARF", "/DNDEBUG"]
    } else {
        &["-std=c++20", "-w", "-DTHROW_ON_FATAL", "-DBUILD_LLVM_DWARF", "-DNDEBUG"]
    };
    let define = if msvc { "/D" } else { "-D" };
    let mut build = cxx_build::bridge("src/wasm/binaryen.rs");
    // Binaryen's headers are not warning-clean; `/w` silences them, so cc must not add `/W4`.
    build.warnings(false);
    for flag in flags {
        build.flag(flag);
    }
    for (from, to) in LLVM_RENAMES {
        build.flag(format!("{define}{from}={to}"));
    }
    build.file("src/wasm/binaryen_shim.cc").compile("lighter-binaryen-shim");
}
