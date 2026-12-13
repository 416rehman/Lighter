//! WebAssembly binary layout: the section walk shared by core modules and components, and
//! removal of debug-only custom sections without touching anything else.

use lighter_plugin_sdk::CodecError;

use crate::common::corrupt;

const MAGIC: &[u8; 4] = b"\0asm";
const MODULE_VERSION: [u8; 4] = [1, 0, 0, 0];
const COMPONENT_VERSION: [u8; 4] = [0x0d, 0, 1, 0];
/// Component section ids that hold a whole nested binary.
const CORE_MODULE: u8 = 1;
const NESTED_COMPONENT: u8 = 4;
/// Nested binaries deeper than this are copied as they are.
const MAX_NESTING: u32 = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Module,
    Component,
}

pub(crate) fn kind(binary: &[u8]) -> Option<Kind> {
    if binary.get(..4)? != MAGIC {
        return None;
    }
    match binary.get(4..8)? {
        v if v == MODULE_VERSION => Some(Kind::Module),
        v if v == COMPONENT_VERSION => Some(Kind::Component),
        _ => None,
    }
}

fn read_u32(data: &[u8], at: &mut usize) -> Option<u32> {
    let mut value = 0u64;
    for i in 0..5 {
        let byte = *data.get(*at)?;
        *at += 1;
        value |= u64::from(byte & 0x7F) << (7 * i);
        if byte & 0x80 == 0 {
            return u32::try_from(value).ok();
        }
    }
    None
}

fn write_u32(out: &mut Vec<u8>, mut value: u32) {
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Section<'a> {
    pub(crate) id: u8,
    /// The whole section: id, size and payload, exactly as stored.
    pub(crate) raw: &'a [u8],
    pub(crate) payload: &'a [u8],
    /// Custom sections only; `None` also for names that are not UTF-8.
    pub(crate) name: Option<&'a str>,
}

/// Top-level sections of a module or component (after the 8-byte preamble).
pub(crate) fn sections(binary: &[u8]) -> Result<Vec<Section<'_>>, CodecError> {
    if kind(binary).is_none() {
        return Err(corrupt("not a WebAssembly binary (bad magic number or version)"));
    }
    let mut out = Vec::new();
    let mut at = 8;
    while at < binary.len() {
        let start = at;
        let id = binary[at];
        at += 1;
        let size = read_u32(binary, &mut at).ok_or_else(|| corrupt("WebAssembly section size is malformed"))? as usize;
        let payload = binary
            .get(at..at.saturating_add(size))
            .ok_or_else(|| corrupt(format!("WebAssembly section {id} runs past the end of the file")))?;
        at += size;
        let name = if id == 0 {
            let mut p = 0;
            let len =
                read_u32(payload, &mut p).ok_or_else(|| corrupt("WebAssembly custom section name is malformed"))?;
            let bytes = payload
                .get(p..p.saturating_add(len as usize))
                .ok_or_else(|| corrupt("WebAssembly custom section name runs past its section"))?;
            std::str::from_utf8(bytes).ok()
        } else {
            None
        };
        out.push(Section { id, raw: &binary[start..at], payload, name });
    }
    Ok(out)
}

/// Custom sections that only debuggers, profilers and toolchains read.
pub(crate) fn is_debug_only(name: &str) -> bool {
    matches!(name, "name" | "component-name" | "producers" | "sourceMappingURL" | "external_debug_info" | "build_id")
        || name.starts_with(".debug_")
}

/// Custom sections that tie a module to a separate debug file or describe its code offsets.
pub(crate) fn points_at_code(name: &str) -> bool {
    matches!(name, "sourceMappingURL" | "external_debug_info") || name.starts_with(".debug_")
}

/// Relocatable object files must keep every section for the linker.
pub(crate) fn is_object_file(binary: &[u8]) -> Result<bool, CodecError> {
    Ok(sections(binary)?.iter().filter_map(|s| s.name).any(|n| n == "linking" || n.starts_with("reloc.")))
}

