//! End-to-end: fixtures made with the bundled ffmpeg, compressed through the codec with a
//! process-spawning test host, outputs checked with ffprobe. Skips without LIGHTER_TOOLS_DIR.

mod common;

use std::path::{Path, PathBuf};

use codec_video::{AVI, MKV, MOV, MP4, WEBM};
use common::{Config, Gpu, Recorder};
use lighter_plugin_sdk::{CodecError, CodecPlugin, NullSink, ParamValue};

const SRT: &str = "1\n00:00:00,500 --> 00:00:01,500\nHello\n\n2\n00:00:02,000 --> 00:00:03,000\nWorld\n";
const ASS: &str = "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, \
SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, \
BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,20,&H00FFFFFF,\
&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, \
Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.50,0:00:01.50,Default,,0,0,0,,Styled\n";
const CHAPTERS: &str = ";FFMETADATA1\ntitle=Holiday\ncomment=private note\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\n\
END=2000\ntitle=Intro\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=2000\nEND=4000\ntitle=Outro\n";

fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    path
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// 640×360 30 fps H.264 (high quality, so H.265 has room) + AAC 128k + SRT + 2 chapters + tags.
fn rich_mp4(tools: &Path, dir: &Path) -> PathBuf {
    let srt = write(dir, "subs.srt", SRT);
    let meta = write(dir, "meta.txt", CHAPTERS);
    let out = dir.join("rich source.mp4");
    common::make(
        tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=30:duration=4",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=4",
            "-i",
            s(&srt),
            "-f",
            "ffmetadata",
            "-i",
            s(&meta),
            "-map",
            "0",
            "-map",
            "1",
            "-map",
            "2",
            "-map_metadata",
            "3",
            "-map_chapters",
            "3",
            "-c:v",
            "libx264",
            "-crf",
            "8",
            "-preset",
            "veryfast",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-ac",
            "2",
            "-c:s",
            "mov_text",
            "-metadata:s:a:0",
            "language=fra",
            "-movflags",
            "+faststart",
        ],
        &out,
    );
    out
}

#[test]
fn trim_uses_source_timestamps_for_video_and_audio() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = rich_mp4(&tools, dir.path());
    let settings = Config::new()
        .set("codec", ParamValue::Enum(2))
        .set("trim_start", ParamValue::Number(1.1))
        .set("trim_end", ParamValue::Number(2.6));
    let (_scratch, result) = common::compress(&MP4, &src, &settings, &NullSink);
    let meta = result.unwrap();
    assert!(meta.transformed);
    assert_eq!(meta.duration_ms, Some(1500));
    assert!(meta.notes.iter().any(|note| note.contains("Subtitles omitted")));
    let after = common::probe(&tools, &common::output_path(&meta));
    for kind in ["video", "audio"] {
        let stream = common::streams(&after, kind)[0];
        let seconds = stream["duration"].as_str().unwrap().parse::<f64>().unwrap();
        assert!((seconds - 1.5).abs() < 0.05, "{kind} ran for {seconds}s");
        let start = stream["start_time"].as_str().unwrap().parse::<f64>().unwrap();
        assert!(start.abs() < 0.05, "{kind} started at {start}s");
    }
    assert!(common::streams(&after, "subtitle").is_empty());
    assert!((common::duration(&after) - 1.5).abs() < 0.05, "{}", common::duration(&after));
    let overwrite = Config::new().set("trim_end", ParamValue::Number(1.0)).set("output", ParamValue::Enum(1));
    assert!(common::compress(&MP4, &src, &overwrite, &NullSink).1.unwrap_err().message().contains("Beside"));
    let copy = settings.set("audio", ParamValue::Enum(1));
    assert!(common::compress(&MP4, &src, &copy, &NullSink).1.unwrap_err().message().contains("Auto"));
    let lossless = copy.intensity(0);
    assert!(common::compress(&MP4, &src, &lossless, &NullSink).1.unwrap_err().message().contains("Lossless"));
}

