//! The policy: which encoder, container and rate a file gets. Pure functions over the analysis
//! and the settings, so every rule is unit-tested without FFmpeg.
//!
//! - Lossless: lossless sources stay lossless (WAV/AIFF → FLAC level 8, FLAC → FLAC with an
//!   exhaustive prediction search; float, > 24-bit or > 8-channel PCM → WavPack, which stores them
//!   bit-exact where FLAC cannot; ALAC stays ALAC for Apple Music libraries); lossy sources are
//!   only remuxed.
//! - Balanced: lossless sources → Opus at BITRATE; lossy sources are re-encoded only when their
//!   bitrate is at least 1.35× the target (a generation loss must buy a real saving), otherwise
//!   remuxed so tags and pictures can still be stripped.
//! - Aggressive: as Balanced with the target capped at 128 kbps and a 1.2× margin.
//! - FORMAT overrides the output codec; MAX SIZE beats intensity except where FORMAT
//!   pins a lossless or same-codec result. A remux that misses MAX SIZE is re-encoded, and when
//!   kept cover art takes much of the budget AAC in M4A replaces Opus (Ogg stores it as base64).
//! - Surround is never remixed: layouts libopus rejects are relabelled when only the side/back
//!   naming differs, otherwise every channel is kept discretely.

use lighter_plugin_sdk::CodecError;
use lighter_plugin_sdk::common::{Intensity, MetadataMode};

use crate::analysis::{Analysis, SourceCodec};
use crate::layout::{self, Mapping, Speakers};
use crate::metadata::Cover;
use crate::params::{FormatChoice, Settings};
use crate::sniff::Container;

/// Re-encode a lossy source only when it is at least this much above the target.
const MARGIN_BALANCED: f64 = 1.35;
const MARGIN_AGGRESSIVE: f64 = 1.2;
/// Lowest stereo-equivalent rates the target-size solver may use.
const FLOOR_OPUS_KBPS: f64 = 48.0;
const FLOOR_AAC_KBPS: f64 = 64.0;
const FLOOR_MP3_KBPS: f64 = 64.0;
const FLOOR_VORBIS_KBPS: f64 = 64.0;
/// Container framing on top of the codec bitrate (Ogg pages, MP4 sample tables), measured ≈ 1-1.5%.
const CONTAINER_OVERHEAD: f64 = 0.02;
/// Headers, sample-table slack and the encoder tag.
const FIXED_OVERHEAD_BYTES: f64 = 4096.0;
/// Note on a stream copy.
const COPIED: &str = "audio copied unchanged";
/// The note the solver contract expects when MAX SIZE is missed.
pub const TARGET_MISSED: &str = "target not reachable";

/// LAME VBR levels (V0…V9) and their typical stereo bitrates.
const MP3_VBR_KBPS: [f64; 10] = [245.0, 225.0, 190.0, 175.0, 165.0, 130.0, 115.0, 100.0, 85.0, 65.0];
/// MP3 needs about 1.2× the bits of Opus/AAC for the same transparency, so BITRATE (an
/// Opus/AAC rate) picks the LAME level that sounds alike: 160 → V2 (Balanced), 128 → V4
/// (Aggressive).
const MP3_EFFICIENCY: f64 = 1.2;
/// AAC needs about 1.3× Opus's bitrate for the same quality at the rates MAX SIZE forces.
const OPUS_OVER_AAC: f64 = 1.3;
/// libvorbis quality levels −1…10 and their nominal stereo bitrates.
const VORBIS_Q_KBPS: [(i8, f64); 12] = [
    (-1, 48.0),
    (0, 64.0),
    (1, 80.0),
    (2, 96.0),
    (3, 112.0),
    (4, 128.0),
    (5, 160.0),
    (6, 192.0),
    (7, 224.0),
    (8, 256.0),
    (9, 320.0),
    (10, 500.0),
];

/// A lossy output codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lossy {
    Opus,
    Aac,
    Mp3,
    Vorbis,
}

impl Lossy {
    fn label(self) -> &'static str {
        match self {
            Lossy::Opus => "Opus",
            Lossy::Aac => "AAC",
            Lossy::Mp3 => "MP3",
            Lossy::Vorbis => "Vorbis",
        }
    }

    fn floor_kbps(self) -> f64 {
        match self {
            Lossy::Opus => FLOOR_OPUS_KBPS,
            Lossy::Aac => FLOOR_AAC_KBPS,
            Lossy::Mp3 => FLOOR_MP3_KBPS,
            Lossy::Vorbis => FLOOR_VORBIS_KBPS,
        }
    }

    /// The lossy codec a source already uses, when Lighter can re-encode into it.
    fn of(codec: SourceCodec) -> Option<Lossy> {
        match codec {
            SourceCodec::Opus => Some(Lossy::Opus),
            SourceCodec::Aac => Some(Lossy::Aac),
            SourceCodec::Mp3 => Some(Lossy::Mp3),
            SourceCodec::Vorbis => Some(Lossy::Vorbis),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mp3Rate {
    /// LAME `-V` level.
    Vbr(u8),
    /// Average bitrate in kbps (target-size mode).
    Abr(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VorbisRate {
    Quality(i8),
    Abr(u32),
}

/// What FFmpeg does to the audio stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoder {
    /// Stream copy (remux): no generation loss; tags and pictures can still change.
    Copy,
    /// Decode and write PCM again so Keep can trim WAV/AIFF between packet boundaries.
    Pcm(&'static str),
    /// FLAC level 8; `search` adds the exhaustive prediction-order search, `bits32` permits
    /// 32-bit output (FFmpeg marks it experimental).
    Flac {
        search: bool,
        bits32: bool,
    },
    WavPack,
    Alac,
    /// `constrained` selects constrained VBR, which lands on the requested size.
    Opus {
        kbps: u32,
        constrained: bool,
    },
    Aac {
        kbps: u32,
    },
    Mp3(Mp3Rate),
    Vorbis(VorbisRate),
}

impl Encoder {
    pub fn is_lossy(self) -> bool {
        matches!(self, Encoder::Opus { .. } | Encoder::Aac { .. } | Encoder::Mp3(_) | Encoder::Vorbis(_))
    }

    pub fn is_lossless_encode(self) -> bool {
        matches!(self, Encoder::Flac { .. } | Encoder::WavPack | Encoder::Alac | Encoder::Pcm(_))
    }

    fn lossy(self) -> Option<Lossy> {
        match self {
            Encoder::Opus { .. } => Some(Lossy::Opus),
            Encoder::Aac { .. } => Some(Lossy::Aac),
            Encoder::Mp3(_) => Some(Lossy::Mp3),
            Encoder::Vorbis(_) => Some(Lossy::Vorbis),
            _ => None,
        }
    }
}

/// FFmpeg muxer of the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Muxer {
    Wav,
    Aiff,
    Flac,
    Mp3,
    Mp2,
    Adts,
    /// MP4 with the iTunes `M4A ` brand.
    Ipod,
    Mp4,
    Ogg,
    Opus,
    WavPack,
}

impl Muxer {
    pub fn ffmpeg_name(self) -> &'static str {
        match self {
            Muxer::Wav => "wav",
            Muxer::Aiff => "aiff",
            Muxer::Flac => "flac",
            Muxer::Mp3 => "mp3",
            Muxer::Mp2 => "mp2",
            Muxer::Adts => "adts",
            Muxer::Ipod => "ipod",
            Muxer::Mp4 => "mp4",
            Muxer::Ogg => "ogg",
            Muxer::Opus => "opus",
            Muxer::WavPack => "wv",
        }
    }

    fn extensions(self) -> &'static [&'static str] {
        match self {
            Muxer::Wav => &["wav", "wave", "bwf", "rf64"],
            Muxer::Aiff => &["aiff", "aif", "aifc"],
            Muxer::Flac => &["flac"],
            Muxer::Mp3 => &["mp3"],
            Muxer::Mp2 => &["mp2", "mpa", "mp1"],
            Muxer::Adts => &["aac", "adts"],
            Muxer::Ipod | Muxer::Mp4 => &["m4a", "m4b", "m4r", "mp4"],
            Muxer::Ogg => &["ogg", "oga", "spx"],
            Muxer::Opus => &["opus", "ogg", "oga"],
            Muxer::WavPack => &["wv"],
        }
    }

    /// Writes attached pictures as such (ID3 APIC, FLAC PICTURE, MP4 `covr`).
    pub fn holds_pictures(self) -> bool {
        matches!(self, Muxer::Mp3 | Muxer::Flac | Muxer::Ipod | Muxer::Mp4 | Muxer::Aiff)
    }

    /// Writes tags at all; FFmpeg's MP2 muxer writes bare frames (and rejects picture streams).
    pub fn holds_tags(self) -> bool {
        self != Muxer::Mp2
    }

    /// Carries pictures as a `METADATA_BLOCK_PICTURE` comment instead.
    pub fn picture_as_comment(self) -> bool {
        matches!(self, Muxer::Ogg | Muxer::Opus)
    }

    /// Holds a single audio stream.
    pub fn single_stream(self) -> bool {
        !matches!(self, Muxer::Ipod | Muxer::Mp4 | Muxer::Ogg | Muxer::Opus)
    }

    pub fn label(self) -> &'static str {
        match self {
            Muxer::Wav => "WAV",
            Muxer::Aiff => "AIFF",
            Muxer::Flac => "FLAC",
            Muxer::Mp3 | Muxer::Mp2 => "MPEG audio",
            Muxer::Adts => "raw AAC",
            Muxer::Ipod | Muxer::Mp4 => "M4A",
            Muxer::Ogg | Muxer::Opus => "Ogg",
            Muxer::WavPack => "WavPack",
        }
    }

    /// The input's own extension when it suits this muxer, else the default one.
    fn extension_for(self, input_ext: &str) -> String {
        let exts = self.extensions();
        if exts.contains(&input_ext) { input_ext.to_owned() } else { exts[0].to_owned() }
    }
}

