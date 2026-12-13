//! End-to-end tests through the bundled FFmpeg. Fixtures are synthesised with FFmpeg's lavfi
//! sources into a temporary directory; set LIGHTER_TOOLS_DIR to the bundled tools directory.

mod common;

use std::path::{Path, PathBuf};

use codec_audio::{M4A, WAV};
use common::*;
use lighter_plugin_sdk::{CodecError, CodecPlugin, InputSource, ParamValue};

macro_rules! require_tools {
    () => {
        if !setup() {
            return;
        }
    };
}

fn tempdir() -> tempfile::TempDir {
    tempfile::Builder::new().prefix("lighter-audio-").tempdir().expect("temp dir")
}

fn len(p: &Path) -> u64 {
    std::fs::metadata(p).expect("file").len()
}

fn assert_duration(out: &Path, expected: f64) {
    let d = probe(out).duration;
    assert!((d - expected).abs() < 0.06, "{}: duration {d} s, expected {expected} s", out.display());
}

fn assert_waveform(run: &Run) {
    let waves = run.sink.waveforms.lock().unwrap();
    assert_eq!(waves.len(), 1, "one waveform per job");
    let peaks = waves.last().expect("a waveform preview");
    assert_eq!(peaks.len(), 256);
    let max = *peaks.iter().max().unwrap();
    let min = *peaks.iter().min().unwrap();
    assert_eq!(max, 255, "normalised to full height");
    assert!(min < 200, "the swell gives the envelope shape: min {min}");
}

/// A FLAC with title, artist, ReplayGain and a PNG front cover.
fn tagged_flac(dir: &Path) -> PathBuf {
    let cover = dir.join("cover.png");
    ffmpeg(&["-f", "lavfi", "-i", "color=c=0x2a6f97:s=96x96", "-frames:v", "1", &cover.to_string_lossy()]);
    let out = dir.join("tagged.flac");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        &music(8, 44_100),
        "-i",
        &cover.to_string_lossy(),
        "-map",
        "0:a",
        "-map",
        "1:v",
        "-c:a",
        "flac",
        "-c:v",
        "copy",
        "-disposition:v",
        "attached_pic",
        "-metadata",
        "title=Evening Song",
        "-metadata",
        "artist=Someone",
        "-metadata",
        "REPLAYGAIN_TRACK_GAIN=-6.50 dB",
        "-metadata",
        "REPLAYGAIN_TRACK_PEAK=0.912000",
        &out.to_string_lossy(),
    ]);
    out
}

#[test]
fn trim_matches_source_samples_and_preserves_keep_format() {
    require_tools!();
    let d = tempdir();
    let wav = fixture(d.path(), "source.wav", &music(4, 48_000), &["-c:a", "pcm_s16le"]);
    let reference = d.path().join("reference.wav");
    ffmpeg(&[
        "-i",
        &wav.to_string_lossy(),
        "-af",
        "atrim=start_sample=33600:end_sample=100800",
        &reference.to_string_lossy(),
    ]);
    for format in [0, 1] {
        let cfg = Opts { intensity: Some(0), format: Some(format), ..Opts::default() }
            .config()
            .with("trim_start", ParamValue::Number(0.7))
            .with("trim_end", ParamValue::Number(2.1));
        let run = compress_config(&wav, &cfg);
        assert!(run.ok().transformed);
        assert_eq!(run.ok().duration_ms, Some(1400));
        assert_eq!(run.ok().extension, if format == 1 { "wav" } else { "flac" });
        assert_duration(&run.path(), 1.4);
        assert_eq!(pcm_md5(&run.path()), pcm_md5(&reference));
    }
}

#[test]
fn trim_compressed_audio_even_when_a_remux_would_normally_win() {
    require_tools!();
    let d = tempdir();
    let mp3 = fixture(d.path(), "voice.mp3", &music(3, 44_100), &["-c:a", "libmp3lame", "-b:a", "64k"]);
    let cfg = Opts::default().config().with("trim_end", ParamValue::Number(1.2));
    let run = compress_config(&mp3, &cfg);
    assert!(run.ok().transformed);
    assert_duration(&run.path(), 1.2);
    let reverse = cfg.with("trim_start", ParamValue::Number(1.3));
    assert!(compress_config(&mp3, &reverse).result.unwrap_err().message().contains("Trim end"));
}

