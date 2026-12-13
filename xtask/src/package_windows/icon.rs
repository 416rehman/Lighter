//! The Add or Remove Programs icon (`ARPPRODUCTICON`): the first icon group of
//! `lighter-app.exe`, rebuilt as an `.ico` file. Embedding the whole executable in the MSI's
//! Icon table would store it twice.

use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use object::LittleEndian as LE;
use object::pe::{ImageResourceDataEntry, RT_GROUP_ICON, RT_ICON};
use object::read::pe::{PeFile64, ResourceDirectory, ResourceDirectoryEntryData};

/// `GRPICONDIR` and `ICONDIR` headers: reserved, type (1 = icon), count.
const HEADER: usize = 6;
/// `GRPICONDIRENTRY`: the `ICONDIRENTRY` fields up to the size, then a resource id.
const GROUP_ENTRY: usize = 14;
/// `ICONDIRENTRY`: the shared fields, then the image's offset in the file.
const FILE_ENTRY: usize = 16;

pub fn extract(exe: &Path) -> Result<Vec<u8>> {
    let data = std::fs::read(exe).with_context(|| format!("reading {}", exe.display()))?;
    ico_from_pe(&data).with_context(|| format!("taking the icon from {}", exe.display()))
}

fn ico_from_pe(data: &[u8]) -> Result<Vec<u8>> {
    let pe = PeFile64::parse(data).context("not a 64-bit PE file")?;
    let sections = pe.section_table();
    let resources =
        pe.data_directories().resource_directory(data, &sections)?.context("the executable has no resources")?;
    let resource = |entry: &ImageResourceDataEntry| -> Result<&[u8]> {
        let size = entry.size.get(LE) as usize;
        let bytes = sections.pe_data_at(data, entry.offset_to_data.get(LE)).context("a resource outside the file")?;
        bytes.get(..size).context("a truncated resource")
    };
    let (_, group) =
        first_of_type(resources, RT_GROUP_ICON, None)?.context("the executable has no icon (RT_GROUP_ICON)")?;
    let group = resource(group)?;
    ensure!(group.len() >= HEADER && group[2..4] == [1, 0], "the icon group header is not an icon");
    let count = u16::from_le_bytes([group[4], group[5]]) as usize;
    ensure!(count > 0 && group.len() >= HEADER + count * GROUP_ENTRY, "the icon group is truncated");

    let mut images = Vec::with_capacity(count);
    for i in 0..count {
        let entry = &group[HEADER + i * GROUP_ENTRY..HEADER + (i + 1) * GROUP_ENTRY];
        let id = u16::from_le_bytes([entry[12], entry[13]]);
        let (_, image) = first_of_type(resources, RT_ICON, Some(id))?
            .with_context(|| format!("the icon group names image {id}, which the executable lacks"))?;
        images.push((entry, resource(image)?));
    }
    let mut ico = Vec::new();
    ico.extend_from_slice(&[0, 0, 1, 0]);
    ico.extend_from_slice(&(count as u16).to_le_bytes());
    let mut offset = HEADER + count * FILE_ENTRY;
    for (entry, image) in &images {
        // Width, height, colours, reserved, planes, bit count; then the real size and offset.
        ico.extend_from_slice(&entry[..8]);
        ico.extend_from_slice(&(image.len() as u32).to_le_bytes());
        ico.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += image.len();
    }
    for (_, image) in &images {
        ico.extend_from_slice(image);
    }
    Ok(ico)
}

/// The first resource of `kind` (with id `id`, when given), in any language.
fn first_of_type<'data>(
    resources: ResourceDirectory<'data>,
    kind: u16,
    id: Option<u16>,
) -> Result<Option<(u16, &'data ImageResourceDataEntry)>> {
    let root = resources.root()?;
    let Some(types) = root.entries.iter().find(|e| e.name_or_id().id() == Some(kind)) else {
        return Ok(None);
    };
    let ResourceDirectoryEntryData::Table(names) = types.data(resources)? else {
        bail!("resource type {kind} is not a table");
    };
    for name in names.entries {
        let Some(found) = name.name_or_id().id() else { continue };
        if id.is_some_and(|wanted| wanted != found) {
            continue;
        }
        let ResourceDirectoryEntryData::Table(languages) = name.data(resources)? else {
            bail!("resource {kind}/{found} is not a table");
        };
        for language in languages.entries {
            if let ResourceDirectoryEntryData::Data(entry) = language.data(resources)? {
                return Ok(Some((found, entry)));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checks an `.ico` file's directory: every image lies inside the file, back to back.
    fn check_ico(ico: &[u8]) -> usize {
        assert_eq!(ico[..4], [0, 0, 1, 0]);
        let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
        let mut expected = HEADER + count * FILE_ENTRY;
        for i in 0..count {
            let entry = &ico[HEADER + i * FILE_ENTRY..HEADER + (i + 1) * FILE_ENTRY];
            let size = u32::from_le_bytes(entry[8..12].try_into().unwrap()) as usize;
            let offset = u32::from_le_bytes(entry[12..16].try_into().unwrap()) as usize;
            assert_eq!(offset, expected);
            expected += size;
        }
        assert_eq!(expected, ico.len());
        count
    }

    #[test]
    fn icons_come_out_of_windows_executables() {
        // Explorer carries icon groups on every Windows installation; other hosts skip this.
        let explorer = Path::new(r"C:\Windows\explorer.exe");
        if cfg!(all(windows, target_pointer_width = "64")) && explorer.is_file() {
            assert!(check_ico(&extract(explorer).unwrap()) >= 1);
        }
    }

    #[test]
    fn a_file_without_resources_is_refused() {
        assert!(ico_from_pe(b"MZ not a real executable").is_err());
        let own = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        if own.starts_with(b"MZ") {
            // The test executable is a PE on Windows hosts, without an icon.
            let err = format!("{:#}", ico_from_pe(&own).unwrap_err());
            assert!(err.contains("icon") || err.contains("resources") || err.contains("64-bit"), "{err}");
        }
    }
}
