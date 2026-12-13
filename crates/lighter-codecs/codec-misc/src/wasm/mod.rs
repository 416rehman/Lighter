//! WebAssembly: debug-section stripping in pure Rust, and Binaryen's wasm-opt pipeline (`-Os`
//! Balanced, `-Oz` Aggressive) in the sandboxed worker.
//!
//! Binaryen gets exactly the proposals the module already uses or declares, so it cannot
//! introduce instructions the original's runtime might lack; its output must validate under the
//! same proposals and keep every export.

#[cfg(feature = "engine-native")]
mod binaryen;
mod sections;

use lighter_plugin_sdk::common::{Intensity, MetadataMode};
use lighter_plugin_sdk::{
    CodecError, CodecPlugin, InputSource, OutputMeta, ParamDef, ProgressSink, ResolvedConfig, SandboxHost,
};
use wasmparser::{
    FuncValidator, FuncValidatorAllocations, FunctionBody, Operator, Parser, Payload, ValidPayload, Validator,
    ValidatorResources, WasmFeatures,
};

use crate::common::{already_optimal, check_cancelled, corrupt, read_input};
use sections::Kind;

const MAX_WASM: u64 = 256 << 20;
/// Binaryen recurses along expression nesting on its own pool threads and spends time quadratic
/// in it: around 25,000 levels overflow a thread's stack and 10,000 take seconds. Deeper code is
/// left to the runtime rather than crash the worker.
const MAX_NESTING: u32 = 4096;
/// Functions nesting less than this cost Binaryen linear time.
const DEEP_NESTING: u32 = 256;
/// Budget for the sum of squared depths of deeply nested functions (some 20 s of Binaryen).
const MAX_NESTING_WORK: u64 = 200_000_000;

#[derive(Debug, Default)]
pub struct WasmCodec;

impl CodecPlugin for WasmCodec {
    fn id(&self) -> &'static str {
        "wasm"
    }

    fn group_id(&self) -> &'static str {
        lighter_plugin_sdk::groups::MISC
    }

    fn display_name(&self) -> &'static str {
        "WASM"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["wasm"]
    }

    fn sniff(&self, header: &[u8]) -> u8 {
        match sections::kind(header) {
            Some(Kind::Module) => 230,
            Some(Kind::Component) => 200,
            None => 0,
        }
    }

    fn config_schema(&self) -> &'static [ParamDef] {
        &[]
    }

    fn sandbox_host(&self) -> SandboxHost {
        SandboxHost::Worker
    }

    fn engine_available(&self) -> bool {
        cfg!(feature = "engine-native")
    }

    fn compress(
        &self,
        input: &InputSource,
        config: &ResolvedConfig,
        sink: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError> {
        compress(input, config, sink)
    }
}

/// A proposal as Binaryen (`FeatureSet` bits) and wasmparser see it. `dependents` are proposals
/// that cannot be enabled without this one and are switched off with it when probing.
struct Proposal {
    binaryen: u32,
    flags: WasmFeatures,
    dependents: WasmFeatures,
    names: &'static [&'static str],
}

const fn proposal(
    binaryen: u32,
    flags: WasmFeatures,
    dependents: WasmFeatures,
    names: &'static [&'static str],
) -> Proposal {
    Proposal { binaryen, flags, dependents, names }
}

const NONE: WasmFeatures = WasmFeatures::empty();