#[test]
fn wav_lossless_becomes_bit_exact_flac() {
    require_tools!();
    let d = tempdir();
    let wav = fixture(d.path(), "take.wav", &music(10, 44_100), &["-c:a", "pcm_s16le"]);
    let run = compress(&wav, &Opts { intensity: Some(0), preview_px: Some(256), ..Opts::default() });
    let out = run.path();
    assert_eq!(run.ok().extension, "flac");
    assert_eq!(probe(&out).audio().codec_name, "flac");
    assert_eq!(pcm_md5(&wav), pcm_md5(&out), "lossless output decodes to the same samples");
    assert!(run.size() < len(&wav) / 2, "{} vs {}", run.size(), len(&wav));
    assert_duration(&out, 10.0);
    assert_eq!(run.ok().duration_ms, Some(10_000));
    assert_waveform(&run);
    assert_eq!(run.sink.progress.lock().unwrap().last(), Some(&100));
}

#[test]
fn rf64_aiff_and_float_stay_lossless() {
    require_tools!();
    let d = tempdir();
    let rf64 = fixture(d.path(), "long.wav", &music(4, 48_000), &["-c:a", "pcm_s24le", "-rf64", "always"]);
    assert_eq!(&std::fs::read(&rf64).unwrap()[0..4], b"RF64");
    let aiff = fixture(d.path(), "take.aiff", &music(4, 44_100), &["-c:a", "pcm_s16be"]);
    for src in [&rf64, &aiff] {
        let run = compress(src, &Opts { intensity: Some(0), ..Opts::default() });
        assert_eq!(run.ok().extension, "flac", "{}", src.display());
        assert_eq!(pcm_md5(src), pcm_md5(&run.path()));
        assert!(run.size() < len(src));
    }
    // FLAC stores integers only; float masters go to WavPack, bit-exact.
    let float = fixture(d.path(), "master.wav", &music(4, 48_000), &["-c:a", "pcm_f32le"]);
    let run = compress(&float, &Opts { intensity: Some(0), ..Opts::default() });
    assert_eq!(run.ok().extension, "wv");
    assert_eq!(pcm_md5(&float), pcm_md5(&run.path()));
    assert!(run.size() < len(&float));
    assert!(run.has_note("WavPack"));
}

#[test]
fn flac_is_recompressed_losslessly() {
    require_tools!();
    let d = tempdir();
    let flac = fixture(d.path(), "fast.flac", &music(10, 44_100), &["-c:a", "flac", "-compression_level", "0"]);
    let run = compress(&flac, &Opts { intensity: Some(0), ..Opts::default() });
    assert_eq!(run.ok().extension, "flac");
    assert!(run.size() < len(&flac), "{} vs {}", run.size(), len(&flac));
    assert_eq!(pcm_md5(&flac), pcm_md5(&run.path()));
    assert!(run.has_note("exhaustive"));
}

#[test]
fn balanced_wav_becomes_opus() {
    require_tools!();
    let d = tempdir();
    let wav = fixture(d.path(), "mix.wav", &song(10, 44_100), &["-c:a", "pcm_s24le"]);
    let run = compress(&wav, &Opts { preview_px: Some(256), ..Opts::default() });
    let out = run.path();
    assert_eq!(run.ok().extension, "opus");
    let p = probe(&out);
    assert_eq!(p.audio().codec_name, "opus");
    assert_eq!(p.audio().channels, 2);
    assert_eq!(p.audio().sample_rate, 48_000);
    assert_duration(&out, 10.0);
    assert!(run.size() < len(&wav) / 10, "{} vs {}", run.size(), len(&wav));
    assert!(run.has_note("Opus 160 kbps"), "{:?}", run.ok().notes);
    assert_waveform(&run);
}

#[test]
fn layouts_survive_opus() {
    require_tools!();
    let d = tempdir();
    // FFmpeg decodes 6-channel FLAC as 5.1(side), which libopus rejects unless remapped.
    let surround = fixture(d.path(), "film.flac", "sine=f=330:d=5:r=48000,aformat=channel_layouts=5.1(side)", &[]);
    let run = compress(&surround, &Opts::default());
    let p = probe(&run.path());
    assert_eq!((p.audio().codec_name.as_str(), p.audio().channels), ("opus", 6));
    assert!(run.has_note("Opus 344 kbps"), "{:?}", run.ok().notes);
    // 2.1 has no Vorbis-order counterpart: channels are kept discretely, not remixed.
    let two_one =
        fixture(d.path(), "sub.wav", "sine=f=60:d=5:r=48000,aformat=channel_layouts=2.1", &["-c:a", "pcm_s16le"]);
    let run = compress(&two_one, &Opts::default());
    assert_eq!(probe(&run.path()).audio().channels, 3);
    // A 16 kHz mono voice memo needs far less than music rates.
    let voice = fixture(d.path(), "memo.wav", "sine=f=300:d=5:r=16000", &["-c:a", "pcm_s16le"]);
    let run = compress(&voice, &Opts::default());
    let p = probe(&run.path());
    assert_eq!(p.audio().channels, 1);
    assert!(run.has_note("Opus 40 kbps"), "{:?}", run.ok().notes);
    assert_duration(&run.path(), 5.0);
}

