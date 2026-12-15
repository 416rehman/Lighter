//! Explicit video conversions through the bundled FFmpeg. Inspect encoded tracks with ffprobe.

mod common;

use std::path::{Path, PathBuf};

use codec_video::{MOV, MP4};
use common::{Config, Gpu};
use lighter_plugin_sdk::{CodecError, NullSink, ParamValue};

/// A deliberately tiny source. User-requested edits must survive even when they grow the file.
fn source_named(tools: &Path, dir: &Path, name: &str, with_audio: bool) -> PathBuf {
    let out = dir.join(name);
    let mut args = vec!["-f", "lavfi", "-i", "color=c=blue:size=320x240:rate=24:duration=2"];
    if with_audio {
        args.extend([
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100:duration=1.75,adelay=250:all=1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000:duration=2",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "2:a",
            "-c:a",
            "aac",
        ]);
    }
    args.extend(["-c:v", "libx264", "-threads", "1", "-metadata", "title=Private"]);
    common::make(tools, &args, &out);
    out
}

fn source(tools: &Path, dir: &Path, with_audio: bool) -> PathBuf {
    source_named(tools, dir, "clip.mp4", with_audio)
}

fn convert(index: u16) -> Config {
    Config::new().set("__threads", ParamValue::Number(1.)).set("video_format", ParamValue::Enum(index))
}

#[test]
fn explicit_video_formats_choose_compatible_encoders_and_keep_all_soundtracks() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let mp4_src = source(&tools, dir.path(), true);
    let mov_src = source_named(&tools, dir.path(), "clip.mov", true);
    for (codec, src, format, extension, container, video, audio) in [
        (&MOV, &mov_src, 1, "mp4", "mp4", "hevc", "aac"),
        (&MP4, &mp4_src, 2, "mov", "mov", "hevc", "aac"),
        (&MP4, &mp4_src, 3, "mkv", "matroska", "hevc", "aac"),
        (&MP4, &mp4_src, 4, "webm", "webm", "av1", "opus"),
        (&MP4, &mp4_src, 5, "avi", "avi", "h264", "mp3"),
    ] {
        let config = convert(format);
        let (_scratch, result) = common::compress(codec, src, &config, &NullSink);
        let meta = result.unwrap_or_else(|e| panic!("{extension}: {e}"));
        assert!(meta.transformed);
        assert_eq!(meta.extension, extension);
        let out = common::output_path(&meta);
        let after = common::probe(&tools, &out);
        assert!(after["format"]["format_name"].as_str().unwrap().contains(container));
        assert_eq!(common::streams(&after, "video")[0]["codec_name"], video, "{extension}");
        let tracks = common::streams(&after, "audio");
        assert_eq!(tracks.len(), 2, "{extension}");
        assert!(tracks.iter().all(|s| s["codec_name"] == audio), "{extension}: {tracks:?}");
        assert!((common::duration(&after) - 2.0).abs() < 0.15, "{extension}");
    }
}

#[test]
fn resize_uses_display_pixels_for_video_and_gif_even_when_the_edit_grows_the_file() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = source(&tools, dir.path(), true);
    for (format, mode, width, height, smaller, expected) in [
        (1, 1, 0, 0, true, (160, 120)),
        (1, 2, 180, 100, true, (132, 100)),
        (1, 3, 161, 91, true, (160, 90)),
        (9, 3, 159, 89, true, (159, 89)),
        (9, 2, 800, 600, false, (800, 600)),
    ] {
        let config = convert(format)
            .set("hardware", ParamValue::Enum(1))
            .set("resize", ParamValue::Enum(mode))
            .set("resize_percent", ParamValue::Number(50.))
            .set("resize_width", ParamValue::Number(width.into()))
            .set("resize_height", ParamValue::Number(height.into()))
            .set("smaller_only", ParamValue::Bool(smaller))
            .set("trim_end", ParamValue::Number(0.5));
        let (_scratch, result) = common::compress(&MP4, &src, &config, &NullSink);
        let meta = result.unwrap();
        assert!(meta.transformed);
        assert_eq!((meta.width.unwrap(), meta.height.unwrap()), expected);
        let after = common::probe(&tools, &common::output_path(&meta));
        let video = common::streams(&after, "video")[0];
        assert_eq!(video["width"], expected.0);
        assert_eq!(video["height"], expected.1);
        assert_eq!(common::streams(&after, "audio").len(), if format == 9 { 0 } else { 2 });
    }
}

