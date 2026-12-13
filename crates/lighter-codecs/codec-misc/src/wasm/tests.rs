use std::borrow::Cow;

use lighter_plugin_sdk::{NullSink, OutputData, ParamValue};
use wasm_encoder::{
    CodeSection, Component, CustomSection, EntityType, ExportKind, ExportSection, Function, FunctionSection,
    ImportSection, Instruction, Module, ModuleSection, NameMap, NameSection, TypeSection, ValType,
};

use super::*;
use crate::common::testing::cancelled_sink;

fn custom(name: &str, data: &[u8]) -> CustomSection<'static> {
    CustomSection { name: Cow::Owned(name.to_owned()), data: Cow::Owned(data.to_vec()) }
}

/// `add` exported, an unused helper, an import, and the custom sections toolchains emit.
fn module(extra_custom: &[(&str, &[u8])]) -> Vec<u8> {
    let mut module = Module::new();
    let mut types = TypeSection::new();
    types.ty().function([ValType::I32, ValType::I32], [ValType::I32]);
    types.ty().function([ValType::I32], []);
    module.section(&types);
    let mut imports = ImportSection::new();
    imports.import("env", "log", EntityType::Function(1));
    module.section(&imports);
    let mut functions = FunctionSection::new();
    functions.function(0).function(0);
    module.section(&functions);
    let mut exports = ExportSection::new();
    exports.export("add", ExportKind::Func, 1);
    module.section(&exports);
    let mut code = CodeSection::new();
    let mut add = Function::new([(2, ValType::I32)]);
    for instruction in [
        Instruction::LocalGet(0),
        Instruction::LocalSet(2),
        Instruction::LocalGet(1),
        Instruction::LocalSet(3),
        Instruction::LocalGet(2),
        Instruction::LocalGet(3),
        Instruction::I32Add,
        Instruction::LocalTee(2),
        Instruction::Call(0),
        Instruction::LocalGet(2),
        Instruction::End,
    ] {
        add.instruction(&instruction);
    }
    code.function(&add);
    let mut unused = Function::new([]);
    for instruction in [Instruction::LocalGet(0), Instruction::LocalGet(1), Instruction::I32Mul, Instruction::End] {
        unused.instruction(&instruction);
    }
    code.function(&unused);
    module.section(&code);

    let mut names = NameSection::new();
    let mut functions = NameMap::new();
    functions.append(0, "log");
    functions.append(1, "add_numbers_with_a_long_debug_name");
    functions.append(2, "unused_helper_with_a_long_debug_name");
    names.functions(&functions);
    module.section(&names);
    module.section(&custom("producers", b"\x01\x0clanguage\x01\x04Rust\x061.94.0"));
    module.section(&custom("target_features", b"\x01\x2b\x0fmutable-globals"));
    for (name, data) in extra_custom {
        module.section(&custom(name, data));
    }
    module.finish()
}

pub(crate) fn debug_heavy() -> Vec<u8> {
    module(&[
        ("sourceMappingURL", b"\x0emain.wasm.map"),
        (".debug_info", &[7u8; 400]),
        (".debug_line", &[3u8; 200]),
        ("component-type:world", b"\x00\x61\x73\x6d"),
        ("lighter-runtime-hints", b"keep me"),
    ])
}

fn config(intensity: u16, keep_metadata: bool) -> ResolvedConfig {
    ResolvedConfig::new()
        .with("intensity", ParamValue::Enum(intensity))
        .with("metadata", ParamValue::Enum(u16::from(keep_metadata)))
}

fn run(data: Vec<u8>, config: &ResolvedConfig) -> Result<(Vec<u8>, OutputMeta), CodecError> {
    let dir = tempfile::tempdir().unwrap();
    let input = InputSource::from_bytes("app.wasm", data, dir.path());
    let out = WasmCodec.compress(&input, config, &NullSink)?;
    let bytes = match &out.data {
        OutputData::Bytes(b) => b.clone(),
        OutputData::File(p) => std::fs::read(p).unwrap(),
    };
    Ok((bytes, out))
}

fn custom_names(binary: &[u8]) -> Vec<String> {
    sections::sections(binary).unwrap().iter().filter_map(|s| s.name.map(str::to_owned)).collect()
}

#[test]
fn sniffing() {
    let codec = WasmCodec;
    assert_eq!(codec.sniff(&module(&[])), 230);
    assert_eq!(codec.sniff(b"\0asm\x0d\0\x01\0"), 200);
    assert_eq!(codec.sniff(b"\0asm\x02\0\0\0"), 0);
    assert_eq!(codec.sniff(b"\x7fELF"), 0);
    assert_eq!(codec.sandbox_host(), SandboxHost::Worker);
}

