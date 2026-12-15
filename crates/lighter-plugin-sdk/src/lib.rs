//! Public contracts shared by every Lighter crate and plugin.
//!
//! This crate has no dependencies. A `ParamDef` declared by a [`FileGroup`] or a
//! [`CodecPlugin`] is the single source for the desktop controls, the CLI flags and the
//! web server's JSON schema, so codecs never describe their settings twice.

pub mod bytesize;
pub mod common;
mod config;
mod error;
pub mod host;
mod io;
mod params;
mod plugin;
mod progress;
pub mod resize;
pub mod trim;

pub use config::{ConfigDecodeError, ResolvedConfig};
pub use error::CodecError;
pub use io::{InputSource, OutputData, OutputMeta};
pub use params::{ParamDef, ParamKind, ParamValue, ParseParamError};
pub use plugin::{CodecPlugin, FileGroup, SandboxHost};
pub use progress::{NullSink, Preview, ProgressSink};

/// Stable identifiers of the built-in groups. The order is the cell `group_id`.
pub mod groups {
    pub const IMAGES: &str = "images";
    pub const DOCS: &str = "docs";
    pub const VIDEO: &str = "video";
    pub const AUDIO: &str = "audio";
    pub const MISC: &str = "misc";

    /// Built-in groups in canvas band order; the index is the cell `group_id`.
    pub const BUILTIN: [&str; 5] = [IMAGES, DOCS, VIDEO, AUDIO, MISC];
}

/// Maximum number of header bytes passed to [`CodecPlugin::sniff`].
pub const SNIFF_LEN: usize = 4096;
