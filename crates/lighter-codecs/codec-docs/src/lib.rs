//! PDF, DOCX, PPTX, XLSX, ODT/ODS/ODP/ODG, EPUB and UTF-8 TXT codecs.
//!
//! All parsing is pure Rust and runs in the calling process. Native code is reached only through
//! the host: embedded media go through `host().compress_embedded` (which routes them to the
//! sandboxed image/video codecs) and qpdf runs through `host().run_tool`.

use lighter_plugin_sdk::{
    CodecError, CodecPlugin, FileGroup, InputSource, OutputMeta, ParamDef, ProgressSink, ResolvedConfig, SandboxHost,
    groups,
};

pub mod convert;
mod deflate;
mod embedded;
mod imageutil;
mod limits;
mod package;
mod params;
pub mod pdf;
mod sniff;
mod text;
mod util;
mod xml;

pub use params::{DPI, STREAMS};
pub use text::TextCodec;

/// The docs group: page-based documents and office packages.
pub struct DocsGroup;

impl FileGroup for DocsGroup {
    fn id(&self) -> &'static str {
        groups::DOCS
    }
    fn display_name(&self) -> &'static str {
        "Docs"
    }
    fn canvas_tint(&self) -> [f32; 3] {
        [0.19, 0.17, 0.15]
    }
    fn default_schema(&self) -> &'static [ParamDef] {
        params::GROUP
    }
}

/// PDF: lopdf transforms in-process, qpdf (sandboxed) for repair, decryption and validation.
pub struct PdfCodec;

impl CodecPlugin for PdfCodec {
    fn id(&self) -> &'static str {
        "pdf"
    }
    fn group_id(&self) -> &'static str {
        groups::DOCS
    }
    fn sniff(&self, header: &[u8]) -> u8 {
        sniff::pdf(header)
    }
    fn config_schema(&self) -> &'static [ParamDef] {
        params::PDF
    }
    fn compress(
        &self,
        input: &InputSource,
        config: &ResolvedConfig,
        sink: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError> {
        pdf::compress(input, config, sink)
    }
    fn display_name(&self) -> &'static str {
        "PDF"
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["pdf"]
    }
    fn sandbox_host(&self) -> SandboxHost {
        SandboxHost::ExternalTool
    }
    fn handles_target_size(&self) -> bool {
        true
    }
}

/// A zip-based document package (OOXML, ODF, EPUB). The id only routes and labels; the package
/// family is detected again from the archive contents when compressing.
pub struct PackageCodec {
    id: &'static str,
    display_name: &'static str,
    extensions: &'static [&'static str],
    format: sniff::PackageFormat,
}

impl CodecPlugin for PackageCodec {
    fn id(&self) -> &'static str {
        self.id
    }
    fn group_id(&self) -> &'static str {
        groups::DOCS
    }
    fn sniff(&self, header: &[u8]) -> u8 {
        sniff::package(header, self.format)
    }
    fn config_schema(&self) -> &'static [ParamDef] {
        &[]
    }
    fn compress(
        &self,
        input: &InputSource,
        config: &ResolvedConfig,
        sink: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError> {
        package::compress(input, config, sink)
    }
    fn display_name(&self) -> &'static str {
        self.display_name
    }
    fn extensions(&self) -> &'static [&'static str] {
        self.extensions
    }
    fn sandbox_host(&self) -> SandboxHost {
        SandboxHost::InProcess
    }
    fn handles_target_size(&self) -> bool {
        true
    }
}

pub static DOCS: DocsGroup = DocsGroup;
pub static TXT: TextCodec = TextCodec;
pub static PDF: PdfCodec = PdfCodec;
pub static DOCX: PackageCodec = PackageCodec {
    id: "docx",
    display_name: "DOCX",
    extensions: &["docx", "docm", "dotx", "dotm"],
    format: sniff::PackageFormat::Docx,
};
pub static PPTX: PackageCodec = PackageCodec {
    id: "pptx",
    display_name: "PPTX",
    extensions: &["pptx", "pptm", "potx", "potm", "ppsx", "ppsm"],
    format: sniff::PackageFormat::Pptx,
};
pub static XLSX: PackageCodec = PackageCodec {
    id: "xlsx",
    display_name: "XLSX",
    extensions: &["xlsx", "xlsm", "xltx", "xltm", "xlsb"],
    format: sniff::PackageFormat::Xlsx,
};
pub static ODT: PackageCodec =
    PackageCodec { id: "odt", display_name: "ODT", extensions: &["odt", "ott"], format: sniff::PackageFormat::Odt };
pub static ODS: PackageCodec =
    PackageCodec { id: "ods", display_name: "ODS", extensions: &["ods", "ots"], format: sniff::PackageFormat::Ods };
pub static ODP: PackageCodec =
    PackageCodec { id: "odp", display_name: "ODP", extensions: &["odp", "otp"], format: sniff::PackageFormat::Odp };
pub static ODG: PackageCodec =
    PackageCodec { id: "odg", display_name: "ODG", extensions: &["odg", "otg"], format: sniff::PackageFormat::Odg };
pub static EPUB: PackageCodec =
    PackageCodec { id: "epub", display_name: "EPUB", extensions: &["epub"], format: sniff::PackageFormat::Epub };

lighter_registry::inventory::submit! { lighter_registry::BuiltinGroup(&DOCS) }
lighter_registry::inventory::submit! { lighter_registry::BuiltinCodec(&TXT) }
lighter_registry::inventory::submit! { lighter_registry::BuiltinCodec(&PDF) }
lighter_registry::inventory::submit! { lighter_registry::BuiltinCodec(&DOCX) }
lighter_registry::inventory::submit! { lighter_registry::BuiltinCodec(&PPTX) }
lighter_registry::inventory::submit! { lighter_registry::BuiltinCodec(&XLSX) }
lighter_registry::inventory::submit! { lighter_registry::BuiltinCodec(&ODT) }
lighter_registry::inventory::submit! { lighter_registry::BuiltinCodec(&ODS) }
lighter_registry::inventory::submit! { lighter_registry::BuiltinCodec(&ODP) }
lighter_registry::inventory::submit! { lighter_registry::BuiltinCodec(&ODG) }
lighter_registry::inventory::submit! { lighter_registry::BuiltinCodec(&EPUB) }

/// Referenced by executables so the linker keeps this crate's `inventory` registrations.
pub fn link() {}