#[test]
fn lossless_strip_removes_only_debug_sections() {
    let original = debug_heavy();
    let (bytes, meta) = run(original.clone(), &config(0, false)).unwrap();
    assert!(bytes.len() < original.len());
    assert_eq!(custom_names(&bytes), ["target_features", "component-type:world", "lighter-runtime-hints"]);
    let note = meta.notes.join(" ");
    for removed in ["name", "producers", "sourceMappingURL", ".debug_info", ".debug_line"] {
        assert!(note.contains(removed), "{note}");
    }
    assert!(validates(&bytes, WasmFeatures::all()));
    assert_eq!(interface(&bytes), interface(&original));

    let same = run(original, &config(0, true)).unwrap_err();
    assert!(matches!(same, CodecError::AlreadyOptimal(ref m) if m.contains("already optimal")), "{same:?}");
}

#[test]
fn object_files_are_left_for_the_linker() {
    let object = module(&[("linking", b"\x02"), ("reloc.CODE", b"\x03\x00")]);
    let kept = run(object, &config(2, false)).unwrap_err();
    assert!(matches!(kept, CodecError::AlreadyOptimal(ref m) if m.contains("object file")), "{kept:?}");
}

#[test]
fn components_are_stripped_recursively() {
    let inner = Module::new();
    let mut inner = inner;
    let mut names = NameSection::new();
    names.module("inner_module_with_a_name");
    inner.section(&names);
    inner.section(&custom("producers", b"\x00"));
    let mut component = Component::new();
    component.section(&ModuleSection(&inner));
    component.section(&custom("producers", b"\x00"));
    component.section(&custom("component-type:keep", b"\x01\x02"));
    let original = component.finish();
    assert!(validates(&original, WasmFeatures::all()));

    let (bytes, meta) = run(original.clone(), &config(0, false)).unwrap();
    assert!(bytes.len() < original.len());
    assert_eq!(custom_names(&bytes), ["component-type:keep"]);
    assert!(validates(&bytes, WasmFeatures::all()));
    let nested = sections::sections(&bytes).unwrap()[0].payload;
    assert_eq!(custom_names(nested), Vec::<String>::new());
    assert!(meta.notes.join(" ").contains("name"));
}

#[test]
fn proposal_detection() {
    assert_eq!(used_proposals(&module(&[])), Some(0));
    assert_eq!(declared_proposals(&module(&[])), 1 << 1);

    let mut simd = Module::new();
    let mut types = TypeSection::new();
    types.ty().function([], [ValType::I32, ValType::V128]);
    simd.section(&types);
    let mut functions = FunctionSection::new();
    functions.function(0);
    simd.section(&functions);
    let mut code = CodeSection::new();
    let mut f = Function::new([]);
    for instruction in [Instruction::I32Const(1), Instruction::V128Const(7), Instruction::End] {
        f.instruction(&instruction);
    }
    code.function(&f);
    simd.section(&code);
    let simd = simd.finish();
    let used = used_proposals(&simd).unwrap();
    assert_eq!(used, 1 << 3 | 1 << 9, "SIMD and multi-value");
    assert!(validates(&simd, allowed(used)));
    assert!(!validates(&simd, allowed(1 << 3)), "multi-value is required");

    let mut broken = module(&[]);
    let at = broken.len() - 40;
    broken.truncate(at);
    assert_eq!(used_proposals(&broken), None);
}