const PROPOSALS: &[Proposal] = &[
    proposal(
        1 << 0,
        WasmFeatures::THREADS,
        WasmFeatures::SHARED_EVERYTHING_THREADS.union(WasmFeatures::ACQUIRE_RELEASE_ATOMICS),
        &["atomics"],
    ),
    proposal(1 << 1, WasmFeatures::MUTABLE_GLOBAL, NONE, &["mutable-globals"]),
    proposal(1 << 2, WasmFeatures::SATURATING_FLOAT_TO_INT, NONE, &["nontrapping-fptoint"]),
    proposal(1 << 3, WasmFeatures::SIMD, WasmFeatures::RELAXED_SIMD, &["simd128"]),
    proposal(1 << 4 | 1 << 19, WasmFeatures::BULK_MEMORY, NONE, &["bulk-memory", "bulk-memory-opt"]),
    proposal(1 << 5, WasmFeatures::SIGN_EXTENSION, NONE, &["sign-ext"]),
    proposal(
        1 << 6,
        WasmFeatures::EXCEPTIONS.union(WasmFeatures::LEGACY_EXCEPTIONS),
        WasmFeatures::STACK_SWITCHING,
        &["exception-handling"],
    ),
    proposal(1 << 7, WasmFeatures::TAIL_CALL, NONE, &["tail-call"]),
    proposal(
        1 << 8 | 1 << 20,
        WasmFeatures::REFERENCE_TYPES,
        WasmFeatures::FUNCTION_REFERENCES
            .union(WasmFeatures::GC)
            .union(WasmFeatures::STACK_SWITCHING)
            .union(WasmFeatures::CUSTOM_DESCRIPTORS),
        &["reference-types", "call-indirect-overlong"],
    ),
    proposal(1 << 9, WasmFeatures::MULTI_VALUE, NONE, &["multivalue"]),
    proposal(
        1 << 10,
        WasmFeatures::GC.union(WasmFeatures::FUNCTION_REFERENCES),
        WasmFeatures::STACK_SWITCHING.union(WasmFeatures::CUSTOM_DESCRIPTORS),
        &["gc"],
    ),
    proposal(1 << 11, WasmFeatures::MEMORY64, NONE, &["memory64"]),
    proposal(1 << 12, WasmFeatures::RELAXED_SIMD, NONE, &["relaxed-simd"]),
    proposal(1 << 13, WasmFeatures::EXTENDED_CONST, NONE, &["extended-const"]),
    proposal(1 << 15, WasmFeatures::MULTI_MEMORY, NONE, &["multimemory"]),
    proposal(1 << 16, WasmFeatures::STACK_SWITCHING, NONE, &["stack-switching"]),
    proposal(1 << 17, WasmFeatures::SHARED_EVERYTHING_THREADS, NONE, &["shared-everything"]),
    proposal(1 << 21, WasmFeatures::CUSTOM_DESCRIPTORS, NONE, &["custom-descriptors"]),
    proposal(1 << 22, WasmFeatures::ACQUIRE_RELEASE_ATOMICS, NONE, &["acquire-release-atomics"]),
    proposal(1 << 23, WasmFeatures::CUSTOM_PAGE_SIZES, NONE, &["custom-page-sizes"]),
    proposal(1 << 24, WasmFeatures::MULTIBYTE_ARRAY_ACCESS, NONE, &["multibyte"]),
    proposal(1 << 25, WasmFeatures::WIDE_ARITHMETIC, NONE, &["wide-arithmetic"]),
    proposal(1 << 26, WasmFeatures::COMPACT_IMPORTS, NONE, &["compact-imports"]),
];

fn validates(binary: &[u8], features: WasmFeatures) -> bool {
    Validator::new_with_features(features).validate_all(binary).is_ok()
}

fn without(p: &Proposal) -> WasmFeatures {
    WasmFeatures::all().difference(p.flags.union(p.dependents))
}

/// Binaryen bits of the proposals the module cannot validate without, or `None` when it does
/// not validate at all.
fn used_proposals(binary: &[u8]) -> Option<u32> {
    if !validates(binary, WasmFeatures::all()) {
        return None;
    }
    let baseline = PROPOSALS.iter().fold(WasmFeatures::all(), |all, p| all.intersection(without(p)));
    if validates(binary, baseline) {
        return Some(0);
    }
    Some(PROPOSALS.iter().filter(|p| !validates(binary, without(p))).fold(0, |bits, p| bits | p.binaryen))
}

fn declared_proposals(binary: &[u8]) -> u32 {
    let names = sections::declared_features(binary);
    PROPOSALS
        .iter()
        .filter(|p| p.names.iter().any(|n| names.iter().any(|d| d == n)))
        .fold(0, |bits, p| bits | p.binaryen)
}

/// What an optimized module may use: only the proposals Binaryen was given.
fn allowed(enabled: u32) -> WasmFeatures {
    PROPOSALS
        .iter()
        .filter(|p| p.binaryen & enabled == 0)
        .fold(WasmFeatures::all(), |all, p| all.intersection(without(p)))
}

#[derive(Debug, PartialEq, Eq)]
struct Interface {
    imports: Vec<(String, String)>,
    exports: Vec<(String, u8)>,
}

fn interface(binary: &[u8]) -> Option<Interface> {
    let mut imports = Vec::new();
    let mut exports = Vec::new();
    for payload in Parser::new(0).parse_all(binary) {
        match payload.ok()? {
            Payload::ImportSection(reader) => {
                for import in reader.into_imports() {
                    let import = import.ok()?;
                    imports.push((import.module.to_owned(), import.name.to_owned()));
                }
            }
            Payload::ExportSection(reader) => {
                for export in reader {
                    let export = export.ok()?;
                    exports.push((export.name.to_owned(), export.kind as u8));
                }
            }
            _ => {}
        }
    }
    imports.sort();
    exports.sort();
    Some(Interface { imports, exports })
}

