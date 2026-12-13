//! `__threads`: every ffmpeg run that decodes, filters or encodes stays inside the job's budget.
//! Its own binary, so the recorded tool runs are this test's alone. Skips without
//! LIGHTER_TOOLS_DIR.

mod common;

use codec_video::MP4;
use common::{Config, Gpu};
use lighter_plugin_sdk::{NullSink, ParamValue};

#[test]
fn ffmpeg_runs_inside_the_thread_budget() {
    let Some(tools) = common::setup(Gpu::Real) else { return };
    let dir = common::fixtures();
    let src = dir.path().join("budget.mp4");
    // High quality, so every encoder has room to make it smaller.
    common::make(
        &tools,
        &["-f", "lavfi", "-i", "testsrc2=size=320x240:rate=25:duration=1", "-c:v", "libx264", "-crf", "8"],
        &src,
    );
    // H.265 (x265 pools), AV1 (SVT-AV1 lp level) and H.264 (x264 threads).
    for (family, budget, encoder) in [
        (0, 1, "pools=1"),
        (1, 1, "lp=1"),
        (2, 1, "-threads:0 1"),
        (0, 3, "pools=3"),
        (1, 3, "lp=2"),
        (2, 3, "-threads:0 3"),
    ] {
        common::clear_invocations();
        let config = Config::new()
            .set("codec", ParamValue::Enum(family))
            .set("__threads", ParamValue::Number(f64::from(budget)))
            .preview(256);
        let (_scratch, result) = common::compress(&MP4, &src, &config, &NullSink);
        result.unwrap();
        let runs = common::invocations();
        let ffmpeg: Vec<&Vec<String>> = runs.iter().filter(|(tool, _)| tool == "ffmpeg").map(|(_, a)| a).collect();
        let encodes: Vec<&&Vec<String>> =
            ffmpeg.iter().filter(|a| a.windows(2).any(|w| w[0] == "-c:0" && w[1] != "copy")).collect();
        assert!(!encodes.is_empty(), "{runs:?}");
        assert!(ffmpeg.iter().any(|a| a.iter().any(|x| x == "-frames:v")), "the preview decode ran: {runs:?}");
        for args in &ffmpeg {
            // A stream-copy remux decodes nothing.
            if args.windows(2).any(|w| w == ["-c", "copy"]) {
                continue;
            }
            let value = |name: &str| {
                args.windows(2).find(|w| w[0] == name).and_then(|w| w[1].parse::<u32>().ok()).unwrap_or(u32::MAX)
            };
            assert!(value("-threads") <= budget, "{args:?}");
            assert!(value("-filter_threads") <= budget, "{args:?}");
        }
        for args in encodes {
            assert!(args.join(" ").contains(encoder), "{encoder}: {args:?}");
        }
    }
}
