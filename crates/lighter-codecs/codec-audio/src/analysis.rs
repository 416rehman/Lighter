//! What is in the file: container, codec, layout, duration, bitrate, cover art and loudness tags.
//!
//! Symphonia answers in-process (microseconds, no process spawn) after `structure` has checked
//! the container; ffprobe through the sandbox covers what Symphonia cannot open (RF64, AIFF-C
//! variants, unusual MP4s) or did not measure (missing duration).

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use lighter_plugin_sdk::host::{self, ToolInvocation};
use lighter_plugin_sdk::{CodecError, InputSource, ProgressSink, SNIFF_LEN};
use serde::Deserialize;
use symphonia::core::audio::Channels;
use symphonia::core::codecs::{self as sc, CodecParameters, CodecType};
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::{MetadataOptions, MetadataRevision, StandardTagKey, StandardVisualKey};
use symphonia::core::probe::Hint;

use crate::layout::Speakers;
use crate::metadata::{self, Cover, Gains};
use crate::sniff::{self, Container};
use crate::structure;

/// Longest input accepted (audiobooks run to ~100 h; nothing legitimate is longer).
pub const MAX_DURATION_S: f64 = 7.0 * 24.0 * 3600.0;
/// Decoded PCM may not exceed this multiple of the input size (decompression-bomb check).
pub const MAX_EXPANSION: f64 = 4096.0;

/// The audio codec of the main stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceCodec {
    Pcm {
        float: bool,
        bits: u16,
    },
    Flac,
    Alac,
    WavPack,
    Mp3,
    Mp2,
    Mp1,
    Aac,
    Vorbis,
    Opus,
    Speex,
    /// Companded or ADPCM PCM and anything else FFmpeg decodes; already lossy.
    Other,
}

impl SourceCodec {
    pub fn is_lossless(self) -> bool {
        matches!(self, SourceCodec::Pcm { .. } | SourceCodec::Flac | SourceCodec::Alac | SourceCodec::WavPack)
    }

    pub fn label(self) -> &'static str {
        match self {
            SourceCodec::Pcm { .. } => "PCM",
            SourceCodec::Flac => "FLAC",
            SourceCodec::Alac => "ALAC",
            SourceCodec::WavPack => "WavPack",
            SourceCodec::Mp3 => "MP3",
            SourceCodec::Mp2 => "MP2",
            SourceCodec::Mp1 => "MP1",
            SourceCodec::Aac => "AAC",
            SourceCodec::Vorbis => "Vorbis",
            SourceCodec::Opus => "Opus",
            SourceCodec::Speex => "Speex",
            SourceCodec::Other => "audio",
        }
    }

    fn from_ffmpeg(name: &str, bits: u16) -> Self {
        match name {
            "flac" => SourceCodec::Flac,
            "alac" => SourceCodec::Alac,
            "wavpack" => SourceCodec::WavPack,
            "mp3" | "mp3float" => SourceCodec::Mp3,
            "mp2" | "mp2float" => SourceCodec::Mp2,
            "mp1" | "mp1float" => SourceCodec::Mp1,
            "aac" | "aac_latm" => SourceCodec::Aac,
            "vorbis" => SourceCodec::Vorbis,
            "opus" => SourceCodec::Opus,
            "speex" => SourceCodec::Speex,
            "pcm_alaw" | "pcm_mulaw" => SourceCodec::Other,
            n if n.starts_with("pcm_") => {
                let float = n.starts_with("pcm_f");
                let digits: String = n.chars().filter(char::is_ascii_digit).collect();
                let bits = if bits > 0 { bits } else { digits.parse().unwrap_or(16) };
                SourceCodec::Pcm { float, bits }
            }
            _ => SourceCodec::Other,
        }
    }
}