#[test]
fn lossy_sources_are_reencoded_only_when_worth_it() {
    require_tools!();
    let d = tempdir();
    let low = fixture(d.path(), "low.mp3", &noise(8, 44_100), &["-c:a", "libmp3lame", "-b:a", "128k"]);
    let run = compress(&low, &Opts::default());
    assert_eq!(run.ok().extension, "mp3");
    assert!(run.has_note("kept MP3 at 12"), "{:?}", run.ok().notes);
    assert_eq!(pcm_md5(&low), pcm_md5(&run.path()), "a remux keeps every frame");

    let high = fixture(d.path(), "high.mp3", &noise(8, 44_100), &["-c:a", "libmp3lame", "-b:a", "320k"]);
    let run = compress(&high, &Opts::default());
    assert_eq!(run.ok().extension, "opus");
    assert!(run.size() < len(&high) * 6 / 10);
    assert_duration(&run.path(), 8.0);

    // Aggressive targets 128 kbps with a 1.2× margin: 192 kbps is worth it.
    let mid = fixture(d.path(), "mid.m4a", &noise(8, 44_100), &["-c:a", "aac", "-b:a", "192k"]);
    let run = compress(&mid, &Opts::default());
    assert_eq!(run.ok().extension, "m4a");
    assert!(run.has_note("kept AAC"), "{:?}", run.ok().notes);
    let run = compress(&mid, &Opts { intensity: Some(2), ..Opts::default() });
    assert_eq!(run.ok().extension, "opus");

    // Lossless intensity never re-encodes a lossy source.
    let run = compress(&high, &Opts { intensity: Some(0), ..Opts::default() });
    assert_eq!(run.ok().extension, "mp3");
    assert_eq!(pcm_md5(&high), pcm_md5(&run.path()));
}

#[test]
fn explicit_formats() {
    require_tools!();
    let d = tempdir();
    let wav = fixture(d.path(), "src.wav", &music(6, 48_000), &["-c:a", "pcm_s16le"]);
    let aac = compress(&wav, &Opts { format: Some(3), ..Opts::default() });
    assert_eq!(aac.ok().extension, "m4a");
    let p = probe(&aac.path());
    assert_eq!(p.audio().codec_name, "aac");
    assert!(p.format_name.contains("mp4"), "{}", p.format_name);
    assert_duration(&aac.path(), 6.0);

    let mp3 = compress(&wav, &Opts { format: Some(5), ..Opts::default() });
    assert_eq!(mp3.ok().extension, "mp3");
    assert_eq!(probe(&mp3.path()).audio().codec_name, "mp3");
    assert!(mp3.has_note("MP3 V2"), "Balanced MP3 is LAME V2: {:?}", mp3.ok().notes);

    let flac = compress(&wav, &Opts { format: Some(4), intensity: Some(2), ..Opts::default() });
    assert_eq!(flac.ok().extension, "flac");
    assert_eq!(pcm_md5(&wav), pcm_md5(&flac.path()));

    // Keep: Vorbis stays Vorbis in Ogg at a lower quality.
    let vorbis = fixture(d.path(), "loud.ogg", &noise(6, 44_100), &["-c:a", "libvorbis", "-q:a", "9"]);
    let run = compress(&vorbis, &Opts { format: Some(1), ..Opts::default() });
    assert_eq!(run.ok().extension, "ogg");
    assert_eq!(probe(&run.path()).audio().codec_name, "vorbis");
    assert!(run.size() < len(&vorbis));
}

#[test]
fn opus_and_adts_sources() {
    require_tools!();
    let d = tempdir();
    // Symphonia has no Opus decoder: the waveform comes from FFmpeg's pass instead.
    let opus = fixture(d.path(), "voice.opus", &music(8, 48_000), &["-c:a", "libopus", "-b:a", "256k"]);
    let run = compress(&opus, &Opts { preview_px: Some(256), ..Opts::default() });
    assert_eq!(run.ok().extension, "opus");
    assert!(run.size() < len(&opus));
    assert_duration(&run.path(), 8.0);
    assert_waveform(&run);

    let adts = fixture(d.path(), "radio.aac", &noise(6, 44_100), &["-c:a", "aac", "-b:a", "96k", "-f", "adts"]);
    let run = compress(&adts, &Opts::default());
    assert_eq!(run.ok().extension, "aac");
    assert_eq!(pcm_md5(&adts), pcm_md5(&run.path()));
}

