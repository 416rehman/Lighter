//! WAV (incl. RF64/BWF), AIFF, FLAC, MP3, AAC (ADTS), M4A, Ogg (Vorbis, FLAC, Speex) and Opus.
//!
//! Analysis and the waveform preview run in-process on Symphonia's pure-Rust demuxers and
//! decoders, behind structural pre-validation so hostile headers cannot drive huge allocations.
//! Every encode and remux runs in the bundled FFmpeg through `host().run_tool`, which sandboxes it
//! (`SandboxHost::ExternalTool`).
//!
//! Policy (`src/plan.rs`): Lossless keeps every sample (WAV/AIFF → FLAC, FLAC re-encoded with an
//! exhaustive prediction search, float PCM → WavPack, ALAC stays ALAC); Balanced turns lossless
//! sources into Opus at `BITRATE` and re-encodes lossy sources only when they are well above it;
//! Aggressive caps the target at 128 kbps. Lossy sources that are not worth re-encoding are
//! remuxed so tags and cover art can still be stripped without a generation loss.

mod analysis;
mod codec;
mod ffmpeg;
mod layout;
mod metadata;
mod params;
mod plan;
mod sniff;
mod structure;
mod waveform;

use lighter_plugin_sdk::{FileGroup, ParamDef, groups};
use lighter_registry::{BuiltinCodec, BuiltinGroup, inventory};

pub use codec::{AAC, AIFF, AudioCodec, FLAC, M4A, MP3, OGG, OPUS, WAV};
pub use params::{BITRATE, FORMAT};

/// The audio group: canvas band, tint and the FORMAT / BITRATE settings every audio codec reads.
#[derive(Debug, Clone, Copy, Default)]
pub struct AudioGroup;

/// The registered audio group.
pub static AUDIO: AudioGroup = AudioGroup;

impl FileGroup for AudioGroup {
    fn id(&self) -> &'static str {
        groups::AUDIO
    }

    fn display_name(&self) -> &'static str {
        "Audio"
    }

    fn canvas_tint(&self) -> [f32; 3] {
        [0.17, 0.17, 0.16]
    }

    fn default_schema(&self) -> &'static [ParamDef] {
        params::SCHEMA
    }
}

inventory::submit! { BuiltinGroup(&AUDIO) }
inventory::submit! { BuiltinCodec(&WAV) }
inventory::submit! { BuiltinCodec(&AIFF) }
inventory::submit! { BuiltinCodec(&FLAC) }
inventory::submit! { BuiltinCodec(&MP3) }
inventory::submit! { BuiltinCodec(&AAC) }
inventory::submit! { BuiltinCodec(&M4A) }
inventory::submit! { BuiltinCodec(&OGG) }
inventory::submit! { BuiltinCodec(&OPUS) }

/// Referenced by executables so the linker keeps this crate's `inventory` registrations.
pub fn link() {}

#[cfg(test)]
mod tests {
    use super::*;
    use lighter_plugin_sdk::{CodecPlugin, SandboxHost};
    use lighter_registry::Registry;

    #[test]
    fn registry_sees_group_and_codecs() {
        let registry = Registry::builtin();
        let group = registry.group_by_id("audio").expect("audio group registered");
        assert_eq!(group.index, 3);
        assert_eq!(group.display_name, "Audio");
        assert_eq!(group.schema.len(), 4);
        for id in ["wav", "aiff", "flac", "mp3", "aac", "m4a", "ogg", "opus"] {
            let codec = registry.codec_by_id(id).unwrap_or_else(|| panic!("{id} registered"));
            assert_eq!(codec.group, 3);
            assert_eq!(codec.plugin.sandbox_host(), SandboxHost::ExternalTool);
            assert!(codec.plugin.requires_sandbox());
            assert!(codec.plugin.handles_target_size());
        }
    }

    #[test]
    fn registry_routes_by_magic() {
        let registry = Registry::builtin();
        let mut wav = b"RIFF\x24\x00\x00\x00WAVEfmt ".to_vec();
        wav.resize(64, 0);
        assert_eq!(registry.sniff(&wav, "x.bin").map(|c| c.plugin.id()), Some("wav"));
        let flac = [b"fLaC".as_slice(), &[0, 0, 0, 34], &[0u8; 34]].concat();
        assert_eq!(registry.sniff(&flac, "").map(|c| c.plugin.id()), Some("flac"));
        assert_eq!(registry.codec_by_extension("opus").map(|c| c.plugin.id()), Some("opus"));
        assert_eq!(registry.group_by_extension("song.m4a"), Some(3));
        assert_eq!(WAV.display_name(), "WAV");
    }
}
