//! MP4, MOV (including ProRes), MKV, WebM and AVI through the bundled FFmpeg.
//!
//! All decoding and encoding runs in the FFmpeg executable started through `host().run_tool`,
//! which sandboxes it (`SandboxHost::ExternalTool`); this crate only sniffs headers, reads
//! ffprobe's JSON and builds command lines.
//!
//! Policy: Balanced and Aggressive re-encode the video at a constant quality (H.265 by default,
//! on a working GPU encoder when one passes a self-test, otherwise x265/SVT-AV1/x264), keep
//! resolution, frame rate, bit depth, colour and HDR10 metadata, rotation, chapters and every
//! audio and subtitle track the container can hold. Automatic compression falls back to remuxing
//! if encoding would increase file size. Explicit conversion, trim and mute edits can grow files.
//! Lossless video uses stream copy. Audio extraction exports the first track as MP3, WAV or FLAC.
//! GIF exports a silent loop from the selected interval, up to 30 seconds.
//! A MAX SIZE target is solved here (two-pass for x265/x264).

mod encode;
mod ffmpeg;
mod gate;
mod hardware;
mod params;
mod plan;
mod preview;
mod probe;
mod sniff;

use lighter_plugin_sdk::{
    CodecError, CodecPlugin, FileGroup, InputSource, OutputMeta, ParamDef, ProgressSink, ResolvedConfig, SandboxHost,
    groups,
};
use lighter_registry::{BuiltinCodec, BuiltinGroup, inventory};

pub use params::{AUDIO, CODEC, CRF, HARDWARE, VIDEO_FORMAT, VIDEO_PARAMS};

/// The video group's canvas band, tint, output format and encoding settings.
#[derive(Debug, Clone, Copy, Default)]
pub struct VideoGroup;

/// The registered video group.
pub static VIDEO: VideoGroup = VideoGroup;

impl FileGroup for VideoGroup {
    fn id(&self) -> &'static str {
        groups::VIDEO
    }

    fn display_name(&self) -> &'static str {
        "Video"
    }

    fn canvas_tint(&self) -> [f32; 3] {
        [0.15, 0.16, 0.16]
    }

    fn default_schema(&self) -> &'static [ParamDef] {
        VIDEO_PARAMS
    }
}

/// Container family a codec accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceKind {
    Mp4,
    Mov,
    Matroska,
    WebM,
    Avi,
}

impl SourceKind {
    pub(crate) const ALL: [SourceKind; 5] =
        [SourceKind::Mp4, SourceKind::Mov, SourceKind::Matroska, SourceKind::WebM, SourceKind::Avi];

    /// FFmpeg demuxer forced on input, so a file is never parsed by a demuxer it was not
    /// sniffed for.
    pub(crate) fn demuxer(self) -> &'static str {
        match self {
            SourceKind::Mp4 | SourceKind::Mov => "mov",
            SourceKind::Matroska | SourceKind::WebM => "matroska",
            SourceKind::Avi => "avi",
        }
    }

    pub(crate) fn extensions(self) -> &'static [&'static str] {
        match self {
            SourceKind::Mp4 => &["mp4", "m4v", "3gp", "3g2"],
            SourceKind::Mov => &["mov", "qt"],
            SourceKind::Matroska => &["mkv", "mk3d"],
            SourceKind::WebM => &["webm"],
            SourceKind::Avi => &["avi"],
        }
    }

    /// The source's own container, for remuxing.
    pub(crate) fn muxer(self) -> plan::Muxer {
        match self {
            SourceKind::Mp4 => plan::Muxer::Mp4,
            SourceKind::Mov => plan::Muxer::Mov,
            SourceKind::Matroska => plan::Muxer::Matroska,
            SourceKind::WebM => plan::Muxer::WebM,
            SourceKind::Avi => plan::Muxer::Avi,
        }
    }
}

/// One container format of the video group.
#[derive(Debug)]
pub struct VideoCodec {
    id: &'static str,
    display_name: &'static str,
    kind: SourceKind,
}

impl CodecPlugin for VideoCodec {
    fn id(&self) -> &'static str {
        self.id
    }

    fn group_id(&self) -> &'static str {
        groups::VIDEO
    }

    fn sniff(&self, header: &[u8]) -> u8 {
        sniff::confidence(self.kind, header)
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
        encode::compress(self.kind, input, config, sink)
    }

    fn display_name(&self) -> &'static str {
        self.display_name
    }

    fn extensions(&self) -> &'static [&'static str] {
        self.kind.extensions()
    }

    fn sandbox_host(&self) -> SandboxHost {
        SandboxHost::ExternalTool
    }

    fn handles_target_size(&self) -> bool {
        true
    }
}

pub static MP4: VideoCodec = VideoCodec { id: "mp4", display_name: "MP4", kind: SourceKind::Mp4 };
pub static MOV: VideoCodec = VideoCodec { id: "mov", display_name: "MOV", kind: SourceKind::Mov };
pub static MKV: VideoCodec = VideoCodec { id: "mkv", display_name: "MKV", kind: SourceKind::Matroska };
pub static WEBM: VideoCodec = VideoCodec { id: "webm", display_name: "WebM", kind: SourceKind::WebM };
pub static AVI: VideoCodec = VideoCodec { id: "avi", display_name: "AVI", kind: SourceKind::Avi };

inventory::submit! { BuiltinGroup(&VIDEO) }
inventory::submit! { BuiltinCodec(&MP4) }
inventory::submit! { BuiltinCodec(&MOV) }
inventory::submit! { BuiltinCodec(&MKV) }
inventory::submit! { BuiltinCodec(&WEBM) }
inventory::submit! { BuiltinCodec(&AVI) }

/// Referenced by executables so the linker keeps this crate's `inventory` registrations.
pub fn link() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered() {
        let codecs: Vec<&str> = inventory::iter::<BuiltinCodec>()
            .map(|c| c.0.id())
            .filter(|id| ["mp4", "mov", "mkv", "webm", "avi"].contains(id))
            .collect();
        assert_eq!(codecs.len(), 5);
        assert!(inventory::iter::<BuiltinGroup>().any(|g| g.0.id() == "video"));
        for codec in [&MP4, &MOV, &MKV, &WEBM, &AVI] {
            assert_eq!(codec.sandbox_host(), SandboxHost::ExternalTool);
            assert!(codec.handles_target_size());
            assert!(codec.requires_sandbox());
            assert_eq!(codec.extensions()[0], codec.id());
        }
    }
}
