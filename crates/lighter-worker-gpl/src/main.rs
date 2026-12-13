//! Sandboxed worker hosting Lighter's GPL engines. It is a
//! separate executable so that the GPL applies to this program alone; the rest of Lighter stays
//! MIT/Apache-2.0 and only talks to it over pipes.

use std::process::ExitCode;

fn main() -> ExitCode {
    // Referencing each codec crate keeps its `inventory` registrations in the binary.
    codec_images::link();
    codec_video::link();
    codec_docs::link();
    codec_audio::link();
    codec_misc::link();
    lighter_core::sandbox::worker_main()
}