#[test]
fn mp4_becomes_hevc_with_everything_kept() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = rich_mp4(&tools, dir.path());
    let before = common::probe(&tools, &src);
    let sink = Recorder::default();
    let (_scratch, result) = common::compress(&MP4, &src, &Config::new().preview(256), &sink);
    let meta = result.unwrap();
    let out = common::output_path(&meta);
    assert_eq!(meta.extension, "mp4");
    assert!(std::fs::metadata(&out).unwrap().len() < std::fs::metadata(&src).unwrap().len());

    let after = common::probe(&tools, &out);
    let video = common::streams(&after, "video");
    assert_eq!(video.len(), 1);
    assert_eq!(video[0]["codec_name"], "hevc");
    assert_eq!(video[0]["codec_tag_string"], "hvc1");
    assert_eq!(video[0]["pix_fmt"], "yuv420p");
    assert_eq!((video[0]["width"].as_u64(), video[0]["height"].as_u64()), (Some(640), Some(360)));
    assert_eq!(video[0]["r_frame_rate"], "30/1");
    assert_eq!(meta.width, Some(640));
    assert_eq!(meta.height, Some(360));

    let audio = common::streams(&after, "audio");
    assert_eq!(audio.len(), 1);
    assert_eq!(audio[0]["codec_name"], "aac", "efficient AAC is copied");
    assert_eq!(audio[0]["tags"]["language"], "fra", "language survives metadata stripping");
    let subs = common::streams(&after, "subtitle");
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0]["codec_name"], "mov_text");
    let chapters = after["chapters"].as_array().unwrap();
    assert_eq!(chapters.len(), 2);
    assert_eq!(chapters[0]["tags"]["title"], "Intro");

    assert!((common::duration(&after) - common::duration(&before)).abs() < 0.1);
    let boxes = common::top_level_boxes(&out);
    let moov = boxes.iter().position(|b| b == "moov").unwrap();
    let mdat = boxes.iter().position(|b| b == "mdat").unwrap();
    assert!(moov < mdat, "faststart: {boxes:?}");

    let tags = &after["format"]["tags"];
    assert!(tags.get("title").is_none(), "title stripped: {tags}");
    assert!(tags.get("comment").is_none());
    assert!(tags.get("encoder").is_none());

    assert!(meta.notes[0].starts_with("H.265 · x265 · CRF 24"), "{:?}", meta.notes);
    assert_eq!(meta.duration_ms.map(|d| d / 100), Some(40));
    assert_eq!(*sink.preview.lock().unwrap(), Some((256, 144, 256 * 144 * 4)));
    let progress = sink.progress.lock().unwrap();
    assert_eq!(progress.last(), Some(&100));
    assert!(progress.windows(2).all(|w| w[0] <= w[1]), "monotonic: {progress:?}");
    assert!(progress.len() > 3);
}

#[test]
fn metadata_keep_copies_tags() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = rich_mp4(&tools, dir.path());
    let config = Config::new().set("metadata", ParamValue::Enum(1));
    let (_scratch, result) = common::compress(&MP4, &src, &config, &NullSink);
    let out = common::output_path(&result.unwrap());
    let after = common::probe(&tools, &out);
    assert_eq!(after["format"]["tags"]["title"], "Holiday");
    assert_eq!(after["format"]["tags"]["comment"], "private note");
}

#[test]
fn prores_mov_becomes_ten_bit_hevc_mov() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = dir.path().join("master.mov");
    common::make(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=25:duration=2",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=2:sample_rate=48000",
            "-c:v",
            "prores_ks",
            "-profile:v",
            "3",
            "-pix_fmt",
            "yuv422p10le",
            "-c:a",
            "pcm_s16le",
            "-vf",
            "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709",
        ],
        &src,
    );
    assert!(MOV.sniff(&std::fs::read(&src).unwrap()[..4096]) >= 200);
    let (_scratch, result) = common::compress(&MOV, &src, &Config::new(), &NullSink);
    let meta = result.unwrap();
    assert_eq!(meta.extension, "mov");
    let out = common::output_path(&meta);
    let after = common::probe(&tools, &out);
    let video = common::streams(&after, "video");
    assert_eq!(video[0]["codec_name"], "hevc");
    assert_eq!(video[0]["codec_tag_string"], "hvc1");
    assert_eq!(video[0]["pix_fmt"], "yuv420p10le");
    assert_eq!(video[0]["color_primaries"], "bt709");
    assert_eq!(video[0]["color_transfer"], "bt709");
    let audio = common::streams(&after, "audio");
    assert_eq!(audio[0]["codec_name"], "aac", "PCM is encoded to AAC in MOV");
    assert!(meta.notes.iter().any(|n| n.contains("ProRes 4:2:2")), "{:?}", meta.notes);
    assert!(meta.notes[0].contains("10-bit"));
    let boxes = common::top_level_boxes(&out);
    assert!(boxes.iter().position(|b| b == "moov") < boxes.iter().position(|b| b == "mdat"));
}