#[test]
fn resize_does_not_fall_back_to_stream_copy_or_silently_shrink_to_a_byte_target() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = source(&tools, dir.path(), false);
    let scale = || {
        convert(1)
            .set("hardware", ParamValue::Enum(1))
            .set("resize", ParamValue::Enum(1))
            .set("resize_percent", ParamValue::Number(200.))
            .set("smaller_only", ParamValue::Bool(false))
    };
    let (_, err) = common::compress(&MP4, &src, &scale().intensity(0), &NullSink);
    assert!(matches!(err, Err(CodecError::Unsupported(m)) if m.contains("resize")));
    for target in [None, Some(900)] {
        let config = scale().set("max_size", ParamValue::ByteSize(target));
        let (_scratch, result) = common::compress(&MP4, &src, &config, &NullSink);
        let meta = result.unwrap();
        assert!(meta.transformed);
        let after = common::probe(&tools, &common::output_path(&meta));
        let video = common::streams(&after, "video")[0];
        assert_eq!(video["width"], 640);
        assert_eq!(video["height"], 480);
    }
}

#[test]
fn same_format_selection_never_exceeds_input_size() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = dir.path().join("already-tiny.mp4");
    common::make(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=black:size=160x120:rate=10:duration=2",
            "-c:v",
            "libx265",
            "-crf",
            "34",
            "-threads",
            "1",
        ],
        &src,
    );
    let in_len = std::fs::metadata(&src).unwrap().len();
    for format in [0, 1] {
        let (_scratch, result) = common::compress(&MP4, &src, &convert(format), &NullSink);
        match result {
            Err(CodecError::AlreadyOptimal(_)) => {}
            Ok(meta) => {
                assert!(!meta.transformed);
                let out_len = std::fs::metadata(common::output_path(&meta)).unwrap().len();
                assert!(out_len < in_len, "format {format}: {out_len} >= {in_len}");
            }
            Err(other) => panic!("format {format}: unexpected error {other:?}"),
        }
    }
}

#[test]
fn extraction_uses_first_track_trims_and_strips_metadata_without_video() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = source(&tools, dir.path(), true);
    for (format, extension, codec) in [(6, "mp3", "mp3"), (7, "wav", "pcm_s24le"), (8, "flac", "flac")] {
        let config = convert(format)
            .set("trim_start", ParamValue::Number(0.3))
            .set("trim_end", ParamValue::Number(1.3))
            .set("audio", ParamValue::Enum(4));
        let (_scratch, result) = common::compress(&MP4, &src, &config, &NullSink);
        let meta = result.unwrap_or_else(|e| panic!("{extension}: {e}"));
        assert_eq!(meta.extension, extension);
        assert_eq!(meta.duration_ms, Some(1000));
        assert!(meta.transformed);
        let out = common::output_path(&meta);
        let after = common::probe(&tools, &out);
        assert_eq!(after["streams"].as_array().unwrap().len(), 1);
        assert_eq!(after["streams"][0]["codec_name"], codec);
        assert_eq!(after["streams"][0]["sample_rate"], "44100");
        assert!((common::duration(&after) - 1.0).abs() < 0.1);
        assert!(after["format"]["tags"]["title"].is_null());
        // The first 250 ms of track 1 are silent. A cut at 300 ms should begin with the tone.
        let start = std::process::Command::new(common::ffmpeg(&tools))
            .args(["-nostdin", "-v", "error", "-threads", "1", "-i"])
            .arg(&out)
            .args(["-t", "0.1", "-f", "s16le", "-"])
            .output()
            .unwrap();
        assert!(start.status.success());
        assert!(
            start.stdout.chunks_exact(2).any(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() > 1000),
            "{extension}"
        );
    }
}

#[test]
fn mute_discards_every_audio_track_including_on_lossless_remux() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = source(&tools, dir.path(), true);
    for config in [convert(0).intensity(0), convert(5), convert(4).set("trim_end", ParamValue::Number(1.0))] {
        let config = config.set("audio", ParamValue::Enum(4));
        let (_scratch, result) = common::compress(&MP4, &src, &config, &NullSink);
        let meta = result.unwrap();
        assert!(meta.transformed);
        let after = common::probe(&tools, &common::output_path(&meta));
        assert_eq!(common::streams(&after, "video").len(), 1);
        assert!(common::streams(&after, "audio").is_empty());
    }
}

#[test]
fn extraction_refuses_overwrite_silent_video_and_lossy_conversion_in_lossless_mode() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = source(&tools, dir.path(), true);
    for (config, message) in [
        (convert(7).set("output", ParamValue::Enum(1)), "Beside"),
        (convert(6).intensity(0), "FLAC"),
        (convert(4).intensity(0), "WebM"),
    ] {
        let before = std::fs::read(&src).unwrap();
        let (_scratch, result) = common::compress(&MP4, &src, &config, &NullSink);
        assert!(matches!(&result, Err(CodecError::Unsupported(m)) if m.contains(message)), "{result:?}");
        assert_eq!(std::fs::read(&src).unwrap(), before);
    }
    let silent = source(&tools, dir.path(), false);
    let (_scratch, result) = common::compress(&MP4, &silent, &convert(8), &NullSink);
    assert!(matches!(result, Err(CodecError::Unsupported(m)) if m.contains("no audio track")));
}