/// Everything the policy and the FFmpeg invocation need to know about the input.
#[derive(Debug, Clone, PartialEq)]
pub struct Analysis {
    pub container: Container,
    pub codec: SourceCodec,
    pub sample_rate: u32,
    pub channels: u16,
    pub lfe: bool,
    /// Speaker positions as FFmpeg decodes them; resolved for every stream of more than two
    /// channels, `None` for mono and stereo.
    pub speakers: Option<Speakers>,
    /// Bits per decoded sample when the stream declares it (PCM, FLAC, ALAC).
    pub bits: Option<u16>,
    pub duration_s: Option<f64>,
    /// Average bitrate of the audio payload (bits/s).
    pub bitrate_bps: Option<u64>,
    /// Bytes of the audio payload (file minus tags and pictures), estimated.
    pub audio_bytes: u64,
    /// Bytes of tags appended after an elementary stream (ID3v1, APEv2, Lyrics3).
    pub trailing_tag_bytes: u64,
    pub audio_streams: u32,
    /// Real video tracks (not cover art).
    pub video_streams: u32,
    pub covers: Vec<Cover>,
    /// Number of attached pictures FFmpeg will see (≥ `covers.len()` when ffprobe analysed).
    pub cover_streams: u32,
    pub gains: Gains,
    pub protected: bool,
}

impl Analysis {
    /// Total bytes of embedded pictures.
    pub fn cover_bytes(&self) -> u64 {
        self.covers.iter().map(Cover::len).sum()
    }
}

/// A demuxer positioned on the analysed track, handed to the waveform sampler.
pub struct Decodable {
    pub reader: Box<dyn FormatReader>,
    pub track_id: u32,
    pub params: CodecParameters,
}

/// Analyse the input; `path` is the input on disk (materialised for FFmpeg) for the ffprobe
/// fallback. Never panics on hostile input: Symphonia runs under `catch_unwind` and only after the
/// structure check, and every failure falls back to the sandboxed ffprobe.
pub fn analyse(
    input: &InputSource,
    path: &Path,
    sink: &dyn ProgressSink,
) -> Result<(Analysis, Option<Decodable>), CodecError> {
    if input.is_empty() {
        return Err(CodecError::Corrupt(format!("{} is empty", input.name())));
    }
    let mut source = MediaSrc::open(input).map_err(CodecError::from)?;
    let container = detect_container(input, &mut source)?;
    let checked = structure::validate(container, &mut source, input.len());
    let structure = match &checked {
        Ok(s) => s.clone(),
        Err(why) => {
            tracing::debug!(file = input.name(), why, "structure check failed; using ffprobe");
            structure::Structure::default()
        }
    };
    let mp4 = structure.mp4.clone().unwrap_or_default();
    // The structure walk moved the cursor; Symphonia must see the ID3 tag at the start.
    source.seek(SeekFrom::Start(0)).map_err(CodecError::from)?;

    let native = if checked.is_ok() {
        match catch_unwind(AssertUnwindSafe(|| probe_native(source, container, input.len(), &structure))) {
            Ok(Ok(found)) => Some(found),
            Ok(Err(why)) => {
                tracing::debug!(file = input.name(), why, "symphonia could not analyse; using ffprobe");
                None
            }
            Err(_) => {
                tracing::warn!(file = input.name(), "symphonia panicked on this input; using ffprobe");
                None
            }
        }
    } else {
        None
    };

    let probe = Probe { path, name: input.name(), container, len: input.len(), structure: &structure };
    let (mut analysis, decodable) = match native {
        Some((a, d)) if a.duration_s.is_some() || a.codec.is_lossless() => (a, d),
        Some((a, d)) => {
            // Lossy source without a duration: ffprobe estimates it from the bitstream.
            let probed = ffprobe(&probe, sink)?;
            let analysis = Analysis {
                duration_s: probed.duration_s,
                bitrate_bps: a.bitrate_bps.or(probed.bitrate_bps),
                speakers: a.speakers.or(probed.speakers),
                ..a
            };
            (analysis, d)
        }
        None => (ffprobe(&probe, sink)?, None),
    };
    if analysis.channels > 2 && analysis.speakers.is_none() {
        // Encoders receive the layout FFmpeg's decoder reports, which can differ from the header's
        // (FFmpeg reads 6-channel FLAC as 5.1(side)); only multichannel files pay for this probe.
        let speakers = probe_speakers(&probe, analysis.channels, sink)?;
        analysis.lfe = speakers.has_lfe().unwrap_or(analysis.lfe);
        analysis.speakers = Some(speakers);
    }
    if container == Container::Mp4 {
        analysis.video_streams = analysis.video_streams.max(mp4.video_tracks);
        analysis.protected |= mp4.protected;
    }
    if let Some(d) = analysis.duration_s {
        finish_bitrate(&mut analysis, input.len(), &structure, d);
    }
    check_limits(&analysis, input)?;
    Ok((analysis, decodable))
}