#[test]
fn rotation_is_kept_as_display_metadata() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let plain = dir.path().join("plain.mp4");
    common::make(&tools, &["-f", "lavfi", "-i", "testsrc2=size=320x240:rate=30:duration=2", "-c:v", "libx264"], &plain);
    let src = dir.path().join("portrait.mp4");
    common::make(&tools, &["-display_rotation:v:0", "90", "-i", s(&plain), "-c", "copy"], &src);
    let rotation = common::rotation(&tools, &src).expect("fixture rotation");

    let (_scratch, result) = common::compress(&MP4, &src, &Config::new(), &NullSink);
    let meta = result.unwrap();
    let out = common::output_path(&meta);
    assert_eq!(common::rotation(&tools, &out), Some(rotation));
    let after = common::probe(&tools, &out);
    let video = common::streams(&after, "video");
    assert_eq!((video[0]["width"].as_u64(), video[0]["height"].as_u64()), (Some(320), Some(240)));
    assert_eq!(video[0]["codec_tag_string"], "hvc1");
    assert_eq!((meta.width, meta.height), (Some(240), Some(320)), "display size");
    let boxes = common::top_level_boxes(&out);
    assert!(boxes.iter().position(|b| b == "moov") < boxes.iter().position(|b| b == "mdat"));
}

#[test]
fn mkv_keeps_subtitles_audio_and_chapters() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let srt = write(dir.path(), "a.srt", SRT);
    let ass = write(dir.path(), "b.ass", ASS);
    let meta_file = write(dir.path(), "meta.txt", CHAPTERS);
    let src = dir.path().join("show.mkv");
    common::make(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=24:duration=4",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=4:sample_rate=48000",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=300:duration=4:sample_rate=48000",
            "-i",
            s(&srt),
            "-i",
            s(&ass),
            "-f",
            "ffmetadata",
            "-i",
            s(&meta_file),
            "-map",
            "0",
            "-map",
            "1",
            "-map",
            "2",
            "-map",
            "3",
            "-map",
            "4",
            "-map_chapters",
            "5",
            "-c:v",
            "libx264",
            "-crf",
            "10",
            "-c:a:0",
            "libopus",
            "-b:a:0",
            "96k",
            "-c:a:1",
            "pcm_s16le",
            "-c:s:0",
            "srt",
            "-c:s:1",
            "ass",
            "-metadata:s:s:0",
            "language=deu",
            "-metadata:s:s:0",
            "title=Deutsch",
        ],
        &src,
    );
    let (_scratch, result) = common::compress(&MKV, &src, &Config::new(), &NullSink);
    let meta = result.unwrap();
    assert_eq!(meta.extension, "mkv");
    let after = common::probe(&tools, &common::output_path(&meta));
    assert_eq!(common::streams(&after, "video")[0]["codec_name"], "hevc");
    let audio = common::streams(&after, "audio");
    assert_eq!(audio.len(), 2);
    assert_eq!(audio[0]["codec_name"], "opus");
    assert_eq!(audio[1]["codec_name"], "opus", "PCM becomes Opus in MKV");
    let subs = common::streams(&after, "subtitle");
    assert_eq!(subs.len(), 2);
    assert_eq!(subs[0]["codec_name"], "subrip");
    assert_eq!(subs[0]["tags"]["language"], "deu");
    assert_eq!(subs[0]["tags"]["title"], "Deutsch");
    assert_eq!(subs[1]["codec_name"], "ass");
    assert_eq!(after["chapters"].as_array().unwrap().len(), 2);
}