/// Same exports, and no import the original did not have (Binaryen drops unused ones).
fn compatible(original: &Interface, optimized: &Interface) -> bool {
    original.exports == optimized.exports && optimized.imports.iter().all(|i| original.imports.contains(i))
}

#[cfg(feature = "engine-native")]
fn run_binaryen(binary: &[u8], features: u32, shrink_level: i32, debug_info: bool) -> Result<Vec<u8>, String> {
    binaryen::optimize(binary, features, shrink_level, debug_info)
}

#[cfg(not(feature = "engine-native"))]
fn run_binaryen(_: &[u8], _: u32, _: i32, _: bool) -> Result<Vec<u8>, String> {
    Err("Binaryen is built only into lighter-worker".into())
}

/// Depth of the deepest expression tree Binaryen would build from this function body: every
/// operand carries the depth of the expression that produced it, every open block the depth of
/// its deepest child. `None` when the body does not validate.
fn function_nesting(func: &mut FuncValidator<ValidatorResources>, body: &FunctionBody<'_>) -> Option<u32> {
    let mut locals = body.get_locals_reader().ok()?;
    for _ in 0..locals.get_count() {
        let offset = locals.original_position();
        let (count, ty) = locals.read().ok()?;
        func.define_locals(offset, count, ty).ok()?;
    }
    let mut operands: Vec<u32> = Vec::new();
    // (first operand of the block, deepest expression inside it)
    let mut blocks: Vec<(usize, u32)> = vec![(0, 0)];
    let mut deepest = 0;
    let mut ops = body.get_operators_reader().ok()?;
    while !ops.eof() {
        let offset = ops.original_position();
        let op = ops.read().ok()?;
        // Arity depends on the control stack before the operator; unknown arity counts as
        // consuming everything in the block, which can only overestimate.
        let (pops, pushes) = op.operator_arity(&*func).unwrap_or((u32::MAX, 1));
        let base = blocks.last().map_or(0, |b| b.0);
        let keep = operands.len().saturating_sub(pops as usize).max(base);
        let mut depth = operands.drain(keep..).max().unwrap_or(0) + 1;
        match op {
            Operator::Block { .. }
            | Operator::Loop { .. }
            | Operator::If { .. }
            | Operator::Try { .. }
            | Operator::TryTable { .. } => blocks.push((operands.len(), depth)),
            Operator::End | Operator::Delegate { .. } => {
                let (start, inner) = blocks.pop()?;
                operands.truncate(start);
                depth = depth.max(inner + 1);
            }
            _ => {}
        }
        if let Some(block) = blocks.last_mut() {
            block.1 = block.1.max(depth);
        }
        operands.extend(std::iter::repeat_n(depth, pushes.min(1024) as usize));
        deepest = deepest.max(depth);
        if deepest > MAX_NESTING {
            return Some(deepest);
        }
        func.op(offset, &op).ok()?;
    }
    Some(deepest)
}

/// Deepest expression nesting of any function and the summed squared depths of the deeply
/// nested ones; scanning stops as soon as either exceeds its limit. `None` when the module does
/// not validate.
fn nesting(binary: &[u8]) -> Option<(u32, u64)> {
    let mut validator = Validator::new_with_features(WasmFeatures::all());
    let mut allocations = FuncValidatorAllocations::default();
    let (mut deepest, mut work) = (0u32, 0u64);
    for payload in Parser::new(0).parse_all(binary) {
        if let ValidPayload::Func(func, body) = validator.payload(&payload.ok()?).ok()? {
            let mut func = func.into_validator(std::mem::take(&mut allocations));
            let depth = function_nesting(&mut func, &body)?;
            deepest = deepest.max(depth);
            if depth > DEEP_NESTING {
                work += u64::from(depth).pow(2);
            }
            if deepest > MAX_NESTING || work > MAX_NESTING_WORK {
                break;
            }
            allocations = func.into_allocations();
        }
    }
    Some((deepest, work))
}

/// Whether Binaryen can take the module without overflowing its threads' stacks or spending
/// minutes on pathological nesting.
fn nesting_within_limits(binary: &[u8]) -> bool {
    nesting(binary).is_some_and(|(deepest, work)| deepest <= MAX_NESTING && work <= MAX_NESTING_WORK)
}