/// The container from the header, looking past a leading ID3v2 tag: one larger than the 4 KiB
/// sniff window hides whether FLAC, ADTS or MPEG audio follows it.
fn detect_container(input: &InputSource, source: &mut MediaSrc) -> Result<Container, CodecError> {
    let header = input.header();
    let sniffed = sniff::container(header);
    let behind_tag = if sniff::id3v2_len(header).is_some() {
        let start = structure::id3_prefix(source, input.len()).unwrap_or(0);
        let rest = input.len().saturating_sub(start);
        let mut payload = vec![0u8; usize::try_from(rest).map_or(SNIFF_LEN, |r| r.min(SNIFF_LEN))];
        source.seek(SeekFrom::Start(start)).and_then(|_| source.read_exact(&mut payload)).map_err(CodecError::from)?;
        sniff::container(&payload)
    } else {
        None
    };
    behind_tag
        .or(sniffed)
        .ok_or_else(|| CodecError::Unsupported(format!("{} is not a recognised audio file", input.name())))
}

fn finish_bitrate(a: &mut Analysis, len: u64, structure: &structure::Structure, duration_s: f64) {
    let metadata_bytes = structure.id3_len.max(a.cover_bytes()) + structure.trailing_len;
    a.audio_bytes = len.saturating_sub(metadata_bytes).max(1);
    if a.bitrate_bps.is_none() && duration_s > 0.0 {
        a.bitrate_bps = Some((a.audio_bytes as f64 * 8.0 / duration_s) as u64);
    }
}

fn check_limits(a: &Analysis, input: &InputSource) -> Result<(), CodecError> {
    if a.protected {
        return Err(CodecError::Unsupported(format!(
            "{} is DRM-protected (FairPlay); protected audio cannot be re-encoded",
            input.name()
        )));
    }
    if a.video_streams > 0 {
        return Err(CodecError::Unsupported(format!(
            "{} contains a video track; rename it to .mp4 so the video optimizer handles it",
            input.name()
        )));
    }
    if a.audio_streams == 0 || a.channels == 0 || a.sample_rate == 0 {
        return Err(CodecError::Corrupt(format!("{} has no decodable audio stream", input.name())));
    }
    if a.sample_rate > 768_000 || a.channels > 255 {
        return Err(CodecError::LimitExceeded(format!(
            "{}: {} Hz × {} channels is beyond any real recording",
            input.name(),
            a.sample_rate,
            a.channels
        )));
    }
    if let Some(d) = a.duration_s {
        if d > MAX_DURATION_S {
            return Err(CodecError::LimitExceeded(format!(
                "{} claims a duration of {:.0} hours (limit {:.0})",
                input.name(),
                d / 3600.0,
                MAX_DURATION_S / 3600.0
            )));
        }
        let pcm_bytes = d * f64::from(a.sample_rate) * f64::from(a.channels) * 2.0;
        if pcm_bytes / input.len().max(1) as f64 > MAX_EXPANSION {
            return Err(CodecError::LimitExceeded(format!(
                "{} would decode to {:.1} GB from {} bytes; refusing a likely decompression bomb",
                input.name(),
                pcm_bytes / 1e9,
                input.len()
            )));
        }
    }
    Ok(())
}