#[test]
fn explicit_audio_choice_wins() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = rich_mp4(&tools, dir.path());
    let config = Config::new().set("audio", ParamValue::Enum(2));
    let (_scratch, result) = common::compress(&MP4, &src, &config, &NullSink);
    let after = common::probe(&tools, &common::output_path(&result.unwrap()));
    assert_eq!(common::streams(&after, "audio")[0]["codec_name"], "opus");
}

#[test]
fn webm_becomes_av1() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = dir.path().join("clip.webm");
    common::make(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=30:duration=2",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=2:sample_rate=48000",
            "-c:v",
            "libvpx-vp9",
            "-b:v",
            "2M",
            "-deadline",
            "realtime",
            "-c:a",
            "libvorbis",
        ],
        &src,
    );
    assert!(WEBM.sniff(&std::fs::read(&src).unwrap()) >= 200);
    assert_eq!(MKV.sniff(&std::fs::read(&src).unwrap()), 0);
    let (_scratch, result) = common::compress(&WEBM, &src, &Config::new(), &NullSink);
    let meta = result.unwrap();
    assert_eq!(meta.extension, "webm");
    let after = common::probe(&tools, &common::output_path(&meta));
    assert_eq!(common::streams(&after, "video")[0]["codec_name"], "av1");
    let audio = common::streams(&after, "audio")[0]["codec_name"].as_str().unwrap().to_owned();
    assert!(audio == "vorbis" || audio == "opus", "{audio}");
    assert!(meta.notes.iter().any(|n| n.contains("encoded AV1")), "{:?}", meta.notes);
}

#[test]
fn avi_becomes_mp4() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = dir.path().join("old.avi");
    common::make(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=25:duration=2",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=2:sample_rate=44100",
            "-c:v",
            "mpeg4",
            "-q:v",
            "2",
            "-c:a",
            "pcm_s16le",
        ],
        &src,
    );
    assert!(AVI.sniff(&std::fs::read(&src).unwrap()[..4096]) >= 200);
    let (_scratch, result) = common::compress(&AVI, &src, &Config::new(), &NullSink);
    let meta = result.unwrap();
    assert_eq!(meta.extension, "mp4");
    let out = common::output_path(&meta);
    assert_eq!(out.extension().unwrap(), "mp4");
    let after = common::probe(&tools, &out);
    assert_eq!(common::streams(&after, "video")[0]["codec_name"], "hevc");
    assert_eq!(common::streams(&after, "audio")[0]["codec_name"], "aac");
    assert!(meta.notes.iter().any(|n| n.contains("AVI → MP4")));
}

#[test]
fn lossless_only_remuxes() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = rich_mp4(&tools, dir.path());
    let (_scratch, result) = common::compress(&MP4, &src, &Config::new().intensity(0), &NullSink);
    let meta = result.unwrap();
    let out = common::output_path(&meta);
    assert_eq!(common::packet_md5(&tools, &src, "0:v"), common::packet_md5(&tools, &out, "0:v"));
    assert_eq!(common::packet_md5(&tools, &src, "0:a"), common::packet_md5(&tools, &out, "0:a"));
    assert!(meta.notes.iter().any(|n| n.contains("without re-encoding")));
    let after = common::probe(&tools, &out);
    assert!(after["format"]["tags"].get("title").is_none());
    assert_eq!(after["chapters"].as_array().unwrap().len(), 2);

    let mkv = dir.path().join("copy.mkv");
    common::make(
        &tools,
        &["-i", s(&src), "-map", "0:v", "-map", "0:a", "-map", "0:s", "-c", "copy", "-c:s", "srt"],
        &mkv,
    );
    let (_scratch, result) = common::compress(&MKV, &mkv, &Config::new().intensity(0), &NullSink);
    let out = common::output_path(&result.unwrap());
    assert_eq!(common::packet_md5(&tools, &mkv, "0:v"), common::packet_md5(&tools, &out, "0:v"));
}