/// The decided output for one pass.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub encoder: Encoder,
    pub muxer: Muxer,
    /// Lowercase, without the dot.
    pub extension: String,
    /// Resample to this rate (only where the output codec requires it).
    pub sample_rate: Option<u32>,
    /// MP3 holds at most two channels.
    pub downmix_stereo: bool,
    /// `channelmap` filter that relabels the decoded layout to one the encoder writes.
    pub channel_map: Option<String>,
    /// Opus channel mapping family 255: channels stored without speaker positions.
    pub discrete_channels: bool,
    /// Short human notes for the result.
    pub notes: Vec<String>,
}

impl Plan {
    fn new(encoder: Encoder, muxer: Muxer, extension: String) -> Self {
        Plan {
            encoder,
            muxer,
            extension,
            sample_rate: None,
            downmix_stereo: false,
            channel_map: None,
            discrete_channels: false,
            notes: Vec::new(),
        }
    }

    fn note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    /// Replaces the generic notes with one that says why.
    fn explained(mut self, why: impl Into<String>) -> Self {
        self.notes = vec![why.into()];
        self
    }

    /// Expected output bitrate in bits/s for lossy encodes.
    pub fn nominal_bps(&self, a: &Analysis) -> Option<f64> {
        let mono = a.channels == 1;
        Some(match self.encoder {
            Encoder::Opus { kbps, .. } | Encoder::Aac { kbps } => f64::from(kbps) * 1000.0,
            Encoder::Mp3(Mp3Rate::Abr(kbps)) | Encoder::Vorbis(VorbisRate::Abr(kbps)) => f64::from(kbps) * 1000.0,
            Encoder::Mp3(Mp3Rate::Vbr(v)) => MP3_VBR_KBPS[v as usize] * 1000.0 * if mono { 0.6 } else { 1.0 },
            Encoder::Vorbis(VorbisRate::Quality(q)) => {
                let kbps = VORBIS_Q_KBPS.iter().find(|(lvl, _)| *lvl == q).map_or(128.0, |(_, k)| *k);
                kbps * 1000.0 * channel_factor(a.channels, a.lfe)
            }
            _ => return None,
        })
    }
}

/// Bitrate multiplier from stereo to the file's layout: mono needs a little more than half, each
/// channel beyond a stereo pair adds 0.35, an LFE channel 0.1.
pub fn channel_factor(channels: u16, lfe: bool) -> f64 {
    match channels {
        0 | 1 => 0.6,
        2 => 1.0,
        n => {
            let full = f64::from(n) - if lfe { 1.0 } else { 0.0 };
            1.0 + 0.35 * (full - 2.0).max(0.0) + if lfe { 0.1 } else { 0.0 }
        }
    }
}

/// Per-channel ceiling for narrow-band sources: a 16 kHz voice memo does not need music rates.
fn bandwidth_cap_kbps(sample_rate: u32) -> Option<f64> {
    match sample_rate {
        0..=8_000 => Some(24.0),
        8_001..=12_000 => Some(32.0),
        12_001..=16_000 => Some(40.0),
        16_001..=24_000 => Some(64.0),
        24_001..=32_000 => Some(96.0),
        _ => None,
    }
}

/// Total kbps for `codec` given the stereo-equivalent target.
fn scaled_kbps(a: &Analysis, codec: Lossy, stereo_kbps: f64) -> f64 {
    let channels = out_channels(a, codec);
    let mut kbps = stereo_kbps * channel_factor(channels, a.lfe && channels > 2);
    if let Some(cap) = bandwidth_cap_kbps(a.sample_rate) {
        kbps = kbps.min(cap * f64::from(channels));
    }
    clamp_kbps(a, codec, kbps)
}

fn clamp_kbps(a: &Analysis, codec: Lossy, kbps: f64) -> f64 {
    let ch = f64::from(out_channels(a, codec));
    let (lo, hi) = match codec {
        // libopus: 6 kbps minimum, 256 kbps per channel maximum.
        Lossy::Opus => (6.0, 256.0 * ch),
        // FFmpeg's AAC encoder: at most 6144 bits per channel per 1024-sample frame.
        Lossy::Aac => (8.0 * ch, 6.144 * f64::from(aac_rate(a.sample_rate)) / 1024.0 * ch),
        Lossy::Mp3 => (8.0, if mp3_rate(a.sample_rate) >= 32_000 { 320.0 } else { 160.0 }),
        Lossy::Vorbis => (32.0 * ch.min(2.0), 250.0 * ch),
    };
    kbps.clamp(lo, hi.max(lo))
}

fn out_channels(a: &Analysis, codec: Lossy) -> u16 {
    if codec == Lossy::Mp3 { a.channels.min(2) } else { a.channels }
}

