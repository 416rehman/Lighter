//! A machine where every GPU encoder fails its self-test: HARDWARE=Auto must fall back to
//! software without ever starting a real encode on the GPU. Its own test binary because the host
//! and the detection cache are per process.

mod common;

use codec_video::MP4;
use common::{Config, Gpu};
use lighter_plugin_sdk::{NullSink, ParamValue};

#[test]
fn auto_falls_back_to_software_without_a_working_gpu() {
    let Some(tools) = common::setup(Gpu::Broken) else { return };
    let dir = common::fixtures();
    let src = dir.path().join("in.mp4");
    common::make(
        &tools,
        &["-f", "lavfi", "-i", "testsrc2=size=320x240:rate=30:duration=2", "-c:v", "libx264", "-crf", "6"],
        &src,
    );
    for ten_bit in [false, true] {
        let input = if ten_bit {
            let p = dir.path().join("in10.mp4");
            common::make(
                &tools,
                &["-i", src.to_str().unwrap(), "-c:v", "libx264", "-pix_fmt", "yuv420p10le", "-crf", "6"],
                &p,
            );
            p
        } else {
            src.clone()
        };
        common::clear_invocations();
        let config = Config::new().set("hardware", ParamValue::Enum(0));
        let (_scratch, result) = common::compress(&MP4, &input, &config, &NullSink);
        let meta = result.unwrap();
        assert!(meta.notes[0].contains("x265"), "{:?}", meta.notes);
        assert!(!meta.notes.iter().any(|n| n.contains("failed")), "{:?}", meta.notes);
        let after = common::probe(&tools, &common::output_path(&meta));
        let video = common::streams(&after, "video");
        assert_eq!(video[0]["codec_name"], "hevc");
        assert_eq!(video[0]["pix_fmt"], if ten_bit { "yuv420p10le" } else { "yuv420p" });

        // Self-tests may run (on synthetic clips); the file itself only ever meets x265.
        let file_encodes: Vec<String> = common::invocations()
            .into_iter()
            .filter(|(tool, args)| tool == "ffmpeg" && !args.iter().any(|a| a == "lavfi"))
            .filter_map(|(_, args)| args.windows(2).find(|w| w[0] == "-c:0" && w[1] != "copy").map(|w| w[1].clone()))
            .collect();
        assert_eq!(file_encodes, ["libx265"], "{:?}", common::invocations());
    }
}