#[test]
fn target_size_is_met_within_five_percent() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = dir.path().join("noisy.mp4");
    common::make(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=30:duration=8,noise=alls=24:allf=t",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=8:sample_rate=48000",
            "-c:v",
            "libx264",
            "-crf",
            "16",
            "-preset",
            "veryfast",
            "-c:a",
            "aac",
            "-b:a",
            "96k",
        ],
        &src,
    );
    let input = std::fs::metadata(&src).unwrap().len();
    let target: u64 = 600_000;
    assert!(target * 7 < input, "fixture too small: {input}");
    let config = Config::new().set("__target_bytes", ParamValue::ByteSize(Some(target)));
    let (_scratch, result) = common::compress(&MP4, &src, &config, &NullSink);
    let meta = result.unwrap();
    let written = std::fs::metadata(common::output_path(&meta)).unwrap().len();
    let error = (written as f64 - target as f64) / target as f64;
    eprintln!("x265 two-pass: {written} bytes ({:+.1}%) {:?}", error * 100.0, meta.notes);
    assert!(error.abs() <= 0.05, "{written} vs {target} ({:+.1}%), notes {:?}", error * 100.0, meta.notes);
    assert!(meta.notes[0].contains("2-pass"), "{:?}", meta.notes);
}

#[test]
fn hdr10_metadata_survives() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = dir.path().join("hdr.mkv");
    common::make(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=24:duration=1",
            "-pix_fmt",
            "yuv420p10le",
            "-c:v",
            "libx265",
            "-crf",
            "8",
            "-preset",
            "ultrafast",
            "-vf",
            "setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc",
            "-x265-params",
            "log-level=error:hdr10=1:master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,1):max-cll=1000,400",
        ],
        &src,
    );
    for (codec, name) in [(0, "hevc"), (1, "av1")] {
        let sink = Recorder::default();
        let config = Config::new().intensity(2).set("codec", ParamValue::Enum(codec)).preview(256);
        let (_scratch, result) = common::compress(&MKV, &src, &config, &sink);
        let meta = result.unwrap();
        assert_eq!(*sink.preview.lock().unwrap(), Some((256, 192, 256 * 192 * 4)), "tone-mapped preview");
        let out = common::output_path(&meta);
        let after = common::probe(&tools, &out);
        let video = common::streams(&after, "video");
        assert_eq!(video[0]["codec_name"], name);
        assert_eq!(video[0]["pix_fmt"], "yuv420p10le");
        assert_eq!(video[0]["color_transfer"], "smpte2084");
        assert_eq!(video[0]["color_primaries"], "bt2020");
        let frames = std::process::Command::new(common::ffprobe(&tools))
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-read_intervals",
                "%+#1",
                "-show_frames",
                "-print_format",
                "json",
            ])
            .arg(&out)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&frames.stdout);
        assert!(text.contains("Mastering display metadata"), "{name}: {text}");
        assert!(text.contains("Content light level metadata"), "{name}");
        assert!(text.contains("\"max_content\": 1000"), "{name}");
    }
}

#[test]
fn already_compact_video_is_remuxed() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = dir.path().join("tiny.mp4");
    common::make(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=30:duration=24",
            "-c:v",
            "libx265",
            "-crf",
            "40",
            "-preset",
            "fast",
            "-x265-params",
            "log-level=error",
            "-tag:v",
            "hvc1",
        ],
        &src,
    );
    let (_scratch, result) = common::compress(&MP4, &src, &Config::new(), &NullSink);
    let meta = result.unwrap();
    let out = common::output_path(&meta);
    assert!(meta.notes.iter().any(|n| n.contains("remuxed without re-encoding")), "{:?}", meta.notes);
    assert_eq!(common::packet_md5(&tools, &src, "0:v"), common::packet_md5(&tools, &out, "0:v"));
}

#[test]
fn hardware_auto_produces_valid_output() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = dir.path().join("hw.mp4");
    common::make(
        &tools,
        &["-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30:duration=3", "-c:v", "libx264", "-crf", "6"],
        &src,
    );
    let config = Config::new().set("hardware", ParamValue::Enum(0));
    let (_scratch, result) = common::compress(&MP4, &src, &config, &NullSink);
    let meta = result.unwrap();
    eprintln!("hardware auto: {:?}", meta.notes);
    let after = common::probe(&tools, &common::output_path(&meta));
    let video = common::streams(&after, "video");
    assert_eq!(video[0]["codec_name"], "hevc");
    assert_eq!(video[0]["codec_tag_string"], "hvc1");
    assert!(meta.notes[0].starts_with("H.265"), "{:?}", meta.notes);
}