/// AAC sample rates top out at 96 kHz.
fn aac_rate(sr: u32) -> u32 {
    match sr {
        0..=7_350 => 8_000,
        96_001.. if sr.is_multiple_of(11_025) => 88_200,
        96_001.. => 96_000,
        _ => sr,
    }
}

/// LAME supports the MPEG-1/2/2.5 rates only.
fn mp3_rate(sr: u32) -> u32 {
    const RATES: [u32; 9] = [8_000, 11_025, 12_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000];
    if RATES.contains(&sr) {
        return sr;
    }
    if sr > 48_000 {
        return if sr.is_multiple_of(11_025) { 44_100 } else { 48_000 };
    }
    RATES.into_iter().find(|&r| r >= sr).unwrap_or(48_000)
}

fn mp3_vbr_level(stereo_kbps: f64) -> u8 {
    let mut best = 0;
    for (v, kbps) in MP3_VBR_KBPS.iter().enumerate() {
        if (kbps - stereo_kbps).abs() < (MP3_VBR_KBPS[best] - stereo_kbps).abs() {
            best = v;
        }
    }
    best as u8
}

fn vorbis_quality(per_stereo_kbps: f64) -> i8 {
    VORBIS_Q_KBPS
        .iter()
        .min_by(|a, b| (a.1 - per_stereo_kbps).abs().total_cmp(&(b.1 - per_stereo_kbps).abs()))
        .map_or(4, |(q, _)| *q)
}

/// A lossy encode of `a` into `codec`. `keep_container` re-uses the source container and
/// extension (FORMAT = Keep).
fn lossy(a: &Analysis, codec: Lossy, stereo_kbps: f64, input_ext: &str, keep_container: bool) -> Plan {
    let kbps = scaled_kbps(a, codec, stereo_kbps);
    let (encoder, muxer, rate) = match codec {
        Lossy::Opus => {
            let ext = if keep_container { Muxer::Opus.extension_for(input_ext) } else { "opus".into() };
            let plan = Plan::new(Encoder::Opus { kbps: kbps.round() as u32, constrained: false }, Muxer::Opus, ext);
            return finish_lossy(a, plan, codec, opus_resample(a.sample_rate));
        }
        Lossy::Aac => {
            let muxer = if keep_container && a.container == Container::Adts { Muxer::Adts } else { Muxer::Ipod };
            (Encoder::Aac { kbps: kbps.round() as u32 }, muxer, aac_rate(a.sample_rate))
        }
        Lossy::Mp3 => {
            let level = mp3_vbr_level(stereo_kbps * MP3_EFFICIENCY);
            (Encoder::Mp3(Mp3Rate::Vbr(level)), Muxer::Mp3, mp3_rate(a.sample_rate))
        }
        Lossy::Vorbis => {
            let per_stereo = kbps / channel_factor(a.channels, a.lfe);
            (Encoder::Vorbis(VorbisRate::Quality(vorbis_quality(per_stereo))), Muxer::Ogg, a.sample_rate)
        }
    };
    let ext = if keep_container { muxer.extension_for(input_ext) } else { muxer.extensions()[0].to_owned() };
    finish_lossy(a, Plan::new(encoder, muxer, ext), codec, (rate != a.sample_rate).then_some(rate))
}

fn finish_lossy(a: &Analysis, mut plan: Plan, codec: Lossy, sample_rate: Option<u32>) -> Plan {
    plan.sample_rate = sample_rate;
    (plan.channel_map, plan.discrete_channels) = speaker_layout(a, codec);
    if codec == Lossy::Mp3 && a.channels > 2 {
        plan.downmix_stereo = true;
        plan.notes.push(format!("downmixed {} channels to stereo (MP3 holds two)", a.channels));
    }
    let rate = match plan.encoder {
        Encoder::Mp3(Mp3Rate::Vbr(v)) => format!("V{v}"),
        Encoder::Vorbis(VorbisRate::Quality(q)) => format!("q{q}"),
        _ => plan.nominal_bps(a).map_or_else(String::new, |b| format!("{:.0} kbps", b / 1000.0)),
    };
    plan.notes.insert(0, format!("{} {rate}", codec.label()));
    plan
}

/// The `channelmap` relabel a lossy encoder needs, and whether Opus must store the channels
/// discretely (channel mapping family 255).
///
/// libopus accepts only the Vorbis layouts, and FFmpeg decodes every 6-channel FLAC as
/// `5.1(side)`, which it rejects. The same speakers under the other side/back convention are
/// relabelled sample-for-sample; layouts with other speakers (2.1, 4.0, 7.1(wide), …) keep every
/// channel discretely instead of being remixed. AAC accepts any layout but writes the side
/// variants without a standard configuration, so those are relabelled too.
fn speaker_layout(a: &Analysis, codec: Lossy) -> (Option<String>, bool) {
    if a.channels <= 2 {
        return (None, false);
    }
    let vorbis = layout::VORBIS.get(usize::from(a.channels) - 3);
    let mapped = match (a.speakers, vorbis) {
        (Some(Speakers::Mask(mask)), Some(&(target, name))) => layout::map_to(mask, target, name),
        _ => None,
    };
    match codec {
        Lossy::Opus => match (a.speakers, mapped) {
            (_, Some(Mapping::Exact)) => (None, false),
            (_, Some(Mapping::Filter(filter))) => (Some(filter), false),
            // libopus assumes the Vorbis order for a layout FFmpeg leaves unspecified.
            (None | Some(Speakers::Unspecified), None) if vorbis.is_some() => (None, false),
            _ => (None, true),
        },
        Lossy::Aac if (4..=6).contains(&a.channels) => match mapped {
            Some(Mapping::Filter(filter)) => (Some(filter), false),
            _ => (None, false),
        },
        _ => (None, false),
    }
}

/// libopus encodes 8, 12, 16, 24 and 48 kHz natively; other rates are resampled to 48 kHz.
fn opus_resample(sample_rate: u32) -> Option<u32> {
    (!matches!(sample_rate, 8_000 | 12_000 | 16_000 | 24_000 | 48_000)).then_some(48_000)
}

/// Stream copy into the source container.
fn remux(a: &Analysis, input_ext: &str) -> Plan {
    let muxer = match (a.container, a.codec) {
        (Container::Wav, _) => Muxer::Wav,
        (Container::Aiff, _) => Muxer::Aiff,
        (Container::Flac, _) => Muxer::Flac,
        (Container::Mpa, SourceCodec::Mp2 | SourceCodec::Mp1) => Muxer::Mp2,
        (Container::Mpa, _) => Muxer::Mp3,
        (Container::Adts, _) => Muxer::Adts,
        (Container::Mp4, SourceCodec::Aac | SourceCodec::Alac) => Muxer::Ipod,
        (Container::Mp4, _) => Muxer::Mp4,
        (Container::Ogg, SourceCodec::Opus) => Muxer::Opus,
        (Container::Ogg, _) => Muxer::Ogg,
    };
    Plan::new(Encoder::Copy, muxer, muxer.extension_for(input_ext)).note(COPIED)
}