fn probe_native(
    source: MediaSrc,
    container: Container,
    len: u64,
    structure: &structure::Structure,
) -> Result<(Analysis, Option<Decodable>), String> {
    let id3_len = structure.id3_len;
    let mss = MediaSourceStream::new(Box::new(source), Default::default());
    let mut hint = Hint::new();
    hint.with_extension(match container {
        Container::Wav => "wav",
        Container::Aiff => "aiff",
        Container::Flac => "flac",
        Container::Mpa => "mp3",
        Container::Adts => "aac",
        Container::Mp4 => "m4a",
        Container::Ogg => "ogg",
    });
    let format_opts = FormatOptions { enable_gapless: true, ..Default::default() };
    let mut probed = symphonia::default::get_probe()
        .format(&hint, mss, &format_opts, &MetadataOptions::default())
        .map_err(|e| e.to_string())?;

    let mut gains = Gains::default();
    let mut covers = Vec::new();
    if let Some(mut log) = probed.metadata.get()
        && let Some(rev) = log.skip_to_latest()
    {
        collect_revision(rev, &mut gains, &mut covers);
    }
    let mut reader = probed.format;
    if let Some(rev) = reader.metadata().skip_to_latest() {
        collect_revision(rev, &mut gains, &mut covers);
    }

    let audio_streams = reader.tracks().iter().filter(|t| t.codec_params.codec != sc::CODEC_TYPE_NULL).count() as u32;
    let track = reader
        .default_track()
        .filter(|t| t.codec_params.codec != sc::CODEC_TYPE_NULL)
        .or_else(|| reader.tracks().iter().find(|t| t.codec_params.codec != sc::CODEC_TYPE_NULL))
        .ok_or("no audio track")?;
    let params = track.codec_params.clone();
    let track_id = track.id;

    let codec = native_codec(&params);
    let sample_rate = params.sample_rate.ok_or("unknown sample rate")?;
    let channels = params.channels.map(Channels::count).ok_or("unknown channel count")?;
    let lfe = params.channels.is_some_and(|c| c.contains(Channels::LFE1) || c.contains(Channels::LFE2));
    let mut frames = params.n_frames.filter(|&n| n > 0);
    if let (SourceCodec::Pcm { bits, .. }, Some(n)) = (codec, frames) {
        // A truncated WAV/AIFF declares more samples than the file holds.
        let bytes_per_frame = (u64::from(bits).div_ceil(8) * channels as u64).max(1);
        frames = Some(n.min(len.saturating_sub(id3_len) / bytes_per_frame)).filter(|&n| n > 0);
    }
    let duration_s = frames.map(|n| n as f64 / f64::from(sample_rate)).filter(|d| d.is_finite() && *d > 0.0);
    let bitrate_bps = match codec {
        SourceCodec::Pcm { bits, .. } => Some(u64::from(sample_rate) * channels as u64 * u64::from(bits)),
        _ => None,
    };
    let cover_streams = covers.len() as u32;
    let analysis = Analysis {
        container,
        codec,
        sample_rate,
        channels: channels as u16,
        lfe,
        // Symphonia's channel mask follows the container header; FFmpeg's view is probed later.
        speakers: None,
        bits: params.bits_per_sample.and_then(|b| u16::try_from(b).ok()).filter(|&b| b > 0),
        duration_s,
        bitrate_bps,
        audio_bytes: len.saturating_sub(id3_len + structure.trailing_len),
        trailing_tag_bytes: structure.trailing_len,
        audio_streams,
        video_streams: 0,
        covers,
        cover_streams,
        gains,
        protected: false,
    };
    let decodable = symphonia::default::get_codecs().get_codec(params.codec).is_some().then_some(Decodable {
        reader,
        track_id,
        params,
    });
    Ok((analysis, decodable))
}