#[test]
fn metadata_strip_and_keep() {
    require_tools!();
    let d = tempdir();
    let src = tagged_flac(d.path());
    let source = probe(&src);
    assert_eq!(source.pictures(), 1);

    // Strip: no title or picture; loudness survives, converted to R128 for Opus.
    let run = compress(&src, &Opts::default());
    let p = probe(&run.path());
    assert_eq!(p.tag("title"), None);
    assert_eq!(p.tag("artist"), None);
    assert_eq!(p.pictures(), 0);
    assert_eq!(p.tag("R128_TRACK_GAIN").as_deref(), Some("-2944"));
    assert_eq!(p.tag("REPLAYGAIN_TRACK_GAIN"), None);

    // Keep: tags and the cover travel along (as METADATA_BLOCK_PICTURE in Ogg).
    let run = compress(&src, &Opts { keep_metadata: true, ..Opts::default() });
    let p = probe(&run.path());
    assert_eq!(p.tag("title").as_deref(), Some("Evening Song"));
    assert_eq!(p.tag("artist").as_deref(), Some("Someone"));
    assert_eq!(p.pictures(), 1, "{p:?}");
    assert_eq!(p.tag("R128_TRACK_GAIN").as_deref(), Some("-2944"));
    assert_eq!(p.tag("REPLAYGAIN_TRACK_GAIN"), None);

    // Lossless keeps FLAC: Strip drops the picture block, Keep carries it.
    let run = compress(&src, &Opts { intensity: Some(0), ..Opts::default() });
    let p = probe(&run.path());
    assert_eq!((p.tag("title"), p.pictures()), (None, 0));
    assert_eq!(p.tag("REPLAYGAIN_TRACK_GAIN").as_deref(), Some("-6.50 dB"));
    assert!(run.size() < len(&src));
    let run = compress(&src, &Opts { intensity: Some(0), keep_metadata: true, ..Opts::default() });
    let p = probe(&run.path());
    assert_eq!((p.tag("title").as_deref(), p.pictures()), (Some("Evening Song"), 1));

    // MP3 → MP3 (remux) keeps or strips its ID3 picture.
    let mp3 = d.path().join("tagged.mp3");
    ffmpeg(&[
        "-i",
        &src.to_string_lossy(),
        "-map",
        "0",
        "-c:a",
        "libmp3lame",
        "-b:a",
        "128k",
        "-c:v",
        "copy",
        "-id3v2_version",
        "3",
        &mp3.to_string_lossy(),
    ]);
    let run = compress(&mp3, &Opts { keep_metadata: true, ..Opts::default() });
    let p = probe(&run.path());
    assert_eq!(run.ok().extension, "mp3");
    assert_eq!((p.tag("title").as_deref(), p.pictures()), (Some("Evening Song"), 1));
    let run = compress(&mp3, &Opts::default());
    let p = probe(&run.path());
    assert_eq!((p.tag("title"), p.pictures()), (None, 0));
    assert!(run.size() < len(&mp3));
}

#[test]
fn max_size_is_met() {
    require_tools!();
    let d = tempdir();
    let wav = fixture(d.path(), "noise.wav", &noise(60, 44_100), &["-c:a", "pcm_s16le"]);
    let target = 1_000_000;
    let run = compress(&wav, &Opts { target_bytes: Some(target), ..Opts::default() });
    let size = run.size();
    assert!(size <= target * 110 / 100 && size >= target * 90 / 100, "{size} for a {target} target");
    assert_eq!(run.ok().extension, "opus");
    assert!(!run.has_note("target not reachable"), "{:?}", run.ok().notes);
    assert_duration(&run.path(), 60.0);

    // Lossless intensity gives way to MAX SIZE when FORMAT is Auto.
    let run = compress(&wav, &Opts { intensity: Some(0), target_bytes: Some(target), ..Opts::default() });
    let size = run.size();
    assert!(size <= target * 110 / 100 && size >= target * 90 / 100, "{size}");
    assert!(run.has_note("lossless output exceeded MAX SIZE"), "{:?}", run.ok().notes);

    // FORMAT = AAC solves the same target.
    let run = compress(&wav, &Opts { format: Some(3), target_bytes: Some(target), ..Opts::default() });
    let size = run.size();
    assert!(size <= target * 110 / 100 && size >= target * 90 / 100, "{size}");
    assert_eq!(run.ok().extension, "m4a");
}

