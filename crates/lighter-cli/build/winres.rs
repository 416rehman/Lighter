//! Windows resources shared by every Lighter executable's build script: the application
//! manifest, the application icon (`art::app_icon_images`, 16-256 px) and VERSIONINFO, written as
//! a `.res` file that `link.exe` takes directly, so no resource compiler is needed.
//!
//! Build scripts include this file with `#[path = "../lighter-cli/build/winres.rs"]`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

#[allow(dead_code)]
#[path = "../../lighter-shell-win/src/art.rs"]
pub mod art;

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
const RT_MANIFEST: u16 = 24;
const LANG_EN_US: u16 = 0x0409;
const LANG_NEUTRAL: u16 = 0;
const MOVEABLE_DISCARDABLE: u16 = 0x1010;
const MOVEABLE_PURE_DISCARDABLE: u16 = 0x1030;
const MOVEABLE_PURE: u16 = 0x0030;

/// Resource id of the application icon group. Windows uses the lowest-numbered group as the
/// executable's icon; winit loads it with `Icon::from_resource(1, ..)`.
pub const APP_ICON_ID: u16 = 1;

/// One executable's identity in its resources.
pub struct Executable<'a> {
    /// File stem: `lighter-app` for `lighter-app.exe`.
    pub name: &'a str,
    /// `FileDescription`: the name Task Manager, "Open with" and the taskbar show.
    pub description: &'a str,
    /// `LegalCopyright`: the executable's licence.
    pub license: &'a str,
    /// The application manifest.
    pub manifest: &'a Path,
}

/// Path of a file relative to the calling crate.
pub fn crate_path(relative: &str) -> PathBuf {
    PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR")).join(relative)
}

/// The zlib compressor for the PNG icon images.
pub fn zlib(raw: &[u8]) -> Vec<u8> {
    miniz_oxide::deflate::compress_to_vec_zlib(raw, 9)
}

/// The application icon's images, (size, DIB or PNG payload), largest last.
pub fn app_icon() -> Vec<(u32, Vec<u8>)> {
    art::app_icon_images(&zlib)
}

/// Writes the `.res` for `exe` and links it into the crate's binaries. On non-Windows targets it
/// does nothing; on Windows targets other than MSVC it warns, since only `link.exe` takes `.res`.
pub fn embed(exe: &Executable<'_>, icon: &[(u32, Vec<u8>)]) {
    println!("cargo::rerun-if-changed={}", exe.manifest.display());
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        println!(
            "cargo::warning={}.exe resources (manifest, icon, version) are linked only for MSVC targets",
            exe.name
        );
        return;
    }
    let manifest = fs::read(exe.manifest)
        .unwrap_or_else(|e| panic!("cannot read the application manifest {}: {e}", exe.manifest.display()));

    let mut res = ResWriter::new();
    res.entry(RT_MANIFEST, 1, MOVEABLE_PURE_DISCARDABLE, LANG_NEUTRAL, &manifest);
    let mut entries = Vec::with_capacity(icon.len());
    for (i, (size, payload)) in icon.iter().enumerate() {
        let id = i as u16 + 1;
        res.entry(RT_ICON, id, MOVEABLE_DISCARDABLE, LANG_EN_US, payload);
        entries.push((art::IconImage { size: *size, data: payload }, id));
    }
    res.entry(RT_GROUP_ICON, APP_ICON_ID, MOVEABLE_PURE_DISCARDABLE, LANG_EN_US, &art::group_icon_directory(&entries));
    res.entry(RT_VERSION, 1, MOVEABLE_PURE, LANG_EN_US, &version_info(exe, package_version()));

    let out = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR for build scripts"));
    let path = out.join(format!("{}.res", exe.name));
    fs::write(&path, res.buf).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
    println!("cargo::rustc-link-arg-bins={}", path.display());
}

fn package_version() -> [u16; 4] {
    let mut parts = [0u16; 4];
    for (slot, key) in
        parts.iter_mut().zip(["CARGO_PKG_VERSION_MAJOR", "CARGO_PKG_VERSION_MINOR", "CARGO_PKG_VERSION_PATCH"])
    {
        *slot = env::var(key).ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    }
    parts
}

fn pad4(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

fn wide_z(text: &str) -> Vec<u8> {
    text.encode_utf16().chain(std::iter::once(0)).flat_map(u16::to_le_bytes).collect()
}

/// A 32-bit `.res` image: an empty marker entry, then one entry per resource.
struct ResWriter {
    buf: Vec<u8>,
}

impl ResWriter {
    fn new() -> Self {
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

/// One `VS_VERSIONINFO` node: length, value length, type, key, value, children.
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

fn version_info(exe: &Executable<'_>, version: [u16; 4]) -> Vec<u8> {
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
        1,           // VFT_APP
        0,
        0,
        0,
    ] {
        fixed.extend_from_slice(&field.to_le_bytes());
    }
    let file_name = format!("{}.exe", exe.name);
    let dotted = format!("{}.{}.{}.{}", version[0], version[1], version[2], version[3]);
    let strings: Vec<Vec<u8>> = [
        ("CompanyName", "The Lighter Authors"),
        ("FileDescription", exe.description),
        ("FileVersion", dotted.as_str()),
        ("InternalName", exe.name),
        ("LegalCopyright", exe.license),
        ("OriginalFilename", file_name.as_str()),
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