fn native_codec(params: &CodecParameters) -> SourceCodec {
    let bits = params.bits_per_sample.and_then(|b| u16::try_from(b).ok());
    let pcm = |float: bool, default_bits: u16| SourceCodec::Pcm { float, bits: bits.unwrap_or(default_bits) };
    let c: CodecType = params.codec;
    match c {
        sc::CODEC_TYPE_FLAC => SourceCodec::Flac,
        sc::CODEC_TYPE_ALAC => SourceCodec::Alac,
        sc::CODEC_TYPE_WAVPACK => SourceCodec::WavPack,
        sc::CODEC_TYPE_MP3 => SourceCodec::Mp3,
        sc::CODEC_TYPE_MP2 => SourceCodec::Mp2,
        sc::CODEC_TYPE_MP1 => SourceCodec::Mp1,
        sc::CODEC_TYPE_AAC => SourceCodec::Aac,
        sc::CODEC_TYPE_VORBIS => SourceCodec::Vorbis,
        sc::CODEC_TYPE_OPUS => SourceCodec::Opus,
        sc::CODEC_TYPE_SPEEX => SourceCodec::Speex,
        sc::CODEC_TYPE_PCM_F32LE
        | sc::CODEC_TYPE_PCM_F32LE_PLANAR
        | sc::CODEC_TYPE_PCM_F32BE
        | sc::CODEC_TYPE_PCM_F32BE_PLANAR => pcm(true, 32),
        sc::CODEC_TYPE_PCM_F64LE
        | sc::CODEC_TYPE_PCM_F64LE_PLANAR
        | sc::CODEC_TYPE_PCM_F64BE
        | sc::CODEC_TYPE_PCM_F64BE_PLANAR => pcm(true, 64),
        sc::CODEC_TYPE_PCM_S32LE
        | sc::CODEC_TYPE_PCM_S32LE_PLANAR
        | sc::CODEC_TYPE_PCM_S32BE
        | sc::CODEC_TYPE_PCM_S32BE_PLANAR
        | sc::CODEC_TYPE_PCM_U32LE
        | sc::CODEC_TYPE_PCM_U32LE_PLANAR
        | sc::CODEC_TYPE_PCM_U32BE
        | sc::CODEC_TYPE_PCM_U32BE_PLANAR => pcm(false, 32),
        sc::CODEC_TYPE_PCM_S24LE
        | sc::CODEC_TYPE_PCM_S24LE_PLANAR
        | sc::CODEC_TYPE_PCM_S24BE
        | sc::CODEC_TYPE_PCM_S24BE_PLANAR
        | sc::CODEC_TYPE_PCM_U24LE
        | sc::CODEC_TYPE_PCM_U24LE_PLANAR
        | sc::CODEC_TYPE_PCM_U24BE
        | sc::CODEC_TYPE_PCM_U24BE_PLANAR => pcm(false, 24),
        sc::CODEC_TYPE_PCM_S16LE
        | sc::CODEC_TYPE_PCM_S16LE_PLANAR
        | sc::CODEC_TYPE_PCM_S16BE
        | sc::CODEC_TYPE_PCM_S16BE_PLANAR
        | sc::CODEC_TYPE_PCM_U16LE
        | sc::CODEC_TYPE_PCM_U16LE_PLANAR
        | sc::CODEC_TYPE_PCM_U16BE
        | sc::CODEC_TYPE_PCM_U16BE_PLANAR => pcm(false, 16),
        sc::CODEC_TYPE_PCM_S8 | sc::CODEC_TYPE_PCM_S8_PLANAR | sc::CODEC_TYPE_PCM_U8 | sc::CODEC_TYPE_PCM_U8_PLANAR => {
            pcm(false, 8)
        }
        _ => SourceCodec::Other,
    }
}

fn collect_revision(rev: &MetadataRevision, gains: &mut Gains, covers: &mut Vec<Cover>) {
    for tag in rev.tags() {
        let key = match tag.std_key {
            Some(StandardTagKey::ReplayGainTrackGain) => "REPLAYGAIN_TRACK_GAIN",
            Some(StandardTagKey::ReplayGainTrackPeak) => "REPLAYGAIN_TRACK_PEAK",
            Some(StandardTagKey::ReplayGainAlbumGain) => "REPLAYGAIN_ALBUM_GAIN",
            Some(StandardTagKey::ReplayGainAlbumPeak) => "REPLAYGAIN_ALBUM_PEAK",
            _ => tag.key.as_str(),
        };
        gains.absorb(key, &tag.value.to_string());
    }
    for visual in rev.visuals() {
        let data = visual.data.to_vec();
        let mime = if visual.media_type.is_empty() {
            metadata::sniff_image_mime(&data).to_owned()
        } else {
            visual.media_type.to_ascii_lowercase()
        };
        covers.push(Cover {
            mime,
            width: visual.dimensions.map_or(0, |s| s.width),
            height: visual.dimensions.map_or(0, |s| s.height),
            depth: visual.bits_per_pixel.map_or(0, |b| b.get()),
            picture_type: visual.usage.map_or(0, picture_type),
            data: Some(data),
        });
    }
}