#[test]
fn impossible_max_size_is_best_effort() {
    require_tools!();
    let d = tempdir();
    let wav = fixture(d.path(), "noise.wav", &noise(30, 44_100), &["-c:a", "pcm_s16le"]);
    let run = compress(&wav, &Opts { target_bytes: Some(20_000), ..Opts::default() });
    assert!(run.has_note("target not reachable"), "{:?}", run.ok().notes);
    assert!(run.has_note("Opus 48 kbps"), "never below the 48 kbps floor: {:?}", run.ok().notes);
    let kbps = run.size() as f64 * 8.0 / 30.0 / 1000.0;
    assert!((40.0..60.0).contains(&kbps), "{kbps} kbps");

    // FORMAT = FLAC pins lossless output: the target is reported, never traded for quality.
    let run = compress(&wav, &Opts { format: Some(4), target_bytes: Some(20_000), ..Opts::default() });
    assert_eq!(run.ok().extension, "flac");
    assert!(run.has_note("target not reachable"));
}

#[test]
fn hostile_and_damaged_inputs_fail_cleanly() {
    require_tools!();
    let d = tempdir();
    let scratch = d.path().join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let config = Opts::default().config();
    let sink = Recorder::default();

    // Random bytes with an audio name.
    let mut garbage = Vec::with_capacity(64 * 1024);
    let mut x = 0x9E37_79B9u32;
    for _ in 0..garbage.capacity() {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        garbage.push(x as u8);
    }
    let input = InputSource::from_bytes("song.wav", garbage.clone(), &scratch);
    assert!(matches!(WAV.compress(&input, &config, &sink), Err(CodecError::Corrupt(_) | CodecError::Unsupported(_))));

    // A RIFF header claiming 65535 channels.
    let mut header =
        b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\xff\xff\x44\xac\0\0\x10\xb1\x02\0\x04\0\x10\0data\0\0\0\0".to_vec();
    header.extend_from_slice(&garbage[..4096]);
    let input = InputSource::from_bytes("odd.wav", header, &scratch);
    assert!(WAV.compress(&input, &config, &sink).is_err());

    // An M4A cut before its sample tables.
    let m4a = fixture(d.path(), "cut.m4a", &noise(4, 44_100), &["-c:a", "aac", "-b:a", "128k"]);
    let bytes = std::fs::read(&m4a).unwrap();
    let input = InputSource::from_bytes("cut.m4a", bytes[..bytes.len() / 2].to_vec(), &scratch);
    assert!(M4A.compress(&input, &config, &sink).is_err());

    // A FLAC with a damaged frame: Lossless refuses rather than drop samples silently.
    let flac = fixture(d.path(), "hit.flac", &music(10, 44_100), &["-c:a", "flac"]);
    let mut bytes = std::fs::read(&flac).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid..mid + 16].copy_from_slice(&[0xDE; 16]);
    std::fs::write(&flac, &bytes).unwrap();
    let run = compress(&flac, &Opts { intensity: Some(0), ..Opts::default() });
    assert!(matches!(run.result, Err(CodecError::Corrupt(_))), "{:?}", run.result.as_ref().err());
    // Balanced skips the damaged frame and says so.
    let run = compress(&flac, &Opts::default());
    assert!(run.has_note("skipped damaged audio frames"), "{:?}", run.ok().notes);

    // Nothing but the input bytes was left behind.
    let left: Vec<_> =
        leftovers(&scratch, None).into_iter().filter(|p| !p.to_string_lossy().contains("input-")).collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn video_mp4_is_left_to_the_video_codec() {
    require_tools!();
    let d = tempdir();
    let clip = d.path().join("clip.mp4");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc=d=1:s=64x64:r=10",
        "-f",
        "lavfi",
        "-i",
        "sine=d=1",
        "-c:v",
        "mpeg4",
        "-c:a",
        "aac",
        "-movflags",
        "+faststart",
        &clip.to_string_lossy(),
    ]);
    let header = &std::fs::read(&clip).unwrap()[..4096];
    assert_eq!(M4A.sniff(header), 0);
    let song = fixture(d.path(), "song.m4a", &music(1, 44_100), &["-c:a", "aac"]);
    assert!(M4A.sniff(&std::fs::read(&song).unwrap()[..4096]) >= 200);
}