#[test]
fn corrupt_input_is_reported_as_corrupt() {
    let Some(_tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let mut bytes = b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isomiso2".to_vec();
    let mut x = 0x2545_f491_4f6c_dd1du64;
    bytes.extend((0..200_000).map(|_| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x as u8
    }));
    let garbage = dir.path().join("broken.mp4");
    std::fs::write(&garbage, &bytes).unwrap();
    assert!(MP4.sniff(&bytes[..4096]) >= 200);
    let (_scratch, result) = common::compress(&MP4, &garbage, &Config::new(), &NullSink);
    assert!(matches!(result, Err(CodecError::Corrupt(_))), "{result:?}");

    let mut mkv = vec![0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x82, 0x88];
    mkv.extend_from_slice(b"matroska");
    mkv.extend(std::iter::repeat_n(0xFFu8, 50_000));
    let garbage = dir.path().join("broken.mkv");
    std::fs::write(&garbage, &mkv).unwrap();
    let (_scratch, result) = common::compress(&MKV, &garbage, &Config::new(), &NullSink);
    assert!(matches!(result, Err(CodecError::Corrupt(_))), "{result:?}");
}

#[test]
fn truncated_file_is_reported_as_corrupt() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let whole = dir.path().join("whole.mp4");
    common::make(&tools, &["-f", "lavfi", "-i", "testsrc2=size=320x240:rate=30:duration=2", "-c:v", "libx264"], &whole);
    let bytes = std::fs::read(&whole).unwrap();
    let cut = dir.path().join("cut.mp4");
    std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
    let (_scratch, result) = common::compress(&MP4, &cut, &Config::new(), &NullSink);
    assert!(matches!(result, Err(CodecError::Corrupt(_))), "{result:?}");
}

#[test]
fn cancellation_stops_the_encode() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = dir.path().join("long.mp4");
    common::make(
        &tools,
        &["-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30:duration=20", "-c:v", "libx264", "-preset", "ultrafast"],
        &src,
    );
    let sink = Recorder::cancelling_at(10);
    let started = std::time::Instant::now();
    let (scratch, result) = common::compress(&MP4, &src, &Config::new().set("codec", ParamValue::Enum(1)), &sink);
    assert_eq!(result.unwrap_err(), CodecError::Cancelled);
    assert!(started.elapsed().as_secs() < 60);
    let left: Vec<_> = std::fs::read_dir(scratch.path()).unwrap().flatten().map(|e| e.file_name()).collect();
    assert!(left.iter().all(|n| !n.to_string_lossy().starts_with("lighter-stage")), "{left:?}");
}

#[test]
fn sniffing_real_files() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let m4a = dir.path().join("song.m4a");
    common::make(&tools, &["-f", "lavfi", "-i", "sine=duration=1", "-c:a", "aac"], &m4a);
    let audio_mp4 = dir.path().join("voice.mp4");
    common::make(
        &tools,
        &["-f", "lavfi", "-i", "sine=duration=1", "-c:a", "aac", "-movflags", "+faststart"],
        &audio_mp4,
    );
    let video = rich_mp4(&tools, dir.path());
    let head = |p: &Path| {
        let b = std::fs::read(p).unwrap();
        b[..b.len().min(4096)].to_vec()
    };
    assert_eq!(MP4.sniff(&head(&m4a)), 0);
    assert_eq!(MP4.sniff(&head(&audio_mp4)), 0);
    assert!(MP4.sniff(&head(&video)) >= 200);
    assert_eq!(WEBM.sniff(&head(&video)), 0);
}