#[derive(Debug, Default)]
pub(crate) struct Stripped {
    pub(crate) bytes: Vec<u8>,
    /// Names of removed sections, nested ones included, in file order.
    pub(crate) removed: Vec<String>,
}

/// Copies the binary without debug-only custom sections, descending into the modules and
/// components a component embeds.
pub(crate) fn strip(binary: &[u8]) -> Result<Stripped, CodecError> {
    strip_nested(binary, 0)
}

fn strip_nested(binary: &[u8], depth: u32) -> Result<Stripped, CodecError> {
    let component = kind(binary) == Some(Kind::Component);
    let mut out = Stripped { bytes: Vec::with_capacity(binary.len()), removed: Vec::new() };
    out.bytes.extend_from_slice(&binary[..8.min(binary.len())]);
    for section in sections(binary)? {
        match section.name {
            Some(name) if is_debug_only(name) => {
                out.removed.push(name.to_owned());
                continue;
            }
            _ => {}
        }
        let nested = component && matches!(section.id, CORE_MODULE | NESTED_COMPONENT) && depth < MAX_NESTING;
        if nested && kind(section.payload).is_some() {
            let inner = strip_nested(section.payload, depth + 1)?;
            if !inner.removed.is_empty() {
                out.bytes.push(section.id);
                let len = u32::try_from(inner.bytes.len()).map_err(|_| corrupt("WebAssembly section exceeds 4 GiB"))?;
                write_u32(&mut out.bytes, len);
                out.bytes.extend_from_slice(&inner.bytes);
                out.removed.extend(inner.removed);
                continue;
            }
        }
        out.bytes.extend_from_slice(section.raw);
    }
    Ok(out)
}

/// The names in a top-level `target_features` section that are marked as used (`+`).
pub(crate) fn declared_features(binary: &[u8]) -> Vec<String> {
    let Ok(sections) = sections(binary) else { return Vec::new() };
    let Some(section) = sections.iter().find(|s| s.name == Some("target_features")) else { return Vec::new() };
    let payload = section.payload;
    let mut at = 0;
    let Some(name_len) = read_u32(payload, &mut at) else { return Vec::new() };
    at += name_len as usize;
    let Some(count) = read_u32(payload, &mut at) else { return Vec::new() };
    let mut out = Vec::new();
    for _ in 0..count {
        let Some(&prefix) = payload.get(at) else { break };
        at += 1;
        let Some(len) = read_u32(payload, &mut at) else { break };
        let Some(name) = payload.get(at..at + len as usize) else { break };
        at += len as usize;
        if prefix == b'+'
            && let Ok(name) = std::str::from_utf8(name)
        {
            out.push(name.to_owned());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leb_roundtrip_and_limits() {
        for value in [0u32, 1, 127, 128, 300, 16_384, u32::MAX] {
            let mut out = Vec::new();
            write_u32(&mut out, value);
            assert_eq!(read_u32(&out, &mut 0), Some(value));
        }
        assert_eq!(read_u32(&[0xFF, 0xFF, 0xFF, 0xFF, 0x1F], &mut 0), None, "exceeds u32");
        assert_eq!(read_u32(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x00], &mut 0), None, "six bytes");
        assert_eq!(read_u32(&[0x80], &mut 0), None, "truncated");
    }

    #[test]
    fn walks_and_rejects_bad_layouts() {
        let mut binary = b"\0asm\x01\0\0\0".to_vec();
        binary.extend_from_slice(&[0, 6, 4, b'n', b'a', b'm', b'e', 9]);
        binary.extend_from_slice(&[1, 1, 0]);
        let parsed = sections(&binary).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, Some("name"));
        assert_eq!(strip(&binary).unwrap().bytes, b"\0asm\x01\0\0\0\x01\x01\0");

        assert!(sections(b"\0asm\x02\0\0\0").is_err());
        let mut long = binary.clone();
        long[9] = 60;
        assert!(sections(&long).is_err());
        let mut bad_name = binary;
        bad_name[10] = 40;
        assert!(sections(&bad_name).is_err());
    }
}