/// ID3v2 / FLAC picture type for a Symphonia visual key.
fn picture_type(key: StandardVisualKey) -> u32 {
    match key {
        StandardVisualKey::FileIcon => 1,
        StandardVisualKey::OtherIcon => 2,
        StandardVisualKey::FrontCover => 3,
        StandardVisualKey::BackCover => 4,
        StandardVisualKey::Leaflet => 5,
        StandardVisualKey::Media => 6,
        StandardVisualKey::LeadArtistPerformerSoloist => 7,
        StandardVisualKey::ArtistPerformer => 8,
        StandardVisualKey::Conductor => 9,
        StandardVisualKey::BandOrchestra => 10,
        StandardVisualKey::Composer => 11,
        StandardVisualKey::Lyricist => 12,
        StandardVisualKey::RecordingLocation => 13,
        StandardVisualKey::RecordingSession => 14,
        StandardVisualKey::Performance => 15,
        StandardVisualKey::ScreenCapture => 16,
        StandardVisualKey::Illustration => 18,
        StandardVisualKey::BandArtistLogo => 19,
        StandardVisualKey::PublisherStudioLogo => 20,
    }
}

#[derive(Debug, Default, Deserialize)]
struct ProbeDoc {
    #[serde(default)]
    streams: Vec<ProbeStream>,
    #[serde(default)]
    format: Option<ProbeFormat>,
}

#[derive(Debug, Default, Deserialize)]
struct ProbeStream {
    #[serde(default)]
    codec_type: String,
    #[serde(default)]
    codec_name: String,
    sample_rate: Option<String>,
    channels: Option<u32>,
    #[serde(default)]
    channel_layout: String,
    bits_per_raw_sample: Option<String>,
    bits_per_sample: Option<u32>,
    bit_rate: Option<String>,
    duration: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    #[serde(default)]
    disposition: HashMap<String, i64>,
    #[serde(default)]
    tags: HashMap<String, String>,
}

#[derive(Debug, Default, Deserialize)]
struct ProbeFormat {
    duration: Option<String>,
    bit_rate: Option<String>,
    #[serde(default)]
    tags: HashMap<String, String>,
}

/// What an ffprobe run needs to know about the input.
struct Probe<'a> {
    path: &'a Path,
    name: &'a str,
    container: Container,
    len: u64,
    structure: &'a structure::Structure,
}

impl Probe<'_> {
    /// Runs ffprobe with `args` before the input; stdout on success.
    fn run(&self, args: &[&str], sink: &dyn ProgressSink) -> Result<Vec<u8>, CodecError> {
        let invocation = ToolInvocation {
            read_paths: vec![self.path.to_path_buf()],
            memory_limit: Some(512 << 20),
            stall_timeout: Duration::from_secs(30),
            total_timeout: Some(Duration::from_secs(60)),
            ..ToolInvocation::new("ffprobe")
        }
        .args(["-v", "error", "-hide_banner"])
        .args(args)
        .arg("-i")
        .arg(self.path.as_os_str());
        let out = host::host().run_tool(&invocation, sink, None)?;
        if out.exit_code != 0 {
            return Err(CodecError::Corrupt(format!(
                "{} could not be read as audio: {}",
                self.name,
                crate::ffmpeg::stderr_summary(&out.stderr)
            )));
        }
        Ok(out.stdout)
    }
}

fn ffprobe(probe: &Probe<'_>, sink: &dyn ProgressSink) -> Result<Analysis, CodecError> {
    let json = probe.run(&["-print_format", "json", "-show_format", "-show_streams"], sink)?;
    parse_ffprobe(&json, probe.container, probe.len, probe.structure)
        .map_err(|why| CodecError::Corrupt(format!("{}: {why}", probe.name)))
}