/// Single-pass encoders (SVT-AV1, GPU) cannot hit a size as tightly as two-pass x265; they must
/// stay under the 3% overshoot bound and use most of the budget.
#[test]
fn target_size_with_single_pass_encoders() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = dir.path().join("noisy.mp4");
    common::make(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=30:duration=8,noise=alls=24:allf=t",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=8:sample_rate=48000",
            "-c:v",
            "libx264",
            "-crf",
            "16",
            "-preset",
            "veryfast",
            "-c:a",
            "aac",
            "-b:a",
            "96k",
        ],
        &src,
    );
    let target: u64 = 600_000;
    let cases = [
        ("AV1 software", Config::new().set("codec", ParamValue::Enum(1))),
        ("H.265 hardware auto", Config::new().set("hardware", ParamValue::Enum(0))),
    ];
    for (name, config) in cases {
        let config = config.set("__target_bytes", ParamValue::ByteSize(Some(target)));
        let (_scratch, result) = common::compress(&MP4, &src, &config, &NullSink);
        let meta = result.unwrap();
        let written = std::fs::metadata(common::output_path(&meta)).unwrap().len();
        let error = (written as f64 - target as f64) / target as f64;
        eprintln!("{name}: {written} bytes ({:+.1}%) {:?}", error * 100.0, meta.notes);
        assert!(error <= 0.03, "{name}: {written} vs {target}");
        assert!(error >= -0.10, "{name}: {written} vs {target}");
    }
}

#[test]
fn interlaced_source_is_deinterlaced_and_cover_art_kept() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let cover = dir.path().join("cover.png");
    common::make(&tools, &["-f", "lavfi", "-i", "color=c=orange:size=200x200", "-frames:v", "1"], &cover);
    let src = dir.path().join("broadcast.mp4");
    common::make(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=720x576:rate=50:duration=2",
            "-i",
            s(&cover),
            "-map",
            "0",
            "-map",
            "1",
            "-filter:v:0",
            "tinterlace=mode=interleave_top,setfield=tff",
            "-c:v:0",
            "libx264",
            "-flags:v:0",
            "+ilme+ildct",
            "-top",
            "1",
            "-crf",
            "10",
            "-c:v:1",
            "png",
            "-disposition:v:1",
            "attached_pic",
        ],
        &src,
    );
    let before = common::probe(&tools, &src);
    assert_eq!(common::streams(&before, "video")[0]["field_order"], "tt");
    let (_scratch, result) = common::compress(&MP4, &src, &Config::new(), &NullSink);
    let meta = result.unwrap();
    assert!(meta.notes.iter().any(|n| n == "deinterlaced"), "{:?}", meta.notes);
    let after = common::probe(&tools, &common::output_path(&meta));
    let video = common::streams(&after, "video");
    assert_eq!(video.len(), 2, "picture and cover art");
    assert_eq!(video[0]["codec_name"], "hevc");
    assert_eq!(video[0]["r_frame_rate"], "25/1", "one frame per interlaced frame");
    assert_eq!(video[0]["field_order"], "progressive");
    assert_eq!(video[1]["codec_name"], "png");
    assert_eq!(video[1]["disposition"]["attached_pic"], 1);
}

#[test]
fn reported_dimensions_match_the_encoded_frames() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    // 4:4:4 allows odd sizes; 4:2:0 output drops the last row and column.
    let odd = dir.path().join("odd.mp4");
    common::make(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=321x241:rate=30:duration=2",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv444p",
            "-crf",
            "6",
        ],
        &odd,
    );
    // Smaller than any GPU encoder accepts: Auto encodes in software without a failed attempt.
    let tiny = dir.path().join("tiny.mp4");
    common::make(
        &tools,
        &["-f", "lavfi", "-i", "testsrc2=size=96x64:rate=30:duration=2", "-c:v", "libx264", "-crf", "6"],
        &tiny,
    );
    for (src, hardware, expected) in [(&odd, 1, (320, 240)), (&tiny, 0, (96, 64))] {
        let config = Config::new().set("hardware", ParamValue::Enum(hardware));
        let (_scratch, result) = common::compress(&MP4, src, &config, &NullSink);
        let meta = result.unwrap();
        let after = common::probe(&tools, &common::output_path(&meta));
        let video = common::streams(&after, "video");
        let encoded = (video[0]["width"].as_u64().unwrap() as u32, video[0]["height"].as_u64().unwrap() as u32);
        assert_eq!(encoded, expected);
        assert_eq!((meta.width, meta.height), (Some(expected.0), Some(expected.1)), "{:?}", meta.notes);
        assert!(meta.notes[0].contains("x265"), "{:?}", meta.notes);
        assert!(!meta.notes.iter().any(|n| n.contains("failed")), "{:?}", meta.notes);
    }
}

