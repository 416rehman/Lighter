//! What `cargo xtask sign` leaves on every Mach-O file of a macOS dist folder, checked without
//! codesign so any host can tell a signed dist from an unsigned one:
//! an ad-hoc signature with the hardened runtime, valid page hashes, the two JIT entitlements on
//! `lighter` and `lighter-app` only, and no library outside macOS's own.

use std::path::Path;

use object::macho;

use crate::audit::Slice;
use crate::package::Arch;

/// `lighter` and `lighter-app` run WebAssembly plugins with Wasmtime, which generates machine
/// code. Neither entitlement is restricted, so an ad-hoc signature can carry them.
pub const ENTITLEMENTS: &str = include_str!("../../../packaging/macos/lighter.entitlements");

/// The executables signed with [`ENTITLEMENTS`]; every other Mach-O carries none.
pub const ENTITLED: [&str; 2] = ["lighter", "lighter-app"];

/// `CS_ADHOC`: signed without an identity (`codesign --sign -`).
const CS_ADHOC: u32 = 0x2;
/// `CS_RUNTIME`: signed with `--options runtime`.
const CS_RUNTIME: u32 = 0x1_0000;

/// Mach-O (thin or universal, either byte order) by its magic number.
pub fn is_mach_o(path: &Path) -> bool {
    let mut magic = [0u8; 4];
    let read = std::fs::File::open(path).and_then(|mut f| std::io::Read::read_exact(&mut f, &mut magic));
    read.is_ok()
        && matches!(
            u32::from_be_bytes(magic),
            0xfeed_face | 0xfeed_facf | 0xcefa_edfe | 0xcffa_edfe | 0xcafe_babe | 0xbeba_feca
        )
}

/// The architecture of a slice's CPU type.
pub fn arch_of(cputype: u32) -> Option<Arch> {
    match cputype {
        macho::CPU_TYPE_X86_64 => Some(Arch::X86_64),
        macho::CPU_TYPE_ARM64 => Some(Arch::Aarch64),
        _ => None,
    }
}

/// How codesign and lipo name an architecture.
pub fn arch_name(arch: Arch) -> &'static str {
    match arch {
        Arch::X86_64 => "x86_64",
        Arch::Aarch64 => "arm64",
    }
}

fn slice_label(slice: &Slice) -> String {
    arch_of(slice.cputype).map_or_else(|| format!("cputype {:#x}", slice.cputype), |a| arch_name(a).to_owned())
}

/// Libraries a file loads from outside `/usr/lib` and `/System`. With the hardened runtime,
/// library validation refuses them in an ad-hoc signed process, so bundled tools must be static.
pub fn foreign_libraries(slices: &[Slice]) -> Vec<String> {
    let mut out = Vec::new();
    for slice in slices {
        for dylib in &slice.dylibs {
            let system = dylib.starts_with("/usr/lib/") || dylib.starts_with("/System/");
            if !system && !out.contains(dylib) {
                out.push(dylib.clone());
            }
        }
    }
    out
}

/// Everything wrong with one signed Mach-O file named `name` that must hold exactly the slices
/// for `arches` (one for a dist folder, both for a universal file). Empty when it is as `sign`
/// leaves it.
pub fn problems(name: &str, slices: &[Slice], arches: &[Arch]) -> Vec<String> {
    let mut out = Vec::new();
    let mut have: Vec<Arch> = slices.iter().filter_map(|s| arch_of(s.cputype)).collect();
    have.sort();
    let mut want = arches.to_vec();
    want.sort();
    if have != want || have.len() != slices.len() {
        let labels: Vec<String> = slices.iter().map(slice_label).collect();
        let wanted: Vec<&str> = want.iter().map(|a| arch_name(*a)).collect();
        out.push(format!("holds {} where {} is expected", labels.join(" + "), wanted.join(" + ")));
    }
    let entitled = ENTITLED.contains(&name);
    for slice in slices {
        let label = slice_label(slice);
        let Some(signature) = &slice.signature else {
            out.push(format!("{label}: not signed"));
            continue;
        };
        out.extend(signature.problems.iter().map(|p| format!("{label}: {p}")));
        if signature.flags & CS_ADHOC == 0 {
            out.push(format!("{label}: not signed ad hoc (codesign --sign -)"));
        }
        if signature.flags & CS_RUNTIME == 0 {
            out.push(format!("{label}: signed without the hardened runtime (codesign --options runtime)"));
        }
        match (entitled, signature.entitlements) {
            (true, false) => out.push(format!("{label}: signed without the JIT entitlements Wasm plugins need")),
            (false, true) => out.push(format!("{label}: carries entitlements; only lighter and lighter-app may")),
            _ => {}
        }
    }
    for library in foreign_libraries(slices) {
        out.push(format!("loads {library}; an ad-hoc signed program may load only /usr/lib and /System libraries"));
    }
    out
}