/// wasm-opt on a core module; `Err` explains why the stripped module is returned instead.
fn optimize(binary: &[u8], intensity: Intensity, keep_names: bool, sink: &dyn ProgressSink) -> Result<Vec<u8>, String> {
    let used = used_proposals(binary).ok_or("the module uses proposals the validator does not support")?;
    if !nesting_within_limits(binary) {
        return Err(format!("its code nests deeper than Binaryen handles safely ({MAX_NESTING} levels)"));
    }
    let enabled = used | declared_proposals(binary);
    check_cancelled(sink).map_err(|e| e.message().to_owned())?;
    sink.progress(20);
    let shrink_level = if intensity == Intensity::Aggressive { 2 } else { 1 };
    let optimized = run_binaryen(binary, enabled, shrink_level, keep_names)?;
    sink.progress(90);
    if !validates(&optimized, allowed(enabled)) {
        return Err("wasm-opt produced a module that does not validate under the original's proposals".into());
    }
    match (interface(binary), interface(&optimized)) {
        (Some(before), Some(after)) if compatible(&before, &after) => Ok(optimized),
        _ => Err("wasm-opt changed the module's exports".into()),
    }
}

fn compress(input: &InputSource, config: &ResolvedConfig, sink: &dyn ProgressSink) -> Result<OutputMeta, CodecError> {
    let data = read_input(input, MAX_WASM, "WebAssembly module")?;
    let kind =
        sections::kind(&data).ok_or_else(|| corrupt("not a WebAssembly binary (bad magic number or version)"))?;
    let all = sections::sections(&data)?;
    if sections::is_object_file(&data)? {
        return Err(already_optimal("relocatable object file left unchanged for the linker"));
    }
    let intensity = config.intensity();
    let strip = config.metadata() == MetadataMode::Strip;
    let optimize_code = intensity != Intensity::Lossless;
    if optimize_code && kind == Kind::Module && !cfg!(feature = "engine-native") {
        return Err(CodecError::EngineUnavailable(
            "WebAssembly optimization runs in lighter-worker, which bundles Binaryen".into(),
        ));
    }
    check_cancelled(sink)?;
    sink.progress(5);

    let valid = validates(&data, WasmFeatures::all());
    let mut notes = Vec::new();
    let mut best = data.to_vec();
    if strip {
        let stripped = sections::strip(&data)?;
        if !stripped.removed.is_empty() {
            verify_strip(&data, &stripped.bytes, valid)?;
            let mut names = stripped.removed.clone();
            names.dedup();
            notes.push(format!("removed {}", names.join(", ")));
            best = stripped.bytes;
        }
    }

    if optimize_code {
        let debug_links = all.iter().filter_map(|s| s.name).any(sections::points_at_code);
        if kind == Kind::Component {
            notes.push("components are not run through wasm-opt".to_owned());
        } else if !strip && debug_links {
            notes.push("kept as is: optimizing would invalidate its DWARF or source map".to_owned());
        } else {
            match optimize(&best, intensity, !strip, sink) {
                Ok(optimized) if optimized.len() < best.len() => {
                    notes.push(format!("wasm-opt {}", if intensity == Intensity::Aggressive { "-Oz" } else { "-Os" }));
                    best = optimized;
                }
                Ok(_) => {}
                Err(reason) => notes.push(format!("wasm-opt skipped: {reason}")),
            }
        }
    }
    sink.progress(98);

    if best.len() >= data.len() {
        let note = notes.pop().unwrap_or_else(|| "already optimal".to_owned());
        return Err(already_optimal(note));
    }
    let mut meta = OutputMeta::bytes(best, "wasm");
    if !notes.is_empty() {
        meta = meta.with_note(notes.join("; "));
    }
    Ok(meta)
}

/// Stripping removes custom sections and nothing else: the remaining top-level sections are
/// the original bytes, and a valid module stays valid.
fn verify_strip(original: &[u8], stripped: &[u8], was_valid: bool) -> Result<(), CodecError> {
    let failed =
        |what: &str| CodecError::Other(format!("WebAssembly verification failed: {what}; the original is kept"));
    let kept_custom = |s: &sections::Section<'_>| s.name.is_none_or(|n| !sections::is_debug_only(n));
    let before: Vec<u8> = sections::sections(original)?.iter().filter(|s| kept_custom(s)).map(|s| s.id).collect();
    let after: Vec<u8> = sections::sections(stripped)?.iter().map(|s| s.id).collect();
    if before != after {
        return Err(failed("section order changed"));
    }
    if was_valid && !validates(stripped, WasmFeatures::all()) {
        return Err(failed("the stripped module does not validate"));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;