/// Lossless output for a lossless source: FLAC when FLAC stores it bit-exact, else WavPack.
fn lossless(a: &Analysis, flac_source: bool) -> Plan {
    let (float, bits) = match a.codec {
        SourceCodec::Pcm { float, bits } => (float, bits),
        _ => (false, a.bits.unwrap_or(16)),
    };
    let wavpack_reason = if float {
        Some("float samples")
    } else if a.channels > 8 {
        Some("more than 8 channels")
    } else if a.sample_rate > 655_350 {
        Some("this sample rate")
    } else if bits > 24 && !flac_source {
        // FFmpeg writes 32-bit FLAC only as "experimental"; WavPack is the established format.
        Some("32-bit samples")
    } else {
        None
    };
    if let Some(why) = wavpack_reason {
        return Plan::new(Encoder::WavPack, Muxer::WavPack, "wv".into())
            .note(format!("WavPack: FLAC cannot store {why} bit-exact"));
    }
    let encoder = Encoder::Flac { search: flac_source, bits32: bits > 24 };
    let note = if flac_source { "FLAC level 8, exhaustive search" } else { "FLAC level 8" };
    Plan::new(encoder, Muxer::Flac, "flac".into()).note(note)
}

/// ALAC re-encoded at FFmpeg's strongest setting, in the source's M4A flavour.
fn alac(input_ext: &str) -> Plan {
    Plan::new(Encoder::Alac, Muxer::Ipod, Muxer::Ipod.extension_for(input_ext)).note("ALAC")
}

fn margin(intensity: Intensity) -> f64 {
    if intensity == Intensity::Aggressive { MARGIN_AGGRESSIVE } else { MARGIN_BALANCED }
}

/// Re-encode a lossy source into `codec` only when it is well above the target.
fn reencode_if_worth(a: &Analysis, s: &Settings, codec: Lossy, input_ext: &str, keep_container: bool) -> Plan {
    let candidate = lossy(a, codec, s.stereo_kbps, input_ext, keep_container);
    let worth = match (a.bitrate_bps, candidate.nominal_bps(a)) {
        (Some(src), Some(out)) => src as f64 >= out * margin(s.intensity),
        _ => false,
    };
    if worth {
        return candidate;
    }
    let kept = match a.bitrate_bps {
        Some(bps) => {
            format!("kept {} at {} kbps: re-encoding would cost quality for little gain", a.codec.label(), bps / 1000)
        }
        None => format!("kept {}: bitrate unknown, re-encoding skipped", a.codec.label()),
    };
    remux(a, input_ext).explained(kept)
}

/// The plan for one file before MAX SIZE is considered.
pub fn decide(a: &Analysis, s: &Settings, input_ext: &str) -> Result<Plan, CodecError> {
    let lossless_src = a.codec.is_lossless();
    let mut plan = match s.format {
        // ALAC stays ALAC: FLAC would save a few percent but drop out of Apple Music libraries.
        FormatChoice::Auto if a.codec == SourceCodec::Alac && s.intensity == Intensity::Lossless => alac(input_ext),
        FormatChoice::Auto if lossless_src && s.intensity == Intensity::Lossless => {
            lossless(a, a.codec == SourceCodec::Flac)
        }
        FormatChoice::Auto if lossless_src => lossy(a, Lossy::Opus, s.stereo_kbps, input_ext, false),
        FormatChoice::Auto if s.intensity == Intensity::Lossless => remux(a, input_ext),
        FormatChoice::Auto => reencode_if_worth(a, s, Lossy::Opus, input_ext, false),

        FormatChoice::Keep => match a.codec {
            SourceCodec::Pcm { .. } => remux(a, input_ext),
            SourceCodec::Flac => {
                let mut plan = lossless(a, true);
                if plan.encoder != Encoder::WavPack && a.container == Container::Ogg {
                    plan.muxer = Muxer::Ogg;
                    plan.extension = Muxer::Ogg.extension_for(input_ext);
                }
                plan
            }
            SourceCodec::Alac => alac(input_ext),
            codec => match Lossy::of(codec) {
                Some(_) if s.intensity == Intensity::Lossless => remux(a, input_ext),
                Some(same) => reencode_if_worth(a, s, same, input_ext, true),
                None => remux(a, input_ext),
            },
        },

        FormatChoice::Flac => {
            let mut plan = lossless(a, a.codec == SourceCodec::Flac);
            if plan.encoder == Encoder::WavPack {
                if a.channels > 8 {
                    return Err(CodecError::Unsupported(format!(
                        "FLAC holds at most 8 channels and this file has {}; set FORMAT to Auto to keep it \
                         lossless as WavPack",
                        a.channels
                    )));
                }
                // FORMAT pins FLAC: float becomes 24-bit integer, 32-bit stays 32-bit.
                let float = matches!(a.codec, SourceCodec::Pcm { float: true, .. });
                plan = Plan::new(Encoder::Flac { search: false, bits32: !float }, Muxer::Flac, "flac".into())
                    .note("FLAC level 8");
                if float {
                    plan.notes.push("float samples rounded to 24-bit (FLAC stores integers)".into());
                }
            }
            plan
        }
        FormatChoice::Wav => {
            let encoder = match a.codec {
                SourceCodec::Pcm { float: true, bits: 64 } => "pcm_f64le",
                SourceCodec::Pcm { float: true, .. } => "pcm_f32le",
                SourceCodec::Pcm { bits: 32, .. } => "pcm_s32le",
                _ if a.bits.is_some_and(|n| n > 16) || matches!(a.codec, SourceCodec::Pcm { bits: 24, .. }) => {
                    "pcm_s24le"
                }
                _ => "pcm_s16le",
            };
            Plan::new(Encoder::Pcm(encoder), Muxer::Wav, "wav".into())
        }

        FormatChoice::Opus => requested_lossy(a, s, Lossy::Opus, input_ext),
        FormatChoice::Aac => requested_lossy(a, s, Lossy::Aac, input_ext),
        FormatChoice::Mp3 => requested_lossy(a, s, Lossy::Mp3, input_ext),
    };
    if s.intensity == Intensity::Lossless && plan.encoder.is_lossy() {
        plan.notes.push(format!("lossy {} as requested by FORMAT", plan.encoder.lossy().map_or("", Lossy::label)));
    }
    check_streams(a, &plan)?;
    Ok(plan)
}

/// FORMAT names a lossy codec: a source already in it is treated like FORMAT = Keep.
fn requested_lossy(a: &Analysis, s: &Settings, want: Lossy, input_ext: &str) -> Plan {
    let lossless_src = a.codec.is_lossless();
    if !lossless_src && Lossy::of(a.codec) == Some(want) {
        return if s.intensity == Intensity::Lossless {
            remux(a, input_ext)
        } else {
            reencode_if_worth(a, s, want, input_ext, true)
        };
    }
    // A transcode never asks for more bits than the lossy source has.
    let mut kbps = s.stereo_kbps;
    if let (false, Some(src)) = (lossless_src, a.bitrate_bps) {
        let efficiency = if want == Lossy::Mp3 { MP3_EFFICIENCY } else { 1.0 };
        kbps = kbps.min(src as f64 / 1000.0 / channel_factor(a.channels, a.lfe) / efficiency);
    }
    lossy(a, want, kbps, input_ext, false)
}

