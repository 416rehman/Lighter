//! Misc group codecs: ZIP, GZip, TAR (+ .tar.gz/.tar.xz/.tar.zst), JSON, XML, fonts
//! (TTF/OTF/WOFF/WOFF2) and WebAssembly.
//!
//! Every codec is lossless at the container or syntax level, verifies its output by decoding it
//! again, and never returns something larger than its input: an input it cannot improve (or must
//! leave byte-identical) is answered with `CodecError::AlreadyOptimal`, which the core reports as
//! Optimal without copying anything.

mod common;
mod deflate;
mod font;
mod gzip;
mod json;
#[cfg(test)]
mod robustness;
mod streams;
mod tar;
mod wasm;
mod xml;
mod zip;

use lighter_plugin_sdk::{FileGroup, ParamDef, ParamKind, groups};
use lighter_registry::{BuiltinCodec, BuiltinGroup, inventory};

pub use font::FontCodec;
pub use gzip::GzipCodec;
pub use json::JsonCodec;
pub use tar::TarCodec;
pub use wasm::WasmCodec;
pub use xml::XmlCodec;
pub use zip::ZipCodec;

/// Group parameter: what happens to tarballs.
pub const ARCHIVE: ParamDef =
    ParamDef::new("archive", "ARCHIVE", ParamKind::Enum { options: &["Keep", "Zstd"], default_idx: 0 }).with_help(
        "Keep recompresses archives in their own format; Zstd converts tarballs (.tar, .tar.gz, .tar.xz) to .tar.zst",
    );

const MISC_SCHEMA: &[ParamDef] = &[ARCHIVE];

/// The misc group (base graphite).
#[derive(Debug, Default)]
pub struct MiscGroup;

impl FileGroup for MiscGroup {
    fn id(&self) -> &'static str {
        groups::MISC
    }

    fn display_name(&self) -> &'static str {
        "Misc"
    }

    fn canvas_tint(&self) -> [f32; 3] {
        [0.14, 0.14, 0.15]
    }

    fn default_schema(&self) -> &'static [ParamDef] {
        MISC_SCHEMA
    }
}

pub static MISC: MiscGroup = MiscGroup;
pub static ZIP: ZipCodec = ZipCodec;
pub static GZIP: GzipCodec = GzipCodec;
pub static TAR: TarCodec = TarCodec;
pub static JSON: JsonCodec = JsonCodec;
pub static XML: XmlCodec = XmlCodec;
pub static FONT: FontCodec = FontCodec;
pub static WASM: WasmCodec = WasmCodec;

inventory::submit! { BuiltinGroup(&MISC) }
inventory::submit! { BuiltinCodec(&ZIP) }
inventory::submit! { BuiltinCodec(&GZIP) }
inventory::submit! { BuiltinCodec(&TAR) }
inventory::submit! { BuiltinCodec(&JSON) }
inventory::submit! { BuiltinCodec(&XML) }
inventory::submit! { BuiltinCodec(&FONT) }
inventory::submit! { BuiltinCodec(&WASM) }

/// Referenced by executables so the linker keeps this crate's `inventory` registrations.
pub fn link() {}