/// `functions` exported functions whose single expression nests `depth` levels in one of the
/// shapes compilers emit.
fn nested(shape: &str, depth: u32, functions: u32) -> Vec<u8> {
    let mut module = Module::new();
    let mut types = TypeSection::new();
    types.ty().function([ValType::I32], [ValType::I32]);
    module.section(&types);
    let mut section = FunctionSection::new();
    let mut exports = ExportSection::new();
    for index in 0..functions {
        section.function(0);
        exports.export(&format!("f{index}"), ExportKind::Func, index);
    }
    module.section(&section);
    module.section(&exports);
    let mut code = CodeSection::new();
    let mut body = Function::new([]);
    let empty = wasm_encoder::BlockType::Empty;
    match shape {
        // ((x + x) + x) + ...
        "chain" => {
            body.instruction(&Instruction::LocalGet(0));
            for _ in 0..depth {
                body.instruction(&Instruction::LocalGet(0)).instruction(&Instruction::I32Add);
            }
        }
        // x + (x + (x + ...))
        "right" => {
            for _ in 0..depth {
                body.instruction(&Instruction::LocalGet(0));
            }
            for _ in 1..depth {
                body.instruction(&Instruction::I32Add);
            }
        }
        // A lowered switch: blocks nested in first position.
        "blocks" => {
            for _ in 0..depth {
                body.instruction(&Instruction::Block(empty));
            }
            for _ in 0..depth {
                body.instruction(&Instruction::LocalGet(0)).instruction(&Instruction::BrIf(0));
                body.instruction(&Instruction::End);
            }
            body.instruction(&Instruction::LocalGet(0));
        }
        _ => {
            for _ in 0..depth {
                body.instruction(&Instruction::LocalGet(0)).instruction(&Instruction::If(empty));
            }
            for _ in 0..depth {
                body.instruction(&Instruction::End);
            }
            body.instruction(&Instruction::LocalGet(0));
        }
    }
    body.instruction(&Instruction::End);
    for _ in 0..functions {
        code.function(&body);
    }
    module.section(&code);
    module.finish()
}

#[test]
fn nesting_is_measured_as_binaryen_builds_trees() {
    for shape in ["chain", "right", "blocks", "ifs"] {
        let binary = nested(shape, 300, 1);
        assert!(validates(&binary, WasmFeatures::all()), "{shape}");
        let (depth, work) = nesting(&binary).unwrap();
        assert!((300..=304).contains(&depth), "{shape}: {depth}");
        assert_eq!(work, u64::from(depth).pow(2));
    }
    assert!(nesting(&module(&[])).unwrap().0 < 8);
    assert!(nesting_within_limits(&debug_heavy()));
    assert!(nesting_within_limits(&nested("chain", 3000, 1)));
    assert!(!nesting_within_limits(&nested("chain", 5000, 1)));
    assert!(!nesting_within_limits(&nested("blocks", 5000, 1)));
    assert!(nesting_within_limits(&nested("right", 1000, 150)));
    assert!(!nesting_within_limits(&nested("right", 1000, 250)), "many deep functions add up");
    assert_eq!(nesting(b"\0asm\x01\0\0\0\x01\x7f"), None);
}

#[test]
fn corrupt_inputs() {
    for data in [b"\0asm\x01\0\0\0\x01\x7f".to_vec(), b"not wasm".to_vec(), b"\0asm\x05\0\0\0".to_vec()] {
        assert!(matches!(run(data, &config(0, false)), Err(CodecError::Corrupt(_))));
    }
}

#[test]
fn cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let input = InputSource::from_bytes("app.wasm", debug_heavy(), dir.path());
    let err = WasmCodec.compress(&input, &config(0, false), &cancelled_sink()).unwrap_err();
    assert_eq!(err, CodecError::Cancelled);
}

#[cfg(not(feature = "engine-native"))]
#[test]
fn code_optimization_needs_the_worker_build() {
    let err = run(debug_heavy(), &ResolvedConfig::new()).unwrap_err();
    assert!(matches!(&err, CodecError::EngineUnavailable(m) if m.contains("lighter-worker")), "{err:?}");
}

#[cfg(feature = "engine-native")]
#[test]
fn wasm_opt_shrinks_code_and_keeps_the_interface() {
    let original = debug_heavy();
    let (stripped, _) = run(original.clone(), &config(0, false)).unwrap();
    for intensity in [1, 2] {
        let (bytes, meta) = run(original.clone(), &config(intensity, false)).unwrap();
        assert!(bytes.len() < stripped.len(), "intensity {intensity}: {} vs {}", bytes.len(), stripped.len());
        assert!(meta.notes.join(" ").contains("wasm-opt"), "{:?}", meta.notes);
        assert!(validates(&bytes, allowed(1 << 1)));
        let before = interface(&original).unwrap();
        assert!(compatible(&before, &interface(&bytes).unwrap()));
    }
    let kept = run(original.clone(), &config(2, true)).unwrap_err();
    assert!(matches!(kept, CodecError::AlreadyOptimal(ref m) if m.contains("DWARF")), "stale DWARF: {kept:?}");

    let (named, _) = run(module(&[]), &config(1, true)).unwrap();
    assert!(custom_names(&named).iter().any(|n| n == "name"), "Keep keeps the name section");

    let deep = nested("chain", 5000, 1);
    let kept = run(deep, &config(1, false)).unwrap_err();
    assert!(matches!(kept, CodecError::AlreadyOptimal(ref m) if m.contains("nests deeper")), "{kept:?}");
}