/// Synthetic Mach-O files for tests: thin 64-bit executables with an optional embedded ad-hoc
/// signature whose page hashes are real, so the audit's signature check accepts them.
#[cfg(test)]
pub mod testing {
    use object::macho;
    use sha2::Digest;

    pub const PAGE: usize = 4096;

    #[derive(Debug, Clone, Copy)]
    pub struct Signed {
        pub flags: u32,
        pub entitlements: bool,
    }

    /// What `sign` writes: ad hoc and the hardened runtime.
    pub const SIGNED: Signed = Signed { flags: 0x2 | 0x1_0000, entitlements: false };
    pub const SIGNED_ENTITLED: Signed = Signed { flags: 0x2 | 0x1_0000, entitlements: true };
    /// What the linker writes.
    pub const LINKER_SIGNED: Signed = Signed { flags: 0x2_0002, entitlements: false };

    pub fn arm64(signed: Option<Signed>) -> Vec<u8> {
        thin(macho::CPU_TYPE_ARM64, 0, 0x000c_0000, signed, &[])
    }

    pub fn x86_64(signed: Option<Signed>) -> Vec<u8> {
        thin(macho::CPU_TYPE_X86_64, 3, 0x000c_0000, signed, &[])
    }

    /// One page of header and load commands (`LC_BUILD_VERSION`, `LC_LOAD_DYLIB` per entry
    /// of `dylibs`, `LC_CODE_SIGNATURE` when signed) and the signature after it.
    pub fn thin(cputype: u32, cpusubtype: u32, minos: u32, signed: Option<Signed>, dylibs: &[&str]) -> Vec<u8> {
        let mut commands: Vec<Vec<u8>> = Vec::new();
        let words = |values: &[u32]| values.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>();
        commands.push(words(&[macho::LC_BUILD_VERSION, 24, macho::PLATFORM_MACOS, minos, minos, 0]));
        for dylib in dylibs {
            let size = (24 + dylib.len() + 1).div_ceil(8) * 8;
            let mut command = words(&[macho::LC_LOAD_DYLIB, size as u32, 24, 2, 0x1_0000, 0x1_0000]);
            command.extend(dylib.as_bytes());
            command.resize(size, 0);
            commands.push(command);
        }
        if signed.is_some() {
            commands.push(words(&[macho::LC_CODE_SIGNATURE, 16, PAGE as u32, 0]));
        }
        let size: usize = commands.iter().map(Vec::len).sum();
        let mut file = words(&[
            macho::MH_MAGIC_64,
            cputype,
            cpusubtype,
            macho::MH_EXECUTE,
            commands.len() as u32,
            size as u32,
            0,
            0,
        ]);
        for command in &commands {
            file.extend(command);
        }
        file.resize(PAGE, 0);
        let Some(signed) = signed else { return file };

        let entitlement_blob: Vec<u8> = {
            let body = super::ENTITLEMENTS.as_bytes();
            let mut b = 0xfade_7171u32.to_be_bytes().to_vec();
            b.extend(((8 + body.len()) as u32).to_be_bytes());
            b.extend(body);
            b
        };
        let special = if signed.entitlements { 5usize } else { 0 };
        let hash_offset = 88 + special * 32;
        let mut directory = vec![0u8; hash_offset + 32];
        let put = |d: &mut Vec<u8>, at: usize, v: u32| d[at..at + 4].copy_from_slice(&v.to_be_bytes());
        let length = directory.len() as u32;
        put(&mut directory, 0, 0xfade_0c02);
        put(&mut directory, 4, length);
        put(&mut directory, 8, 0x20400);
        put(&mut directory, 12, signed.flags);
        put(&mut directory, 16, hash_offset as u32);
        put(&mut directory, 24, special as u32);
        put(&mut directory, 28, 1);
        put(&mut directory, 32, PAGE as u32);
        directory[36] = 32;
        directory[37] = 2;
        directory[39] = 12;
        if signed.entitlements {
            let hash = sha2::Sha256::digest(&entitlement_blob);
            directory[hash_offset - 5 * 32..hash_offset - 4 * 32].copy_from_slice(&hash);
        }
        let mut blobs: Vec<(u32, Vec<u8>)> = vec![(0, directory)];
        if signed.entitlements {
            blobs.push((5, entitlement_blob));
        }
        let header_len = 12 + blobs.len() * 8;
        let total = header_len + blobs.iter().map(|(_, b)| b.len()).sum::<usize>();
        // LC_CODE_SIGNATURE's datasize is inside the hashed page: set it before hashing.
        let datasize_at = 32 + size - 4;
        file[datasize_at..datasize_at + 4].copy_from_slice(&(total as u32).to_le_bytes());
        let page_hash = sha2::Sha256::digest(&file[..PAGE]);
        blobs[0].1[hash_offset..hash_offset + 32].copy_from_slice(&page_hash);
        file.extend(0xfade_0cc0u32.to_be_bytes());
        file.extend((total as u32).to_be_bytes());
        file.extend((blobs.len() as u32).to_be_bytes());
        let mut offset = header_len;
        for (kind, blob) in &blobs {
            file.extend(kind.to_be_bytes());
            file.extend((offset as u32).to_be_bytes());
            offset += blob.len();
        }
        for (_, blob) in &blobs {
            file.extend(blob);
        }
        file
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::audit::read_macho;

    #[test]
    fn the_entitlements_file_grants_exactly_the_jit_pair() {
        let value = plist::Value::from_reader_xml(ENTITLEMENTS.as_bytes()).unwrap();
        let dict = value.as_dictionary().unwrap();
        let keys: Vec<&str> = dict.keys().map(String::as_str).collect();
        assert_eq!(keys, ["com.apple.security.cs.allow-jit", "com.apple.security.cs.allow-unsigned-executable-memory"]);
        assert!(dict.values().all(|v| v.as_boolean() == Some(true)));
    }

    #[test]
    fn signed_files_pass_and_everything_else_is_named() {
        let lighter = read_macho(&arm64(Some(SIGNED_ENTITLED))).unwrap();
        assert!(problems("lighter", &lighter, &[Arch::Aarch64]).is_empty(), "{:?}", problems("lighter", &lighter, &[]));
        let worker = read_macho(&x86_64(Some(SIGNED))).unwrap();
        assert!(problems("lighter-worker", &worker, &[Arch::X86_64]).is_empty());

        assert_eq!(problems("lighter-worker", &worker, &[Arch::Aarch64]), ["holds x86_64 where arm64 is expected"]);
        assert_eq!(
            problems("lighter-worker", &lighter, &[Arch::Aarch64]),
            ["arm64: carries entitlements; only lighter and lighter-app may"]
        );
        assert_eq!(
            problems("lighter-app", &worker, &[Arch::X86_64]),
            ["x86_64: signed without the JIT entitlements Wasm plugins need"]
        );
        let linker = read_macho(&arm64(Some(LINKER_SIGNED))).unwrap();
        assert_eq!(
            problems("ffmpeg", &linker, &[Arch::Aarch64]),
            ["arm64: signed without the hardened runtime (codesign --options runtime)"]
        );
        let unsigned = read_macho(&arm64(None)).unwrap();
        assert_eq!(problems("ffmpeg", &unsigned, &[Arch::Aarch64]), ["arm64: not signed"]);
        let mut tampered = x86_64(Some(SIGNED));
        tampered[100] ^= 1;
        let tampered = read_macho(&tampered).unwrap();
        assert_eq!(
            problems("ffprobe", &tampered, &[Arch::X86_64]),
            ["x86_64: 1 of 1 code pages changed after signing"]
        );
    }

    #[test]
    fn only_system_libraries_may_load() {
        let dynamic = thin(
            macho::CPU_TYPE_ARM64,
            0,
            0x000c_0000,
            Some(SIGNED),
            &["/usr/lib/libSystem.B.dylib", "@rpath/libqpdf.30.dylib"],
        );
        let slices = read_macho(&dynamic).unwrap();
        assert_eq!(foreign_libraries(&slices), ["@rpath/libqpdf.30.dylib"]);
        assert_eq!(
            problems("qpdf", &slices, &[Arch::Aarch64]),
            ["loads @rpath/libqpdf.30.dylib; an ad-hoc signed program may load only /usr/lib and /System libraries"]
        );
    }

    #[test]
    fn mach_o_magic_is_recognised() {
        let dir = crate::testutil::dir("macos-magic");
        std::fs::write(dir.join("thin"), arm64(None)).unwrap();
        std::fs::write(dir.join("fat"), [0xca, 0xfe, 0xba, 0xbe, 0, 0]).unwrap();
        std::fs::write(dir.join("LICENSE.txt"), b"text").unwrap();
        std::fs::write(dir.join("short"), b"ab").unwrap();
        let found: Vec<bool> =
            ["thin", "fat", "LICENSE.txt", "short"].iter().map(|n| is_mach_o(&dir.join(n))).collect();
        assert_eq!(found, [true, true, false, false]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
