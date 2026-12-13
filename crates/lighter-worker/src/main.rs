//! Sandboxed worker hosting Lighter's C/C++ engines.
//!
//! Started by `lighter_core::sandbox::WorkerPool`; it locks itself down and then serves
//! compression jobs over its standard input and output.

use std::io::{self, Write};
use std::process::ExitCode;

use lighter_plugin_sdk::SandboxHost;
use lighter_registry::Registry;

fn main() -> ExitCode {
    // Referencing each codec crate keeps its `inventory` registrations in the binary.
    codec_images::link();
    codec_video::link();
    codec_docs::link();
    codec_audio::link();
    codec_misc::link();
    // Cargo unifies features across one build, so building this crate together with
    // lighter-worker-gpl (`cargo build --workspace`) links the GPL engines in here as well.
    let registry = Registry::builtin();
    let gpl = registry
        .codecs()
        .iter()
        .find(|codec| codec.plugin.sandbox_host() == SandboxHost::WorkerGpl && codec.plugin.engine_available());
    if let Some(codec) = gpl {
        let _ = writeln!(
            io::stderr(),
            "lighter-worker was built with the GPL {} engine, which may only ship in lighter-worker-gpl; build it \
             on its own with `cargo build -p lighter-worker`",
            codec.plugin.display_name()
        );
        return ExitCode::FAILURE;
    }
    drop(registry);
    lighter_core::sandbox::worker_main()
}