#[test]
fn cancellation_stops_and_cleans_up() {
    require_tools!();
    let d = tempdir();
    let wav = fixture(d.path(), "long.wav", &noise(120, 48_000), &["-c:a", "pcm_s24le"]);
    let sink = Recorder { cancel_at: Some(5), ..Recorder::default() };
    let run = compress_with(&wav, &Opts { intensity: Some(0), ..Opts::default() }, sink);
    assert!(matches!(run.result, Err(CodecError::Cancelled)), "{:?}", run.result.as_ref().map(|m| &m.notes));
    let scratch = d.path().join("scratch-long.wav");
    assert!(leftovers(&scratch, None).is_empty(), "{:?}", leftovers(&scratch, None));
}

#[test]
fn alac_stays_alac_when_lossless() {
    require_tools!();
    let d = tempdir();
    let alac = fixture(d.path(), "library.m4a", &song(6, 44_100), &["-c:a", "alac", "-compression_level", "0"]);
    let run = compress(&alac, &Opts { intensity: Some(0), ..Opts::default() });
    assert_eq!(run.ok().extension, "m4a");
    assert_eq!(probe(&run.path()).audio().codec_name, "alac");
    assert_eq!(pcm_md5(&alac), pcm_md5(&run.path()));
    let run = compress(&alac, &Opts { preview_px: Some(256), ..Opts::default() });
    assert_eq!(run.ok().extension, "opus");
    assert_duration(&run.path(), 6.0);
    assert_waveform(&run);
}

/// An ID3v2.3 tag whose body (one PRIV frame) is `body` bytes; larger than the 4 KiB sniff
/// window when big.
fn id3_tag(body: usize) -> Vec<u8> {
    let payload = body - 10;
    let mut tag = b"ID3\x03\x00\x00".to_vec();
    tag.extend((0..4).rev().map(|i| ((body >> (7 * i)) & 0x7F) as u8));
    tag.extend_from_slice(b"PRIV");
    tag.extend_from_slice(&(payload as u32).to_be_bytes());
    tag.extend_from_slice(&[0, 0]);
    tag.extend(std::iter::repeat_n(0u8, payload));
    assert_eq!(tag.len(), 10 + body);
    tag
}

#[test]
fn id3_prefixed_adts_and_flac_are_not_mistaken_for_mp3() {
    require_tools!();
    let d = tempdir();
    let tag = id3_tag(10_000);
    let adts = fixture(d.path(), "plain.aac", &noise(4, 44_100), &["-c:a", "aac", "-b:a", "96k", "-f", "adts"]);
    let tagged = d.path().join("podcast.aac");
    std::fs::write(&tagged, [tag.clone(), std::fs::read(&adts).unwrap()].concat()).unwrap();
    let run = compress(&tagged, &Opts::default());
    assert_eq!(run.ok().extension, "aac", "{:?}", run.ok().notes);
    assert_eq!(pcm_md5(&adts), pcm_md5(&run.path()));

    let flac = fixture(d.path(), "plain.flac", &music(4, 44_100), &["-c:a", "flac", "-compression_level", "0"]);
    let tagged = d.path().join("tagged.flac");
    std::fs::write(&tagged, [tag, std::fs::read(&flac).unwrap()].concat()).unwrap();
    let run = compress(&tagged, &Opts { intensity: Some(0), format: Some(1), ..Opts::default() });
    assert_eq!(run.ok().extension, "flac", "{:?}", run.ok().notes);
    assert_eq!(pcm_md5(&flac), pcm_md5(&run.path()));
}

/// An ID3v1 tag, as taggers append it to FLAC and MP3 files.
fn id3v1() -> Vec<u8> {
    let mut tag = b"TAGEvening Song".to_vec();
    tag.resize(128, 0);
    tag
}

#[test]
fn flac_with_trailing_tags_stays_lossless() {
    require_tools!();
    let d = tempdir();
    let flac = fixture(d.path(), "plain.flac", &music(4, 44_100), &["-c:a", "flac", "-compression_level", "0"]);
    let tagged = d.path().join("tagged.flac");
    std::fs::write(&tagged, [std::fs::read(&flac).unwrap(), id3v1()].concat()).unwrap();
    // FFmpeg reads the tag as a damaged frame; the lossless path must neither fail nor warn.
    let run = compress(&tagged, &Opts { intensity: Some(0), ..Opts::default() });
    assert_eq!(run.ok().extension, "flac");
    assert_eq!(pcm_md5(&flac), pcm_md5(&run.path()));
    assert!(!run.has_note("damaged"), "{:?}", run.ok().notes);
    let run = compress(&tagged, &Opts::default());
    assert_eq!(run.ok().extension, "opus");
    assert!(!run.has_note("damaged"), "{:?}", run.ok().notes);
    assert_duration(&run.path(), 4.0);
}