/// FFmpeg's channel layout of the first audio stream.
fn probe_speakers(probe: &Probe<'_>, channels: u16, sink: &dyn ProgressSink) -> Result<Speakers, CodecError> {
    let out =
        probe.run(&["-select_streams", "a:0", "-show_entries", "stream=channel_layout", "-of", "csv=p=0"], sink)?;
    let text = String::from_utf8_lossy(&out);
    Ok(Speakers::parse(text.lines().next().unwrap_or_default(), channels))
}

fn parse_ffprobe(
    json: &[u8],
    container: Container,
    len: u64,
    structure: &structure::Structure,
) -> Result<Analysis, String> {
    let doc: ProbeDoc = serde_json::from_slice(json).map_err(|e| format!("unreadable ffprobe report: {e}"))?;
    let num = |s: &Option<String>| {
        s.as_deref().and_then(|v| v.trim().parse::<f64>().ok()).filter(|v| v.is_finite() && *v > 0.0)
    };
    let attached = |s: &ProbeStream| s.disposition.get("attached_pic").copied().unwrap_or(0) != 0;

    let audio: Vec<&ProbeStream> = doc.streams.iter().filter(|s| s.codec_type == "audio").collect();
    let main = *audio.first().ok_or("no audio stream")?;
    let pictures: Vec<&ProbeStream> = doc.streams.iter().filter(|s| s.codec_type == "video" && attached(s)).collect();
    let video_streams = doc.streams.iter().filter(|s| s.codec_type == "video" && !attached(s)).count() as u32;

    let bits = main
        .bits_per_raw_sample
        .as_deref()
        .and_then(|b| b.parse::<u16>().ok())
        .filter(|&b| b > 0)
        .or(main.bits_per_sample.and_then(|b| u16::try_from(b).ok()))
        .unwrap_or(0);
    let codec = SourceCodec::from_ffmpeg(&main.codec_name, bits);
    let format = doc.format.unwrap_or_default();
    let duration_s = num(&main.duration).or_else(|| num(&format.duration));
    let channels = main.channels.unwrap_or(0);
    let sample_rate = num(&main.sample_rate).unwrap_or(0.0) as u32;
    let bitrate_bps = num(&main.bit_rate).or_else(|| num(&format.bit_rate)).map(|b| b as u64);

    let mut gains = Gains::default();
    for (k, v) in format.tags.iter().chain(main.tags.iter()) {
        gains.absorb(k, v);
    }
    let covers = pictures
        .iter()
        .map(|p| Cover {
            mime: metadata::mime_for_codec(&p.codec_name).to_owned(),
            data: None,
            width: p.width.unwrap_or(0),
            height: p.height.unwrap_or(0),
            depth: 24,
            picture_type: 3,
        })
        .collect::<Vec<_>>();
    let channels = u16::try_from(channels).unwrap_or(u16::MAX);
    let speakers = Speakers::parse(&main.channel_layout, channels);
    Ok(Analysis {
        container,
        codec,
        sample_rate,
        channels,
        lfe: speakers.has_lfe().unwrap_or_else(|| main.channel_layout.contains("LFE")),
        speakers: Some(speakers),
        bits: (bits > 0).then_some(bits),
        duration_s,
        bitrate_bps,
        audio_bytes: len.saturating_sub(structure.id3_len + structure.trailing_len),
        trailing_tag_bytes: structure.trailing_len,
        audio_streams: audio.len() as u32,
        video_streams,
        cover_streams: covers.len() as u32,
        covers,
        gains,
        protected: false,
    })
}

/// A seekable, `Sync` source over a file or in-memory bytes (Symphonia's `MediaSource`).
pub enum MediaSrc {
    File(File, u64),
    Bytes(Cursor<Arc<[u8]>>),
}

impl MediaSrc {
    pub fn open(input: &InputSource) -> io::Result<Self> {
        match (input.path(), input.bytes()) {
            (Some(path), _) => Self::open_path(path),
            (None, Some(bytes)) => Ok(MediaSrc::Bytes(Cursor::new(Arc::clone(bytes)))),
            (None, None) => Err(io::Error::new(io::ErrorKind::NotFound, "input has neither a path nor bytes")),
        }
    }

