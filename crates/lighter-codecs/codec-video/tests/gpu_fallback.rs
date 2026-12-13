//! HARDWARE=Auto on this machine's real GPU (or software where it has none): a corrupt input is
//! reported once, without a second encode in software, and leaves the GPU encoder in use for the
//! next file. Its own test binary, so the recorded tool runs are this test's alone. Skips without
//! LIGHTER_TOOLS_DIR.

mod common;

use std::path::Path;

use codec_video::MP4;
use common::{Config, Gpu};
use lighter_plugin_sdk::{CodecError, NullSink, OutputMeta, ParamValue};

fn compress(src: &Path) -> (tempfile::TempDir, Result<OutputMeta, CodecError>) {
    common::compress(&MP4, src, &Config::new().set("hardware", ParamValue::Enum(0)), &NullSink)
}

/// "H.265 · NVENC · quality 24" → "NVENC".
fn encoder_label(meta: &OutputMeta) -> String {
    meta.notes[0].split(" · ").nth(1).unwrap_or_default().to_owned()
}

#[test]
fn corrupt_input_fails_once_and_keeps_the_encoder() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let good = dir.path().join("good.mp4");
    common::make(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=30:duration=3",
            "-c:v",
            "libx264",
            "-crf",
            "8",
            "-movflags",
            "+faststart",
        ],
        &good,
    );
    // The index up front stays readable; every frame after the first ones is noise.
    let mut bytes = std::fs::read(&good).unwrap();
    let mdat = bytes.windows(4).position(|w| w == b"mdat").unwrap() + 4;
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    for b in &mut bytes[mdat + 2000..] {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x as u8;
    }
    let corrupt = dir.path().join("corrupt.mp4");
    std::fs::write(&corrupt, &bytes).unwrap();

    let (_scratch, first) = compress(&good);
    let first = first.unwrap();
    let encoder = encoder_label(&first);
    eprintln!("this machine encodes H.265 with {encoder}: {:?}", first.notes);

    common::clear_invocations();
    let (_scratch, result) = compress(&corrupt);
    assert!(matches!(result, Err(CodecError::Corrupt(_))), "{result:?}");
    let encodes: Vec<String> = common::video_encoders();
    assert_eq!(encodes.len(), 1, "one encode, no software retry: {:?}", common::invocations());

    let (_scratch, again) = compress(&good);
    let again = again.unwrap();
    assert_eq!(encoder_label(&again), encoder, "{:?}", again.notes);
    assert!(!again.notes.iter().any(|n| n.contains("failed")), "{:?}", again.notes);
}
