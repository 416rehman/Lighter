//! Build-time writer for the 32-bit `.res` file linked into `lighter_shell_ext.dll`: the two
//! icon groups and `VERSIONINFO`. `link.exe` accepts `.res` inputs directly, so no resource
//! compiler is needed. Compiled only into the build script.

use crate::art;
use crate::resource_ids::{ICON_DARK_INK, ICON_LIGHT_INK};

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
const LANG_EN_US: u16 = 0x0409;
const MOVEABLE_DISCARDABLE: u16 = 0x1010;
const MOVEABLE_PURE_DISCARDABLE: u16 = 0x1030;
const MOVEABLE_PURE: u16 = 0x0030;

fn pad4(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

fn wide_z(text: &str) -> Vec<u8> {
    text.encode_utf16().chain(std::iter::once(0)).flat_map(u16::to_le_bytes).collect()
}

struct ResWriter {
    buf: Vec<u8>,
}

impl ResWriter {
    fn new() -> Self {
        // A .res file starts with an empty entry that marks it as a 32-bit resource file.
        let mut writer = ResWriter { buf: Vec::new() };
        writer.entry(0, 0, 0, 0, &[]);
        writer
    }

    fn entry(&mut self, kind: u16, id: u16, flags: u16, language: u16, data: &[u8]) {
        let b = &mut self.buf;
        b.extend_from_slice(&(data.len() as u32).to_le_bytes());
        b.extend_from_slice(&32u32.to_le_bytes());
        b.extend_from_slice(&[0xFF, 0xFF]);
        b.extend_from_slice(&kind.to_le_bytes());
        b.extend_from_slice(&[0xFF, 0xFF]);
        b.extend_from_slice(&id.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
        b.extend_from_slice(&flags.to_le_bytes());
        b.extend_from_slice(&language.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes()); // Version
        b.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
        b.extend_from_slice(data);
        pad4(b);
    }
}

enum VersionValue<'a> {
    None,
    Binary(&'a [u8]),
    Text(&'a str),
}

/// One `VS_VERSIONINFO` tree node: length, value length, type, key, value, children.
fn version_node(key: &str, value: VersionValue<'_>, children: &[Vec<u8>]) -> Vec<u8> {
    let mut node = vec![0u8; 6];
    node.extend_from_slice(&wide_z(key));
    pad4(&mut node);
    let (value_len, kind) = match value {
        VersionValue::None => (0u16, 1u16),
        VersionValue::Binary(bytes) => {
            node.extend_from_slice(bytes);
            (bytes.len() as u16, 0)
        }
        VersionValue::Text(text) => {
            node.extend_from_slice(&wide_z(text));
            ((text.encode_utf16().count() + 1) as u16, 1)
        }
    };
    for child in children {
        pad4(&mut node);
        node.extend_from_slice(child);
    }
    let len = node.len() as u16;
    node[0..2].copy_from_slice(&len.to_le_bytes());
    node[2..4].copy_from_slice(&value_len.to_le_bytes());
    node[4..6].copy_from_slice(&kind.to_le_bytes());
    node
}

/// File and product version as `[major, minor, patch, build]`.
pub fn version_info(version: [u16; 4]) -> Vec<u8> {
    let ms = (version[0] as u32) << 16 | version[1] as u32;
    let ls = (version[2] as u32) << 16 | version[3] as u32;
    let mut fixed = Vec::with_capacity(52);
    for field in [
        0xFEEF_04BDu32, // signature
        0x0001_0000,    // struct version
        ms,
        ls,
        ms,
        ls,
        0x3F,        // file flags mask
        0,           // file flags
        0x0004_0004, // VOS_NT_WINDOWS32
        2,           // VFT_DLL
        0,
        0,
        0,
    ] {
        fixed.extend_from_slice(&field.to_le_bytes());
    }
    let dotted = format!("{}.{}.{}.{}", version[0], version[1], version[2], version[3]);
    let strings: Vec<Vec<u8>> = [
        ("CompanyName", "The Lighter Authors"),
        ("FileDescription", "Lighter Explorer integration"),
        ("FileVersion", dotted.as_str()),
        ("InternalName", "lighter_shell_ext"),
        ("LegalCopyright", "MIT OR Apache-2.0"),
        ("OriginalFilename", "lighter_shell_ext.dll"),
        ("ProductName", "Lighter"),
        ("ProductVersion", dotted.as_str()),
    ]
    .iter()
    .map(|(k, v)| version_node(k, VersionValue::Text(v), &[]))
    .collect();
    let table = version_node("040904B0", VersionValue::None, &strings);
    let string_info = version_node("StringFileInfo", VersionValue::None, &[table]);
    let translation = 0x04B0_0409u32.to_le_bytes();
    let var = version_node("Translation", VersionValue::Binary(&translation), &[]);
    let var_info = version_node("VarFileInfo", VersionValue::None, &[var]);
    version_node("VS_VERSION_INFO", VersionValue::Binary(&fixed), &[string_info, var_info])
}

/// The complete `.res` image for the shell DLL.
pub fn shell_resources(version: [u16; 4]) -> Vec<u8> {
    let mut writer = ResWriter::new();
    let mut next_icon_id = 1u16;
    for (group, ink) in [(ICON_LIGHT_INK, art::PRIMARY_INK), (ICON_DARK_INK, art::CANVAS_BASE)] {
        let images: Vec<(u32, Vec<u8>)> =
            art::MENU_ICON_SIZES.iter().map(|&size| (size, art::icon_dib(&art::mark(size, ink)))).collect();
        let mut entries = Vec::with_capacity(images.len());
        for (size, dib) in &images {
            writer.entry(RT_ICON, next_icon_id, MOVEABLE_DISCARDABLE, LANG_EN_US, dib);
            entries.push((art::IconImage { size: *size, data: dib }, next_icon_id));
            next_icon_id += 1;
        }
        writer.entry(RT_GROUP_ICON, group, MOVEABLE_PURE_DISCARDABLE, LANG_EN_US, &art::group_icon_directory(&entries));
    }
    writer.entry(RT_VERSION, 1, MOVEABLE_PURE, LANG_EN_US, &version_info(version));
    writer.buf
}