    fn open_path(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok(MediaSrc::File(file, len))
    }
}

impl Read for MediaSrc {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            MediaSrc::File(f, _) => f.read(buf),
            MediaSrc::Bytes(c) => c.read(buf),
        }
    }
}

impl Seek for MediaSrc {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match self {
            MediaSrc::File(f, _) => f.seek(pos),
            MediaSrc::Bytes(c) => c.seek(pos),
        }
    }
}

impl MediaSource for MediaSrc {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(match self {
            MediaSrc::File(_, len) => *len,
            MediaSrc::Bytes(c) => c.get_ref().len() as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffprobe_report_parsing() {
        let json = br#"{
          "streams": [
            {"index":0,"codec_name":"mp3","codec_type":"audio","sample_rate":"44100","channels":2,
             "channel_layout":"stereo","bit_rate":"320000","duration":"12.5",
             "tags":{"REPLAYGAIN_TRACK_GAIN":"-7.10 dB"}},
            {"index":1,"codec_name":"mjpeg","codec_type":"video","width":500,"height":500,
             "disposition":{"default":0,"attached_pic":1}}
          ],
          "format": {"duration":"12.6","bit_rate":"330000","tags":{"title":"x"}}
        }"#;
        let none = structure::Structure::default();
        let tagged = structure::Structure { id3_len: 1000, trailing_len: 128, mp4: None };
        let a = parse_ffprobe(json, Container::Mpa, 600_000, &tagged).unwrap();
        assert_eq!((a.audio_bytes, a.trailing_tag_bytes, a.speakers), (598_872, 128, Some(Speakers::Mask(3))));
        assert_eq!(a.codec, SourceCodec::Mp3);
        assert_eq!((a.sample_rate, a.channels, a.lfe), (44100, 2, false));
        assert_eq!(a.duration_s, Some(12.5));
        assert_eq!(a.bitrate_bps, Some(320_000));
        assert_eq!(a.video_streams, 0);
        assert_eq!(a.cover_streams, 1);
        assert_eq!(a.covers[0].mime, "image/jpeg");
        assert_eq!(a.gains.track_gain_db, Some(-7.1));

        let json = br#"{"streams":[{"codec_name":"pcm_f32le","codec_type":"audio","sample_rate":"48000",
            "channels":6,"channel_layout":"5.1(side)","bits_per_sample":32}],"format":{"duration":"1.0"}}"#;
        let a = parse_ffprobe(json, Container::Wav, 1_152_044, &none).unwrap();
        assert_eq!(a.codec, SourceCodec::Pcm { float: true, bits: 32 });
        assert!(a.lfe);
        assert_eq!(a.speakers, Some(Speakers::parse("5.1(side)", 6)));

        let json = br#"{"streams":[{"codec_name":"h264","codec_type":"video"},
            {"codec_name":"aac","codec_type":"audio","sample_rate":"48000","channels":2}]}"#;
        assert_eq!(parse_ffprobe(json, Container::Mp4, 10, &none).unwrap().video_streams, 1);
        assert!(parse_ffprobe(br#"{"streams":[]}"#, Container::Mp4, 10, &none).is_err());
        assert!(parse_ffprobe(b"not json", Container::Mp4, 10, &none).is_err());
    }

    #[test]
    fn ffmpeg_codec_names() {
        assert_eq!(SourceCodec::from_ffmpeg("pcm_s24le", 0), SourceCodec::Pcm { float: false, bits: 24 });
        assert_eq!(SourceCodec::from_ffmpeg("pcm_s32le", 24), SourceCodec::Pcm { float: false, bits: 24 });
        assert_eq!(SourceCodec::from_ffmpeg("pcm_mulaw", 8), SourceCodec::Other);
        assert_eq!(SourceCodec::from_ffmpeg("mp3float", 0), SourceCodec::Mp3);
        assert!(SourceCodec::from_ffmpeg("alac", 0).is_lossless());
        assert!(!SourceCodec::from_ffmpeg("adpcm_ms", 0).is_lossless());
    }
}
