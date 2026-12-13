//! `lipo -create` in Rust: one universal (fat) Mach-O file from thin 64-bit slices.
//!
//! The slices are copied byte for byte, so each keeps the signature `sign` gave it: a code
//! signature covers its own slice, and `LC_CODE_SIGNATURE` offsets are relative to the slice.
//! Like Apple's lipo, slices are aligned to their architecture's page size (2^12 for x86_64,
//! 2^14 for arm64), ordered by alignment, with zero padding between them; the fat header
//! records each slice's CPU type and subtype (capability bits included) as its Mach-O header
//! states them.

use std::io::{Read, Write};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use object::macho;

/// The fat header and one `fat_arch` per slice, as `lipo` writes them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub header: Vec<u8>,
    /// For each input slice, in input order: where it starts in the universal file.
    pub offsets: Vec<u64>,
    pub size: u64,
}

/// One thin slice as the plan needs it.
#[derive(Debug, Clone, Copy)]
pub struct Thin {
    pub cputype: u32,
    pub cpusubtype: u32,
    pub size: u64,
}

impl Thin {
    /// Reads the Mach-O header at the start of `head`.
    pub fn parse(head: &[u8], size: u64) -> Result<Thin> {
        let word = |at: usize| head.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
        let fat = head.get(..4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
        if matches!(fat, Some(macho::FAT_MAGIC | macho::FAT_MAGIC_64)) {
            bail!("already a universal file");
        }
        ensure!(word(0) == Some(macho::MH_MAGIC_64), "not a little-endian 64-bit Mach-O file");
        let (Some(cputype), Some(cpusubtype)) = (word(4), word(8)) else { bail!("truncated Mach-O header") };
        Ok(Thin { cputype, cpusubtype, size })
    }

    fn align(&self) -> Result<u32> {
        match self.cputype {
            macho::CPU_TYPE_X86_64 => Ok(12),
            macho::CPU_TYPE_ARM64 => Ok(14),
            other => bail!("CPU type {other:#x} is neither x86_64 nor arm64"),
        }
    }
}

/// Lays out `slices` in one universal file.
pub fn plan(slices: &[Thin]) -> Result<Plan> {
    ensure!(!slices.is_empty(), "a universal file needs at least one slice");
    for (i, a) in slices.iter().enumerate() {
        ensure!(
            !slices[..i].iter().any(|b| b.cputype == a.cputype),
            "two slices for CPU type {:#x}; each architecture appears once",
            a.cputype
        );
    }
    let mut order: Vec<usize> = (0..slices.len()).collect();
    let aligns = slices.iter().map(Thin::align).collect::<Result<Vec<u32>>>()?;
    order.sort_by_key(|&i| (aligns[i], slices[i].cputype));

    let mut offsets = vec![0u64; slices.len()];
    let mut end = 8 + 20 * slices.len() as u64;
    let mut header = Vec::with_capacity(end as usize);
    header.extend(macho::FAT_MAGIC.to_be_bytes());
    header.extend((slices.len() as u32).to_be_bytes());
    for &i in &order {
        let offset = end.next_multiple_of(1u64 << aligns[i]);
        end = offset + slices[i].size;
        ensure!(end <= u64::from(u32::MAX), "the universal file would exceed 4 GiB, which a fat header cannot address");
        offsets[i] = offset;
        for value in [slices[i].cputype, slices[i].cpusubtype, offset as u32, slices[i].size as u32, aligns[i]] {
            header.extend(value.to_be_bytes());
        }
    }
    Ok(Plan { header, offsets, size: end })
}

/// Writes the universal file `out` from the thin files `inputs`, streaming each slice.
pub fn create(inputs: &[&Path], out: &Path) -> Result<()> {
    let mut thins = Vec::with_capacity(inputs.len());
    for input in inputs {
        let mut file = std::fs::File::open(input).with_context(|| format!("opening {}", input.display()))?;
        let size = file.metadata()?.len();
        let mut head = [0u8; 12];
        file.read_exact(&mut head).with_context(|| format!("{} is not a Mach-O file", input.display()))?;
        thins.push(Thin::parse(&head, size).with_context(|| input.display().to_string())?);
    }
    let plan = plan(&thins)?;
    let mut order: Vec<usize> = (0..inputs.len()).collect();
    order.sort_by_key(|&i| plan.offsets[i]);

    let file = std::fs::File::create(out).with_context(|| format!("creating {}", out.display()))?;
    let mut writer = std::io::BufWriter::new(file);
    writer.write_all(&plan.header)?;
    let mut at = plan.header.len() as u64;
    for i in order {
        std::io::copy(&mut std::io::repeat(0).take(plan.offsets[i] - at), &mut writer)?;
        let mut input = std::fs::File::open(inputs[i]).with_context(|| format!("opening {}", inputs[i].display()))?;
        let copied = std::io::copy(&mut input, &mut writer)
            .with_context(|| format!("copying {} into {}", inputs[i].display(), out.display()))?;
        ensure!(copied == thins[i].size, "{} changed while it was copied", inputs[i].display());
        at = plan.offsets[i] + copied;
    }
    writer.flush().with_context(|| format!("writing {}", out.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use object::read::macho::FatArch;

    use super::*;
    use crate::audit::read_macho;
    use crate::package::Arch;
    use crate::package_macos::signature::testing::*;
    use crate::package_macos::signature::{arch_of, problems};

    #[test]
    fn slices_are_page_aligned_and_ordered_like_lipo() {
        let arm = Thin { cputype: macho::CPU_TYPE_ARM64, cpusubtype: 0, size: 70_000 };
        let x86 = Thin { cputype: macho::CPU_TYPE_X86_64, cpusubtype: 0x8000_0003, size: 5_000 };
        let plan = plan(&[arm, x86]).unwrap();
        // x86_64 (2^12) first at 4096, arm64 (2^14) after it at the next 16 KiB boundary.
        assert_eq!(plan.offsets, [16_384, 4_096]);
        assert_eq!(plan.size, 16_384 + 70_000);
        let words: Vec<u32> = plan.header.chunks(4).map(|c| u32::from_be_bytes([c[0], c[1], c[2], c[3]])).collect();
        assert_eq!(
            words,
            [
                0xcafe_babe,
                2,
                macho::CPU_TYPE_X86_64,
                0x8000_0003,
                4_096,
                5_000,
                12,
                macho::CPU_TYPE_ARM64,
                0,
                16_384,
                70_000,
                14
            ]
        );
        assert!(super::plan(&[arm, arm]).unwrap_err().to_string().contains("each architecture appears once"));
        let huge = Thin { size: u64::from(u32::MAX), ..arm };
        assert!(super::plan(&[huge]).unwrap_err().to_string().contains("4 GiB"));
        assert!(super::plan(&[Thin { cputype: 7, ..arm }]).is_err());
    }

    #[test]
    fn a_universal_file_keeps_every_slice_and_its_signature() {
        let dir = crate::testutil::dir("lipo");
        let (arm, x86) = (arm64(Some(SIGNED_ENTITLED)), x86_64(Some(SIGNED_ENTITLED)));
        std::fs::write(dir.join("arm64"), &arm).unwrap();
        std::fs::write(dir.join("x86_64"), &x86).unwrap();
        let out = dir.join("lighter");
        create(&[&dir.join("arm64"), &dir.join("x86_64")], &out).unwrap();

        let fat = std::fs::read(&out).unwrap();
        let parsed = object::read::macho::MachOFatFile32::parse(&*fat).unwrap();
        for arch in parsed.arches() {
            let data = arch.data(&*fat).unwrap();
            let offset = arch.offset.get(object::BigEndian) as usize;
            assert_eq!(offset % (1 << arch.align.get(object::BigEndian)), 0);
            let want = if arch.cputype.get(object::BigEndian) == macho::CPU_TYPE_ARM64 { &arm } else { &x86 };
            assert_eq!(data, &want[..]);
        }
        let slices = read_macho(&fat).unwrap();
        let arches: Vec<Arch> = slices.iter().filter_map(|s| arch_of(s.cputype)).collect();
        assert_eq!(arches, [Arch::X86_64, Arch::Aarch64]);
        assert!(problems("lighter", &slices, &[Arch::Aarch64, Arch::X86_64]).is_empty());
        // Padding is zeros.
        assert!(fat[48..4096].iter().all(|b| *b == 0));

        let err = create(&[&out, &dir.join("x86_64")], &dir.join("again")).unwrap_err();
        assert!(format!("{err:#}").contains("already a universal file"), "{err:#}");
        std::fs::write(dir.join("text"), b"#!/bin/sh\necho\n").unwrap();
        assert!(create(&[&dir.join("text")], &dir.join("bad")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