#[test]
fn gif_exports_a_silent_loop_of_the_requested_frames() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = dir.path().join("animated.mp4");
    // The first second is solid red. The requested excerpt contains the moving pattern.
    common::make(
        &tools,
        &[
            "-filter_threads",
            "1",
            "-f",
            "lavfi",
            "-i",
            r"testsrc2=size=800x450:rate=30:duration=2,drawbox=w=iw:h=ih:t=fill:color=red:enable=lt(t\,1)",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2",
            "-c:a",
            "aac",
            "-c:v",
            "libx264",
            "-crf",
            "30",
            "-threads",
            "1",
        ],
        &src,
    );
    // GIF ignores an inherited Copy setting because it has no soundtrack.
    let config = || {
        convert(9)
            .set("trim_start", ParamValue::Number(1.1))
            .set("trim_end", ParamValue::Number(1.9))
            .set("audio", ParamValue::Enum(1))
    };
    let mut balanced = 0;
    for (config, frames) in [
        (config(), 16),
        (config().intensity(2), 10),
        (config().set("__target_bytes", ParamValue::ByteSize(Some(50_000))), 16),
    ] {
        let (_scratch, result) = common::compress(&MP4, &src, &config, &NullSink);
        let meta = result.unwrap();
        assert!(meta.transformed);
        assert_eq!(meta.extension, "gif");
        assert_eq!(meta.duration_ms, Some(800));
        let path = common::output_path(&meta);
        let data = std::fs::read(&path).unwrap();
        assert!(data.starts_with(b"GIF89a"));
        let repeat = b"NETSCAPE2.0\x03\x01\x00\x00\x00";
        assert!(data.windows(repeat.len()).any(|s| s == repeat));
        let after = common::probe(&tools, &path);
        assert_eq!(after["format"]["format_name"], "gif");
        assert_eq!(after["streams"].as_array().unwrap().len(), 1);
        let video = &after["streams"][0];
        assert_eq!(video["codec_name"], "gif");
        assert_eq!(video["width"], meta.width.unwrap());
        assert_eq!(video["height"], meta.height.unwrap());
        assert_eq!(video["nb_frames"], frames.to_string());
        assert!((common::duration(&after) - 0.8).abs() < 0.011);
        if config.0.target_bytes().is_some() {
            assert!(meta.width.unwrap() < 640);
            assert!(data.len() < balanced);
        } else if frames == 10 {
            assert_eq!(meta.width, Some(480));
        } else {
            assert_eq!((meta.width, meta.height), (Some(640), Some(360)));
            balanced = data.len();
            assert!(balanced as u64 > src.metadata().unwrap().len());
            let first = std::process::Command::new(common::ffmpeg(&tools))
                .args(["-v", "error", "-threads", "1", "-filter_threads", "1", "-i"])
                .arg(path)
                .args(["-vf", "scale=1:1:flags=area", "-frames:v", "1", "-threads", "1"])
                .args(["-pix_fmt", "rgb24", "-f", "rawvideo", "-"])
                .output()
                .unwrap();
            assert!(first.status.success());
            assert_eq!(first.stdout.len(), 3);
            assert!(first.stdout[1] > 30 && first.stdout[2] > 30, "retained red lead-in");
        }
    }
}

#[test]
fn gif_rejects_destructive_edits_and_requires_trim_for_long_sources() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = dir.path().join("long.mp4");
    common::make(
        &tools,
        &["-f", "lavfi", "-i", "color=size=80x40:rate=4:duration=31", "-c:v", "libx264", "-threads", "1"],
        &src,
    );
    let original = std::fs::read(&src).unwrap();
    let (_scratch, result) = common::compress(&MP4, &src, &convert(9).set("output", ParamValue::Enum(1)), &NullSink);
    let error = result.unwrap_err();
    assert!(error.to_string().contains("Beside"), "{error}");

    for config in [convert(9).intensity(0), convert(9)] {
        let (_scratch, result) = common::compress(&MP4, &src, &config, &NullSink);
        let meta = result.unwrap_or_else(|e| panic!("GIF should convert without trim/intensity restriction: {e}"));
        assert_eq!(meta.extension, "gif");
        assert!(std::fs::read(common::output_path(&meta)).unwrap().starts_with(b"GIF89a"));
    }
    let config = convert(9).set("trim_start", ParamValue::Number(30.0));
    let cancel = common::Recorder::cancelling_at(30);
    let (_scratch, result) = common::compress(&MP4, &src, &config, &cancel);
    assert!(matches!(result, Err(CodecError::Cancelled)));
    let (_scratch, result) = common::compress(&MP4, &src, &config, &NullSink);
    let meta = result.unwrap();
    assert_eq!((meta.width, meta.height), (Some(80), Some(40)));
    let after = common::probe(&tools, &common::output_path(&meta));
    assert_eq!(after["streams"][0]["nb_frames"], "4");
    assert!((common::duration(&after) - 1.0).abs() < 0.011);
    assert_eq!(std::fs::read(&src).unwrap(), original);
}