#[test]
fn surround_layouts_are_relabelled_or_kept_discrete() {
    require_tools!();
    let d = tempdir();
    let wav = |name: &str, layout: &str| {
        let graph = format!("sine=f=220:d=3:r=48000,aformat=channel_layouts={layout}");
        fixture(d.path(), name, &graph, &["-c:a", "pcm_s16le"])
    };
    // Same speakers under the other side/back naming: relabelled to the Vorbis layout.
    for (name, layout, channels, expected) in [
        ("quad-side.wav", "quad(side)", 4, "quad"),
        ("back-centre.wav", "6.1(back)", 7, "6.1"),
        ("back.wav", "5.1", 6, "5.1"),
    ] {
        let run = compress(&wav(name, layout), &Opts::default());
        let p = probe(&run.path());
        assert_eq!((p.audio().codec_name.as_str(), p.audio().channels), ("opus", channels), "{layout}");
        assert_eq!(p.audio().channel_layout, expected, "{layout}");
    }
    // 4.0 has a front centre and no LFE, unlike quad: every channel is kept, none remixed.
    let run = compress(&wav("four.wav", "4.0"), &Opts::default());
    let p = probe(&run.path());
    assert_eq!((p.audio().codec_name.as_str(), p.audio().channels), ("opus", 4));
    // AAC writes 5.1(side) without a standard configuration; relabelled it reads as 5.1.
    let side = wav("side.wav", "5.1(side)");
    let run = compress(&side, &Opts { format: Some(3), ..Opts::default() });
    let p = probe(&run.path());
    assert_eq!((p.audio().codec_name.as_str(), p.audio().channel_layout.as_str()), ("aac", "5.1"));
}

#[test]
fn chapters_survive_strip() {
    require_tools!();
    let d = tempdir();
    let meta = d.path().join("chapters.txt");
    std::fs::write(
        &meta,
        ";FFMETADATA1\ntitle=Audiobook\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=3000\ntitle=Opening\n\
         [CHAPTER]\nTIMEBASE=1/1000\nSTART=3000\nEND=6000\ntitle=Second\n",
    )
    .unwrap();
    let book = d.path().join("book.m4b");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        &music(6, 44_100),
        "-i",
        &meta.to_string_lossy(),
        "-map_metadata",
        "1",
        "-map_chapters",
        "1",
        "-c:a",
        "aac",
        "-b:a",
        "64k",
        &book.to_string_lossy(),
    ]);
    assert_eq!(probe(&book).chapters, ["Opening", "Second"]);
    // Kept as AAC (remux), re-encoded to Opus or MP3: tags go, chapter marks and titles stay.
    for opts in
        [Opts::default(), Opts { format: Some(2), ..Opts::default() }, Opts { format: Some(5), ..Opts::default() }]
    {
        let run = compress(&book, &opts);
        let p = probe(&run.path());
        assert_eq!(p.tag("title"), None, "{:?}", run.ok().notes);
        assert_eq!(p.chapters, ["Opening", "Second"], "{:?}", run.ok().notes);
    }
}

#[test]
fn max_size_counts_a_kept_cover() {
    require_tools!();
    let d = tempdir();
    // A 128 kbps MP3 with a large cover: the audio alone fits the target, audio and cover do not.
    let cover = d.path().join("cover.png");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "nullsrc=s=600x600,geq=random(1)*255:128:128",
        "-frames:v",
        "1",
        &cover.to_string_lossy(),
    ]);
    let mp3 = d.path().join("cover.mp3");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        &noise(30, 44_100),
        "-i",
        &cover.to_string_lossy(),
        "-map",
        "0:a",
        "-map",
        "1:v",
        "-c:a",
        "libmp3lame",
        "-b:a",
        "128k",
        "-c:v",
        "copy",
        "-disposition:v",
        "attached_pic",
        &mp3.to_string_lossy(),
    ]);
    let cover_len = len(&cover);
    assert!(cover_len > 200_000, "cover {cover_len} bytes");
    // Copying the MP3 would miss the target, and base64 in Ogg would leave Opus below its
    // floor: AAC in M4A carries the cover and fits.
    let target = len(&mp3) * 85 / 100;
    let run = compress(&mp3, &Opts { keep_metadata: true, target_bytes: Some(target), ..Opts::default() });
    assert!(run.size() <= target, "{} for a {target} target: {:?}", run.size(), run.ok().notes);
    assert_eq!(run.ok().extension, "m4a", "{:?}", run.ok().notes);
    assert_eq!(probe(&run.path()).pictures(), 1, "Keep still carries the cover");
    // Stripped, the cover no longer counts: the MP3 frames are copied unchanged.
    let run = compress(&mp3, &Opts { target_bytes: Some(target), ..Opts::default() });
    assert!(run.size() <= target, "{} for a {target} target: {:?}", run.size(), run.ok().notes);
    assert_eq!((run.ok().extension.as_str(), probe(&run.path()).pictures()), ("mp3", 0));
    assert_eq!(pcm_md5(&mp3), pcm_md5(&run.path()));
}

