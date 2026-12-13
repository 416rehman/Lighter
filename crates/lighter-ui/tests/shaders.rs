//! Parses and validates every WGSL shader with naga, so shader errors fail `cargo test` with a
//! readable message instead of surfacing as an invalid pipeline at runtime.

use naga::valid::{Capabilities, ValidationFlags, Validator};

fn validate(name: &str, shader: &str) {
    // Both pipelines in render.rs prepend the per-file activity functions.
    let combined = [include_str!("../src/shaders/activity.wgsl"), shader].join("\n");
    let source = combined.as_str();
    let module = match naga::front::wgsl::parse_str(source) {
        Ok(m) => m,
        Err(e) => panic!("{name}: {}", e.emit_to_string(source)),
    };
    let mut validator = Validator::new(ValidationFlags::all(), Capabilities::empty());
    if let Err(e) = validator.validate(&module) {
        panic!("{name}: {}", e.emit_to_string(source));
    }
}

#[test]
fn prim_shader_is_valid() {
    validate("prim.wgsl", include_str!("../src/shaders/prim.wgsl"));
}

#[test]
fn mosaic_shader_is_valid() {
    validate("mosaic.wgsl", include_str!("../src/shaders/mosaic.wgsl"));
}