#[test]
fn preview_skips_a_dark_opening() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = dir.path().join("fade.mp4");
    common::make(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=black:size=320x240:rate=25:duration=5",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=25:duration=5",
            "-filter_complex",
            "[0:v][1:v]concat=n=2:v=1[v]",
            "-map",
            "[v]",
            "-c:v",
            "libx264",
            "-g",
            "25",
        ],
        &src,
    );
    let sink = Recorder::default();
    let (_scratch, result) = common::compress(&MP4, &src, &Config::new().preview(256), &sink);
    result.unwrap();
    assert_eq!(*sink.preview.lock().unwrap(), Some((256, 192, 256 * 192 * 4)));
    let luma = sink.preview_luma.lock().unwrap().unwrap();
    assert!(luma > 40.0, "preview is the dark opening (mean luma {luma:.1})");
}

#[test]
fn preview_follows_the_session_edge() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = dir.path().join("wide.mp4");
    common::make(&tools, &["-f", "lavfi", "-i", "testsrc2=size=640x360:rate=25:duration=1", "-c:v", "libx264"], &src);

    // Headless: no viewer, so no preview frame is decoded at all.
    let sink = Recorder::default();
    let (_scratch, result) = common::compress(&MP4, &src, &Config::new(), &sink);
    result.unwrap();
    assert_eq!(*sink.preview.lock().unwrap(), None);

    // A large tile gets a larger frame, never more than the source.
    let sink = Recorder::default();
    let (_scratch, result) = common::compress(&MP4, &src, &Config::new().preview(512), &sink);
    result.unwrap();
    assert_eq!(*sink.preview.lock().unwrap(), Some((512, 288, 512 * 288 * 4)));
    let sink = Recorder::default();
    let (_scratch, result) = common::compress(&MP4, &src, &Config::new().preview(2048), &sink);
    result.unwrap();
    assert_eq!(*sink.preview.lock().unwrap(), Some((640, 360, 640 * 360 * 4)));
}

#[test]
fn ten_bit_sdr_becomes_eight_bit_h264() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = dir.path().join("deep.mkv");
    common::make(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=30:duration=2",
            "-c:v",
            "libx265",
            "-pix_fmt",
            "yuv420p10le",
            "-crf",
            "6",
            "-x265-params",
            "log-level=error",
        ],
        &src,
    );
    let config = Config::new().set("codec", ParamValue::Enum(2));
    let (_scratch, result) = common::compress(&MKV, &src, &config, &NullSink);
    let meta = result.unwrap();
    let after = common::probe(&tools, &common::output_path(&meta));
    let video = common::streams(&after, "video");
    assert_eq!(video[0]["codec_name"], "h264");
    assert_eq!(video[0]["pix_fmt"], "yuv420p");
    assert!(meta.notes.iter().any(|n| n.contains("8-bit H.264")), "{:?}", meta.notes);
}

#[test]
fn audio_only_file_gets_a_target_audio_rate() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = dir.path().join("talk.mkv");
    common::make(
        &tools,
        &["-f", "lavfi", "-i", "sine=frequency=440:duration=20:sample_rate=48000", "-ac", "2", "-c:a", "pcm_s16le"],
        &src,
    );
    let target: u64 = 120_000;
    let config = Config::new().set("__target_bytes", ParamValue::ByteSize(Some(target)));
    let (_scratch, result) = common::compress(&MKV, &src, &config, &NullSink);
    let meta = result.unwrap();
    let written = std::fs::metadata(common::output_path(&meta)).unwrap().len();
    // 128 kbps, the rate without a target, would write 320 kB.
    assert!(written < 160_000, "{written} bytes {:?}", meta.notes);
    if written > target {
        assert!(meta.notes.iter().any(|n| n.starts_with("target not reachable")), "{:?}", meta.notes);
    }
    assert!(meta.notes.iter().any(|n| n.contains("Opus")), "{:?}", meta.notes);
}