/// Replace a copy-only plan with a sample-accurate encode. Stream copy can leave samples
/// outside the requested interval and can even start MP3 in the middle of a bit reservoir.
pub fn for_trim(a: &Analysis, s: &Settings, input_ext: &str) -> Result<Plan, CodecError> {
    let plan = match s.format {
        FormatChoice::Keep if matches!(a.codec, SourceCodec::Pcm { .. }) => {
            let (muxer, encoder) = pcm_encoder(a)?;
            Plan::new(Encoder::Pcm(encoder), muxer, muxer.extension_for(input_ext))
        }
        FormatChoice::Keep if s.intensity == Intensity::Lossless => {
            return Err(CodecError::Unsupported(
                "Trimming this format requires re-encoding. Choose Auto or Balanced.".into(),
            ));
        }
        FormatChoice::Keep => {
            let codec = Lossy::of(a.codec)
                .ok_or_else(|| CodecError::Unsupported("Choose Auto to trim this audio format".into()))?;
            lossy(a, codec, s.stereo_kbps, input_ext, true)
        }
        FormatChoice::Auto if s.intensity == Intensity::Lossless => {
            // WavPack stores the decoder's floating-point output without another lossy encode.
            Plan::new(Encoder::WavPack, Muxer::WavPack, "wv".into())
        }
        FormatChoice::Flac => lossless(a, false),
        _ => {
            let codec = match s.format {
                FormatChoice::Aac => Lossy::Aac,
                FormatChoice::Mp3 => Lossy::Mp3,
                _ => Lossy::Opus,
            };
            lossy(a, codec, s.stereo_kbps, input_ext, false)
        }
    };
    check_streams(a, &plan)?;
    Ok(plan)
}

fn pcm_encoder(a: &Analysis) -> Result<(Muxer, &'static str), CodecError> {
    let SourceCodec::Pcm { float, bits } = a.codec else { unreachable!() };
    let aiff = a.container == Container::Aiff;
    let codec = match (float, bits, aiff) {
        (false, 8, false) => "pcm_u8",
        (false, 8, true) => "pcm_s8",
        (false, 16, false) => "pcm_s16le",
        (false, 16, true) => "pcm_s16be",
        (false, 24, false) => "pcm_s24le",
        (false, 24, true) => "pcm_s24be",
        (false, 32, false) => "pcm_s32le",
        (false, 32, true) => "pcm_s32be",
        (true, 32, false) => "pcm_f32le",
        (true, 32, true) => "pcm_f32be",
        (true, 64, false) => "pcm_f64le",
        (true, 64, true) => "pcm_f64be",
        _ => return Err(CodecError::Unsupported("Choose Auto to trim this PCM format".into())),
    };
    Ok((if aiff { Muxer::Aiff } else { Muxer::Wav }, codec))
}

fn check_streams(a: &Analysis, plan: &Plan) -> Result<(), CodecError> {
    if a.audio_streams > 1 && plan.muxer.single_stream() {
        return Err(CodecError::Unsupported(format!(
            "this file has {} audio tracks and {} holds one; set FORMAT to Opus or AAC to keep every track",
            a.audio_streams,
            plan.muxer.label()
        )));
    }
    Ok(())
}

/// Result of applying MAX SIZE to a plan.
#[derive(Debug, Clone, PartialEq)]
pub enum Fit {
    /// The plan as decided; it is expected to fit (or cannot be predicted: lossless encodes).
    Keep(Plan),
    /// The plan was rewritten to a constrained lossy encode at the solver's bitrate.
    Constrained { plan: Plan, kbps: f64, at_floor: bool },
    /// Nothing the settings allow can reach the target; the plan runs as decided.
    Unreachable(Plan),
}

/// Bytes the kept metadata will take in the output.
pub fn kept_metadata_bytes(a: &Analysis, mode: MetadataMode, muxer: Muxer) -> f64 {
    match mode {
        MetadataMode::Strip => 512.0,
        MetadataMode::Keep => {
            let pictures = a.cover_bytes() as f64;
            2048.0 + if muxer.picture_as_comment() { pictures * 4.0 / 3.0 } else { pictures }
        }
    }
}

/// kbps that makes `duration_s` of audio plus overheads fit `target_bytes`.
pub fn target_kbps(target_bytes: u64, duration_s: f64, metadata_bytes: f64) -> Option<f64> {
    let budget = target_bytes as f64 - FIXED_OVERHEAD_BYTES - metadata_bytes;
    (budget > 0.0 && duration_s > 0.0).then(|| budget * 8.0 / duration_s / 1000.0 / (1.0 + CONTAINER_OVERHEAD))
}

/// Applies MAX SIZE using the video bitrate calculation to `plan`.
pub fn fit(plan: Plan, a: &Analysis, s: &Settings, target_bytes: u64, input_ext: &str) -> Fit {
    fit_with(plan, a, s, target_bytes, input_ext, false)
}

/// MAX SIZE for a remux whose output came out larger than predicted: re-encode it.
pub fn refit_copy(plan: Plan, a: &Analysis, s: &Settings, target_bytes: u64, input_ext: &str) -> Fit {
    fit_with(plan, a, s, target_bytes, input_ext, true)
}

fn fit_with(plan: Plan, a: &Analysis, s: &Settings, target_bytes: u64, input_ext: &str, reencode: bool) -> Fit {
    let Some(duration) = a.duration_s else {
        return Fit::Unreachable(plan.note("MAX SIZE ignored: duration unknown"));
    };
    if plan.encoder.is_lossless_encode() {
        return Fit::Keep(plan);
    }
    // FORMAT = Keep or FLAC pins the source's own format for files it does not convert.
    let pinned = matches!(s.format, FormatChoice::Keep | FormatChoice::Flac | FormatChoice::Wav);
    let (codec, base) = match plan.encoder.lossy() {
        Some(codec) => (codec, plan),
        None => {
            let remuxed = a.audio_bytes as f64 + kept_metadata_bytes(a, s.metadata, plan.muxer);
            if !reencode && remuxed <= target_bytes as f64 * 0.98 {
                return Fit::Keep(plan);
            }
            let codec = match Lossy::of(a.codec) {
                Some(same) if pinned => same,
                _ if pinned => return Fit::Unreachable(plan.note(TARGET_MISSED)),
                _ => Lossy::Opus,
            };
            (codec, lossy(a, codec, s.stereo_kbps, input_ext, pinned))
        }
    };
    let (codec, base) = if codec == Lossy::Opus && s.format == FormatChoice::Auto {
        cover_friendly(a, s, base, target_bytes, duration, input_ext)
    } else {
        (codec, base)
    };
    let meta = kept_metadata_bytes(a, s.metadata, base.muxer);
    let Some(kbps) = target_kbps(target_bytes, duration, meta) else {
        return Fit::Unreachable(base.note(TARGET_MISSED));
    };
    if let Some(nominal) = base.nominal_bps(a) {
        // VBR may overshoot its average a little; leave headroom before constraining.
        if nominal / 1000.0 <= kbps * 0.95 {
            return Fit::Keep(base);
        }
    }
    constrain(base, a, codec, kbps)
}

/// Ogg stores kept cover art base64-encoded, a third larger than M4A's binary `covr`. When a
/// cover takes enough of the MAX SIZE budget that AAC in M4A gets more bits than Opus's
/// efficiency edge is worth, AAC sounds better at the same size.
fn cover_friendly(
    a: &Analysis,
    s: &Settings,
    opus: Plan,
    target_bytes: u64,
    duration: f64,
    input_ext: &str,
) -> (Lossy, Plan) {
    if s.metadata != MetadataMode::Keep || a.covers.is_empty() || !a.covers.iter().all(Cover::fits_mp4) {
        return (Lossy::Opus, opus);
    }
    let aac = lossy(a, Lossy::Aac, s.stereo_kbps, input_ext, false);
    let opus_kbps = target_kbps(target_bytes, duration, kept_metadata_bytes(a, s.metadata, opus.muxer));
    let aac_kbps = target_kbps(target_bytes, duration, kept_metadata_bytes(a, s.metadata, aac.muxer));
    match (opus_kbps, aac_kbps) {
        (opus_kbps, Some(aac_kbps)) if opus_kbps.is_none_or(|k| k * OPUS_OVER_AAC < aac_kbps) => {
            (Lossy::Aac, aac.note("M4A instead of Ogg: it stores the kept cover art a third smaller"))
        }
        _ => (Lossy::Opus, opus),
    }
}