#[test]
fn mp2_with_an_id3_cover_is_remuxed_without_tags() {
    require_tools!();
    let d = tempdir();
    // Broadcast MP2 files sometimes carry an ID3v2 tag that FFmpeg's MP2 muxer cannot write back.
    let cover = d.path().join("c.png");
    ffmpeg(&["-f", "lavfi", "-i", "color=c=red:s=64x64", "-frames:v", "1", &cover.to_string_lossy()]);
    let donor = d.path().join("donor.mp3");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "sine=d=1",
        "-i",
        &cover.to_string_lossy(),
        "-map",
        "0:a",
        "-map",
        "1:v",
        "-c:a",
        "libmp3lame",
        "-c:v",
        "copy",
        "-disposition:v",
        "attached_pic",
        "-id3v2_version",
        "3",
        "-metadata",
        "title=News",
        &donor.to_string_lossy(),
    ]);
    let donor = std::fs::read(&donor).unwrap();
    let tag_len = 10 + donor[6..10].iter().fold(0usize, |acc, &b| (acc << 7) | usize::from(b & 0x7F));
    let raw = fixture(d.path(), "raw.mp2", &noise(4, 48_000), &["-c:a", "mp2", "-b:a", "192k", "-f", "mp2"]);
    let tagged = d.path().join("bulletin.mp2");
    std::fs::write(&tagged, [&donor[..tag_len], &std::fs::read(&raw).unwrap()].concat()).unwrap();
    let run = compress(&tagged, &Opts { keep_metadata: true, intensity: Some(0), ..Opts::default() });
    assert_eq!(run.ok().extension, "mp2");
    assert!(run.has_note("tags and cover art dropped"), "{:?}", run.ok().notes);
    assert_eq!(pcm_md5(&raw), pcm_md5(&run.path()));
}

#[test]
fn waveform_follows_the_session_preview_edge() {
    require_tools!();
    let d = tempdir();
    let wav = fixture(d.path(), "edge.wav", &music(4, 44_100), &["-c:a", "pcm_s16le"]);
    // Symphonia has no Opus decoder, so this one is measured by FFmpeg's astats side output.
    let opus = fixture(d.path(), "edge.opus", &music(4, 48_000), &["-c:a", "libopus", "-b:a", "256k"]);
    for src in [&wav, &opus] {
        let headless = compress(src, &Opts::default());
        headless.ok();
        assert!(headless.sink.waveforms.lock().unwrap().is_empty(), "no viewer, no waveform");
        let measured = invocations_of(src).into_iter().any(|a| a.iter().any(|x| x.contains("astats")));
        assert!(!measured, "no loudness measurement without a viewer");

        let small = compress(src, &Opts { preview_px: Some(96), ..Opts::default() });
        small.ok();
        let waves = small.sink.waveforms.lock().unwrap();
        assert_eq!(waves.iter().map(Vec::len).collect::<Vec<_>>(), [96], "at most one bucket per pixel");
        assert_eq!(waves[0].iter().copied().max(), Some(255));
    }
}

#[test]
fn ffmpeg_runs_on_one_thread() {
    require_tools!();
    let d = tempdir();
    let wav = fixture(d.path(), "threads.wav", &music(2, 44_100), &["-c:a", "pcm_s16le"]);
    let mut config = Opts { preview_px: Some(256), ..Opts::default() }.config();
    config.set(lighter_plugin_sdk::common::reserved::THREADS, lighter_plugin_sdk::ParamValue::Number(8.0));
    let run = compress_config(&wav, &config);
    run.ok();
    let runs = invocations_of(&wav);
    assert!(!runs.is_empty());
    for args in runs.iter().filter(|a| a.iter().any(|x| x == "-i")) {
        let value = |name: &str| args.windows(2).find(|w| w[0] == name).map(|w| w[1].clone());
        assert_eq!(value("-threads").as_deref(), Some("1"), "{args:?}");
        assert_eq!(value("-filter_threads").as_deref(), Some("1"), "{args:?}");
    }
}