/// Re-targets a lossy plan at `kbps` (total) with constrained rate control; floors are
/// stereo-equivalent and scale with the layout.
pub fn constrain(mut plan: Plan, a: &Analysis, codec: Lossy, kbps: f64) -> Fit {
    let floor = clamp_kbps(a, codec, codec.floor_kbps() * channel_factor(out_channels(a, codec), a.lfe));
    let at_floor = kbps < floor;
    let k = clamp_kbps(a, codec, kbps.max(floor)).floor().max(1.0) as u32;
    plan.encoder = match codec {
        Lossy::Opus => Encoder::Opus { kbps: k, constrained: true },
        Lossy::Aac => Encoder::Aac { kbps: k },
        Lossy::Mp3 => Encoder::Mp3(Mp3Rate::Abr(k)),
        Lossy::Vorbis => Encoder::Vorbis(VorbisRate::Abr(k)),
    };
    plan.notes.retain(|n| !n.starts_with(codec.label()) && !n.starts_with("kept ") && n != COPIED);
    plan.notes.insert(0, format!("{} {k} kbps for MAX SIZE", codec.label()));
    Fit::Constrained { plan, kbps: f64::from(k), at_floor }
}

/// The lossy codec of a plan, for corrective passes.
pub fn lossy_of(plan: &Plan) -> Option<Lossy> {
    plan.encoder.lossy()
}

/// The plan used when a lossless result exceeded MAX SIZE and FORMAT allows going lossy.
pub fn lossy_fallback(a: &Analysis, s: &Settings, target_bytes: u64, input_ext: &str) -> Fit {
    let plan = lossy(a, Lossy::Opus, s.stereo_kbps, input_ext, false).note("lossy: lossless output exceeded MAX SIZE");
    fit(plan, a, s, target_bytes, input_ext)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::Gains;

    fn analysis(container: Container, codec: SourceCodec, channels: u16, sr: u32, kbps: Option<u64>) -> Analysis {
        Analysis {
            container,
            codec,
            sample_rate: sr,
            channels,
            lfe: channels == 6,
            speakers: match channels {
                0..=2 => None,
                6 => Some(Speakers::parse("5.1(side)", 6)),
                n @ 3..=8 => Some(Speakers::parse(layout::VORBIS[usize::from(n) - 3].1, n)),
                _ => Some(Speakers::Unspecified),
            },
            bits: None,
            duration_s: Some(60.0),
            bitrate_bps: kbps.map(|k| k * 1000),
            audio_bytes: kbps.map_or(10_000_000, |k| k * 1000 * 60 / 8),
            trailing_tag_bytes: 0,
            audio_streams: 1,
            video_streams: 0,
            covers: Vec::new(),
            cover_streams: 0,
            gains: Gains::default(),
            protected: false,
        }
    }

    fn settings(intensity: Intensity, format: FormatChoice) -> Settings {
        let stereo_kbps = if intensity == Intensity::Aggressive { 128.0 } else { 160.0 };
        Settings { intensity, format, stereo_kbps, metadata: MetadataMode::Strip, target_bytes: None }
    }

    const PCM16: SourceCodec = SourceCodec::Pcm { float: false, bits: 16 };

    #[test]
    fn lossless_intensity() {
        let s = settings(Intensity::Lossless, FormatChoice::Auto);
        let wav = analysis(Container::Wav, PCM16, 2, 44_100, Some(1411));
        let p = decide(&wav, &s, "wav").unwrap();
        assert_eq!(p.encoder, Encoder::Flac { search: false, bits32: false });
        assert_eq!((p.muxer, p.extension.as_str()), (Muxer::Flac, "flac"));

        let flac = analysis(Container::Flac, SourceCodec::Flac, 2, 96_000, None);
        assert_eq!(decide(&flac, &s, "flac").unwrap().encoder, Encoder::Flac { search: true, bits32: false });

        let float = analysis(Container::Wav, SourceCodec::Pcm { float: true, bits: 32 }, 2, 48_000, None);
        let p = decide(&float, &s, "wav").unwrap();
        assert_eq!((p.encoder, p.extension.as_str()), (Encoder::WavPack, "wv"));

        let mp3 = analysis(Container::Mpa, SourceCodec::Mp3, 2, 44_100, Some(320));
        let p = decide(&mp3, &s, "mp3").unwrap();
        assert_eq!((p.encoder, p.muxer, p.extension.as_str()), (Encoder::Copy, Muxer::Mp3, "mp3"));

        let alac = analysis(Container::Mp4, SourceCodec::Alac, 2, 44_100, None);
        let p = decide(&alac, &s, "m4a").unwrap();
        assert_eq!((p.encoder, p.muxer, p.extension.as_str()), (Encoder::Alac, Muxer::Ipod, "m4a"));
    }

    #[test]
    fn balanced_and_aggressive() {
        let s = settings(Intensity::Balanced, FormatChoice::Auto);
        let wav = analysis(Container::Wav, PCM16, 2, 44_100, Some(1411));
        let p = decide(&wav, &s, "wav").unwrap();
        assert_eq!(p.encoder, Encoder::Opus { kbps: 160, constrained: false });
        assert_eq!((p.extension.as_str(), p.sample_rate), ("opus", Some(48_000)));
        assert_eq!(p.notes[0], "Opus 160 kbps");

        let mono = analysis(Container::Wav, PCM16, 1, 48_000, Some(768));
        let p = decide(&mono, &s, "wav").unwrap();
        assert_eq!((p.encoder, p.sample_rate), (Encoder::Opus { kbps: 96, constrained: false }, None));

        let voice = analysis(Container::Wav, PCM16, 1, 16_000, Some(256));
        assert_eq!(decide(&voice, &s, "wav").unwrap().encoder, Encoder::Opus { kbps: 40, constrained: false });

        let surround = analysis(Container::Flac, SourceCodec::Flac, 6, 48_000, None);
        assert_eq!(decide(&surround, &s, "flac").unwrap().encoder, Encoder::Opus { kbps: 344, constrained: false });

        // 320 kbps MP3 ≥ 1.35 × 160 → re-encoded; 192 kbps is not.
        let hi = analysis(Container::Mpa, SourceCodec::Mp3, 2, 44_100, Some(320));
        assert!(matches!(decide(&hi, &s, "mp3").unwrap().encoder, Encoder::Opus { kbps: 160, .. }));
        let mid = analysis(Container::Mpa, SourceCodec::Mp3, 2, 44_100, Some(192));
        let p = decide(&mid, &s, "mp3").unwrap();
        assert_eq!(p.encoder, Encoder::Copy);
        assert!(p.notes.iter().any(|n| n.contains("kept MP3 at 192 kbps")));

        let agg = settings(Intensity::Aggressive, FormatChoice::Auto);
        assert!(matches!(decide(&mid, &agg, "mp3").unwrap().encoder, Encoder::Opus { kbps: 128, .. }));
        let low = analysis(Container::Mpa, SourceCodec::Mp3, 2, 44_100, Some(128));
        assert_eq!(decide(&low, &agg, "mp3").unwrap().encoder, Encoder::Copy);
    }

    #[test]
    fn explicit_formats() {
        let wav = analysis(Container::Wav, PCM16, 2, 44_100, Some(1411));
        let aac = decide(&wav, &settings(Intensity::Balanced, FormatChoice::Aac), "wav").unwrap();
        assert_eq!((aac.encoder, aac.muxer, aac.extension.as_str()), (Encoder::Aac { kbps: 160 }, Muxer::Ipod, "m4a"));
        let mp3 = decide(&wav, &settings(Intensity::Balanced, FormatChoice::Mp3), "wav").unwrap();
        assert_eq!(mp3.encoder, Encoder::Mp3(Mp3Rate::Vbr(2)), "Balanced MP3 is V2");
        let mp3 = decide(&wav, &settings(Intensity::Aggressive, FormatChoice::Mp3), "wav").unwrap();
        assert_eq!(mp3.encoder, Encoder::Mp3(Mp3Rate::Vbr(4)), "Aggressive MP3 is V4");

        let surround = analysis(Container::Wav, PCM16, 6, 96_000, None);
        let p = decide(&surround, &settings(Intensity::Balanced, FormatChoice::Mp3), "wav").unwrap();
        assert!(p.downmix_stereo);
        assert_eq!(p.sample_rate, Some(48_000));

        let lossy_requested = decide(&wav, &settings(Intensity::Lossless, FormatChoice::Opus), "wav").unwrap();
        assert!(lossy_requested.notes.iter().any(|n| n == "lossy Opus as requested by FORMAT"));

        let mp3_src = analysis(Container::Mpa, SourceCodec::Mp3, 2, 44_100, Some(128));
        let p = decide(&mp3_src, &settings(Intensity::Balanced, FormatChoice::Flac), "mp3").unwrap();
        assert!(matches!(p.encoder, Encoder::Flac { .. }));
        let p = decide(&mp3_src, &settings(Intensity::Balanced, FormatChoice::Wav), "mp3").unwrap();
        assert_eq!(p.encoder, Encoder::Pcm("pcm_s16le"));
        assert_eq!(p.extension, "wav");
        let p = decide(&mp3_src, &settings(Intensity::Balanced, FormatChoice::Opus), "mp3").unwrap();
        assert_eq!(p.encoder, Encoder::Opus { kbps: 128, constrained: false }, "transcode capped at the source rate");

        let float = analysis(Container::Wav, SourceCodec::Pcm { float: true, bits: 32 }, 2, 48_000, None);
        let p = decide(&float, &settings(Intensity::Lossless, FormatChoice::Flac), "wav").unwrap();
        assert_eq!(p.encoder, Encoder::Flac { search: false, bits32: false });
        assert!(p.notes.iter().any(|n| n.contains("24-bit")));
        let wide = analysis(Container::Wav, PCM16, 12, 48_000, None);
        assert!(decide(&wide, &settings(Intensity::Lossless, FormatChoice::Flac), "wav").is_err());
        assert_eq!(
            decide(&wide, &settings(Intensity::Lossless, FormatChoice::Auto), "wav").unwrap().encoder,
            Encoder::WavPack
        );
    }

    #[test]
    fn keep_format() {
        let s = settings(Intensity::Balanced, FormatChoice::Keep);
        let ogg_opus = analysis(Container::Ogg, SourceCodec::Opus, 2, 48_000, Some(256));
        let p = decide(&ogg_opus, &s, "ogg").unwrap();
        assert_eq!(
            (p.encoder, p.muxer, p.extension.as_str()),
            (Encoder::Opus { kbps: 160, constrained: false }, Muxer::Opus, "ogg")
        );
        let adts = analysis(Container::Adts, SourceCodec::Aac, 2, 44_100, Some(256));
        let p = decide(&adts, &s, "aac").unwrap();
        assert_eq!((p.muxer, p.extension.as_str()), (Muxer::Adts, "aac"));
        let vorbis = analysis(Container::Ogg, SourceCodec::Vorbis, 2, 44_100, Some(320));
        let p = decide(&vorbis, &s, "oga").unwrap();
        assert_eq!((p.encoder, p.extension.as_str()), (Encoder::Vorbis(VorbisRate::Quality(5)), "oga"));
        let wav = analysis(Container::Wav, PCM16, 2, 44_100, Some(1411));
        assert_eq!(decide(&wav, &s, "wav").unwrap().encoder, Encoder::Copy);
        let alac = analysis(Container::Mp4, SourceCodec::Alac, 2, 44_100, None);
        let p = decide(&alac, &s, "m4b").unwrap();
        assert_eq!((p.encoder, p.extension.as_str()), (Encoder::Alac, "m4b"));
        let mp2 = analysis(Container::Mpa, SourceCodec::Mp2, 2, 48_000, Some(384));
        assert_eq!(decide(&mp2, &s, "mp2").unwrap().muxer, Muxer::Mp2);
    }

    #[test]
    fn multiple_tracks_need_a_multi_stream_container() {
        let mut a = analysis(Container::Mp4, SourceCodec::Aac, 2, 48_000, Some(256));
        a.audio_streams = 2;
        assert!(decide(&a, &settings(Intensity::Balanced, FormatChoice::Mp3), "m4a").is_err());
        assert!(decide(&a, &settings(Intensity::Balanced, FormatChoice::Auto), "m4a").is_ok());
    }

    #[test]
    fn target_size_math() {
        // 1 MB over 60 s ≈ 127 kbps after overheads.
        let kbps = target_kbps(1_000_000, 60.0, 512.0).unwrap();
        assert!((128.0..132.0).contains(&kbps), "{kbps}");
        assert!(target_kbps(1000, 60.0, 512.0).is_none());

        let s = Settings { target_bytes: Some(1_000_000), ..settings(Intensity::Balanced, FormatChoice::Auto) };
        let wav = analysis(Container::Wav, PCM16, 2, 44_100, Some(1411));
        let plan = decide(&wav, &s, "wav").unwrap();
        match fit(plan, &wav, &s, 1_000_000, "wav") {
            Fit::Constrained { plan, kbps, at_floor } => {
                assert!(!at_floor);
                assert!((125.0..=131.0).contains(&kbps), "{kbps}");
                assert!(matches!(plan.encoder, Encoder::Opus { constrained: true, .. }));
            }
            other => panic!("{other:?}"),
        }
        // Generous target: preset stays.
        let plan = decide(&wav, &s, "wav").unwrap();
        assert!(matches!(fit(plan, &wav, &s, 50_000_000, "wav"), Fit::Keep(_)));
        // Tiny target: clamped at the 48 kbps floor.
        let plan = decide(&wav, &s, "wav").unwrap();
        match fit(plan, &wav, &s, 200_000, "wav") {
            Fit::Constrained { kbps, at_floor, .. } => assert!(at_floor && kbps == 48.0),
            other => panic!("{other:?}"),
        }
        // A remuxed lossy source too big for the target is re-encoded.
        let mp3 = analysis(Container::Mpa, SourceCodec::Mp3, 2, 44_100, Some(192));
        let plan = decide(&mp3, &s, "mp3").unwrap();
        assert_eq!(plan.encoder, Encoder::Copy);
        assert!(matches!(fit(plan, &mp3, &s, 1_000_000, "mp3"), Fit::Constrained { .. }));
        // With FORMAT = Keep it shrinks as MP3.
        let keep = Settings { format: FormatChoice::Keep, ..s };
        let plan = decide(&mp3, &keep, "mp3").unwrap();
        match fit(plan, &mp3, &keep, 1_000_000, "mp3") {
            Fit::Constrained { plan, .. } => assert!(matches!(plan.encoder, Encoder::Mp3(Mp3Rate::Abr(_)))),
            other => panic!("{other:?}"),
        }
        // Lossless encodes cannot be predicted and run first.
        let flac = analysis(Container::Flac, SourceCodec::Flac, 2, 44_100, None);
        let lossless_s = Settings { intensity: Intensity::Lossless, ..s };
        let plan = decide(&flac, &lossless_s, "flac").unwrap();
        assert!(matches!(fit(plan, &flac, &lossless_s, 1_000_000, "flac"), Fit::Keep(_)));
    }

    #[test]
    fn rate_helpers() {
        assert_eq!(mp3_rate(96_000), 48_000);
        assert_eq!(mp3_rate(88_200), 44_100);
        assert_eq!(mp3_rate(44_100), 44_100);
        assert_eq!(mp3_rate(20_000), 22_050);
        assert_eq!(aac_rate(192_000), 96_000);
        assert_eq!(aac_rate(176_400), 88_200);
        assert_eq!(aac_rate(48_000), 48_000);
        assert_eq!(mp3_vbr_level(245.0), 0);
        assert_eq!(mp3_vbr_level(190.0), 2);
        assert_eq!(mp3_vbr_level(48.0), 9);
        assert_eq!(channel_factor(1, false), 0.6);
        assert!((channel_factor(6, true) - 2.15).abs() < 1e-9);
        assert!((channel_factor(8, true) - 2.85).abs() < 1e-9);
        assert_eq!(opus_resample(44_100), Some(48_000));
        assert_eq!(opus_resample(96_000), Some(48_000));
        assert_eq!(opus_resample(16_000), None, "libopus takes 16 kHz natively");
        assert_eq!(opus_resample(48_000), None);
    }

    fn with_layout(channels: u16, name: &str) -> Analysis {
        let mut a = analysis(Container::Flac, SourceCodec::Flac, channels, 48_000, None);
        a.speakers = Some(Speakers::parse(name, channels));
        a.lfe = a.speakers.and_then(Speakers::has_lfe).unwrap_or(false);
        a
    }

    #[test]
    fn surround_is_relabelled_never_remixed() {
        let opus = |a: &Analysis| speaker_layout(a, Lossy::Opus);
        let aac = |a: &Analysis| speaker_layout(a, Lossy::Aac);
        let side = with_layout(6, "5.1(side)");
        let relabel = "channelmap=map=FL-FL|FR-FR|FC-FC|LFE-LFE|SL-BL|SR-BR:channel_layout=5.1";
        assert_eq!(opus(&side), (Some(relabel.to_owned()), false));
        assert_eq!(aac(&side), (Some(relabel.to_owned()), false));
        assert_eq!(opus(&with_layout(6, "5.1")), (None, false));
        assert_eq!(opus(&with_layout(4, "quad(side)")).0.as_deref().map(|f| f.ends_with("quad")), Some(true));
        assert!(opus(&with_layout(7, "6.1(back)")).0.is_some_and(|f| f.contains("BL-SL|BR-SR|BC-BC")));
        // Other speakers: every channel kept, none mixed into another.
        for (n, name) in [(3, "2.1"), (3, "3.0(back)"), (4, "4.0"), (6, "hexagonal"), (8, "7.1(wide)")] {
            assert_eq!(opus(&with_layout(n, name)), (None, true), "{name}");
            assert_eq!(aac(&with_layout(n, name)), (None, false), "{name}: AAC writes it as is");
        }
        assert_eq!(opus(&with_layout(4, "ambisonic 1")), (None, true));
        // Unspecified order: libopus assumes Vorbis order up to 8 channels.
        assert_eq!(opus(&with_layout(6, "6 channels")), (None, false));
        assert_eq!(opus(&with_layout(12, "12 channels")), (None, true));
        assert_eq!(speaker_layout(&with_layout(6, "5.1(side)"), Lossy::Mp3), (None, false));

        let p = decide(&side, &settings(Intensity::Balanced, FormatChoice::Auto), "flac").unwrap();
        assert_eq!(p.channel_map.as_deref(), Some(relabel));
    }

    #[test]
    fn mp3_transcode_never_exceeds_the_source() {
        let aac = analysis(Container::Mp4, SourceCodec::Aac, 2, 44_100, Some(128));
        let p = decide(&aac, &settings(Intensity::Balanced, FormatChoice::Mp3), "m4a").unwrap();
        let Encoder::Mp3(Mp3Rate::Vbr(level)) = p.encoder else { panic!("{p:?}") };
        assert!(MP3_VBR_KBPS[level as usize] <= 130.0, "V{level} for a 128 kbps source");
    }

    #[test]
    fn remux_with_kept_cover_counts_the_cover() {
        let mut mp3 = analysis(Container::Mpa, SourceCodec::Mp3, 2, 44_100, Some(128));
        mp3.covers.push(crate::metadata::Cover {
            mime: "image/jpeg".into(),
            data: Some(vec![0; 300_000]),
            width: 1000,
            height: 1000,
            depth: 24,
            picture_type: 3,
        });
        mp3.cover_streams = 1;
        let keep = Settings {
            metadata: MetadataMode::Keep,
            target_bytes: Some(1_100_000),
            ..settings(Intensity::Balanced, FormatChoice::Auto)
        };
        // 960 kB of audio fits 1.1 MB alone, not with a 300 kB cover.
        let plan = decide(&mp3, &keep, "mp3").unwrap();
        assert_eq!(plan.encoder, Encoder::Copy);
        let Fit::Constrained { plan: opus, .. } = fit(plan.clone(), &mp3, &keep, 1_100_000, "mp3") else { panic!() };
        assert_eq!(opus.muxer, Muxer::Opus);
        // A cover taking most of the budget goes to M4A, which stores it without base64.
        mp3.covers[0].data = Some(vec![0; 700_000]);
        let big = Settings { target_bytes: Some(1_300_000), ..keep };
        let Fit::Constrained { plan: aac, .. } = fit(plan.clone(), &mp3, &big, 1_300_000, "mp3") else { panic!() };
        assert_eq!((aac.muxer, aac.extension.as_str()), (Muxer::Ipod, "m4a"), "{:?}", aac.notes);
        mp3.covers[0].mime = "image/webp".into();
        let Fit::Constrained { plan: webp, .. } = fit(plan.clone(), &mp3, &big, 1_300_000, "mp3") else { panic!() };
        assert_eq!(webp.muxer, Muxer::Opus, "M4A cannot hold a WebP cover");
        mp3.covers[0] =
            crate::metadata::Cover { mime: "image/jpeg".into(), data: Some(vec![0; 300_000]), ..mp3.covers[0].clone() };
        let strip = Settings { metadata: MetadataMode::Strip, ..keep };
        assert!(matches!(fit(plan.clone(), &mp3, &strip, 1_100_000, "mp3"), Fit::Keep(_)));
        // A remux that still came out too large is re-encoded.
        assert!(matches!(refit_copy(plan, &mp3, &strip, 1_100_000, "mp3"), Fit::Constrained { .. }));
    }
}
