//! Unpacking any package for inspection (`cargo xtask audit --package`), into a scratch
//! folder: nothing is installed or registered, and member names are never trusted (absolute
//! paths and `..` are refused; links are recorded, not created).
//!
//! | Artifact | Read with |
//! |---|---|
//! | `.zip` (portable zip, Windows and macOS offline bundles) | the zip reader |
//! | `.tar.xz`, `.tar` (tarballs, sources, Linux offline bundle) | the tar reader |
//! | `.msi` | its tables (Directory, Component, File, Media, Binary) and embedded cabinets |
//! | `.deb` | the `ar` container and `data.tar.{xz,zst,gz}` |
//! | `.rpm` | the lead, both headers and the cpio payload (gzip, xz or zstd) |
//! | `.AppImage` | the ELF runtime, and the squashfs payload through `unsquashfs` (squashfs-tools) |
//! | OCI `.tar` | `manifest.json` and the layers in order, whiteouts applied |
//! | `.dmg` | `hdiutil attach -readonly` (macOS only) |
//!
//! A `.mst` transform holds no files.

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};

use super::naming::{Artifact, Bundle};
use crate::workspace::run;

/// A package's files on disk.
#[derive(Debug)]
pub struct Unpacked {
    /// The package's file tree.
    pub root: PathBuf,
    /// Symbolic links, as `(path, target)` relative to `root`.
    pub links: Vec<(String, String)>,
    /// What the reader learned besides the files (image configuration, MSI properties).
    pub notes: Vec<String>,
    mount: Option<Mount>,
}

impl Unpacked {
    fn new(root: PathBuf) -> Unpacked {
        Unpacked { root, links: Vec::new(), notes: Vec::new(), mount: None }
    }
}

/// A mounted disk image, detached on drop.
#[derive(Debug)]
struct Mount(PathBuf);

impl Drop for Mount {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil").arg("detach").arg(&self.0).arg("-quiet").status();
    }
}

/// Unpacks `file` (an `artifact`) below `into`, which must be empty or missing.
pub fn unpack(file: &Path, artifact: Artifact, into: &Path) -> Result<Unpacked> {
    std::fs::create_dir_all(into).with_context(|| format!("creating {}", into.display()))?;
    let root = into.join("root");
    std::fs::create_dir_all(&root)?;
    let mut unpacked = Unpacked::new(root.clone());
    let open = || std::fs::File::open(file).with_context(|| format!("opening {}", file.display()));
    match artifact {
        Artifact::PortableZip(_) | Artifact::OfflineBundle(Bundle::Windows | Bundle::MacOs) => {
            unzip(open()?, &root, &mut unpacked.links)?;
        }
        Artifact::MacOsTarball | Artifact::LinuxTarball(_) | Artifact::Source | Artifact::ThirdPartySource => {
            untar(lzma_rust2::XzReader::new(std::io::BufReader::new(open()?), true), &root, &mut unpacked.links)?;
        }
        Artifact::OfflineBundle(Bundle::Linux(_)) => {
            untar(std::io::BufReader::new(open()?), &root, &mut unpacked.links)?
        }
        Artifact::Msi(_) => unpacked.notes = unmsi(file, &root)?,
        Artifact::MachineTransform(_) => {
            let mut magic = [0u8; 8];
            open()?.read_exact(&mut magic).with_context(|| format!("reading {}", file.display()))?;
            ensure!(magic == OLE_MAGIC, "{} is not a Windows Installer transform", file.display());
        }
        Artifact::Deb(_) => undeb(open()?, &root, &mut unpacked.links)?,
        Artifact::Rpm(_) => unrpm(open()?, &root, &mut unpacked.links)?,
        Artifact::AppImage(_) => unappimage(file, &root)?,
        Artifact::OciImage(_) => unpacked.notes = unoci(file, into, &root, &mut unpacked.links)?,
        Artifact::Dmg => {
            ensure!(
                cfg!(target_os = "macos"),
                "{} is a disk image: it is checked on macOS, where hdiutil can mount it",
                file.display()
            );
            let mount = into.join("mount");
            std::fs::create_dir_all(&mount)?;
            run(Command::new("hdiutil")
                .args(["attach", "-nobrowse", "-readonly", "-noautoopen", "-noverify", "-mountpoint"])
                .arg(&mount)
                .arg(file)
                .stdout(std::process::Stdio::null()))?;
            unpacked.mount = Some(Mount(mount.clone()));
            unpacked.root = mount;
        }
    }
    Ok(unpacked)
}

const OLE_MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

/// `root` joined with an archive member name, or `None` for names that would leave `root`.
fn safe_join(root: &Path, member: &str) -> Option<PathBuf> {
    let member = member.replace('\\', "/");
    let member = member.trim_start_matches("./");
    if member.starts_with('/') {
        return None;
    }
    let mut out = root.to_path_buf();
    for part in Path::new(member).components() {
        match part {
            Component::Normal(name) => out.push(name),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (out != root).then_some(out)
}

fn write_member(root: &Path, name: &str, data: &mut dyn Read) -> Result<()> {
    let path = safe_join(root, name).with_context(|| format!("refusing the member name {name:?}"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut out = std::fs::File::create(&path).with_context(|| format!("creating {}", path.display()))?;
    std::io::copy(data, &mut out).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

fn relative(name: &str) -> String {
    name.replace('\\', "/").trim_start_matches("./").trim_start_matches('/').trim_end_matches('/').to_owned()
}

fn unzip(file: std::fs::File, root: &Path, links: &mut Vec<(String, String)>) -> Result<()> {
    let mut archive = zip::ZipArchive::new(std::io::BufReader::new(file)).context("reading the zip")?;
    for index in 0..archive.len() {
        let mut member = archive.by_index(index)?;
        let name = member.name()?.into_owned();
        if member.is_dir() {
            let dir = safe_join(root, &name).with_context(|| format!("refusing the member name {name:?}"))?;
            std::fs::create_dir_all(dir)?;
        } else if member.unix_mode().is_some_and(|m| m & 0o170_000 == 0o120_000) {
            let mut target = String::new();
            member.read_to_string(&mut target)?;
            links.push((relative(&name), target));
        } else {
            write_member(root, &name, &mut member)?;
        }
    }
    Ok(())
}

fn untar(reader: impl Read, root: &Path, links: &mut Vec<(String, String)>) -> Result<()> {
    let mut archive = tar::Archive::new(reader);
    for entry in archive.entries().context("reading the tar")? {
        let mut entry = entry.context("reading the tar")?;
        let name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        match entry.header().entry_type() {
            tar::EntryType::Regular | tar::EntryType::Continuous => write_member(root, &name, &mut entry)?,
            tar::EntryType::Directory => {
                if let Some(dir) = safe_join(root, &name) {
                    std::fs::create_dir_all(dir)?;
                }
            }
            tar::EntryType::Symlink | tar::EntryType::Link => {
                let target = entry.link_name()?.map(|t| t.to_string_lossy().into_owned()).unwrap_or_default();
                links.push((relative(&name), target));
            }
            _ => {}
        }
    }
    Ok(())
}

/// A decompressing reader chosen by the stream's magic number (gzip, xz, zstd, or none).
fn decompress<'a>(mut reader: impl Read + 'a) -> Result<Box<dyn Read + 'a>> {
    let mut magic = [0u8; 6];
    let mut filled = 0;
    while filled < magic.len() {
        let n = reader.read(&mut magic[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    let chained = std::io::Cursor::new(magic[..filled].to_vec()).chain(reader);
    Ok(match &magic[..filled] {
        [0x1f, 0x8b, ..] => Box::new(flate2::read::GzDecoder::new(chained)),
        [0xfd, b'7', b'z', b'X', b'Z', 0x00] => Box::new(lzma_rust2::XzReader::new(chained, true)),
        [0x28, 0xb5, 0x2f, 0xfd, ..] => Box::new(
            ruzstd::decoding::StreamingDecoder::new(chained).map_err(|e| anyhow::anyhow!("reading zstd data: {e}"))?,
        ),
        _ => Box::new(chained),
    })
}

fn undeb(file: std::fs::File, root: &Path, links: &mut Vec<(String, String)>) -> Result<()> {
    let mut archive = ar::Archive::new(std::io::BufReader::new(file));
    let mut members = Vec::new();
    while let Some(entry) = archive.next_entry() {
        let entry = entry.context("reading the .deb (ar) container")?;
        let name = String::from_utf8_lossy(entry.header().identifier()).into_owned();
        members.push(name.clone());
        if name.starts_with("data.tar") {
            return untar(decompress(entry)?, root, links);
        }
    }
    bail!("the .deb has no data.tar member (members: {})", members.join(", "))
}

/// RPM: a 96-byte lead, the signature header (padded to 8 bytes), the main header, then the
/// compressed cpio payload. The payload compressor is header tag 1125.
fn unrpm(mut file: std::fs::File, root: &Path, links: &mut Vec<(String, String)>) -> Result<()> {
    let mut lead = [0u8; 96];
    file.read_exact(&mut lead).context("reading the RPM lead")?;
    ensure!(lead[..4] == [0xed, 0xab, 0xee, 0xdb], "not an RPM package");
    let (signature_entries, signature_size) = rpm_header(&mut file, 96)?;
    let signature_end = 96 + 16 + signature_entries * 16 + signature_size;
    let main_start = signature_end.div_ceil(8) * 8;
    let (entries, size) = rpm_header(&mut file, main_start)?;
    let mut index = vec![0u8; usize::try_from(entries * 16)?];
    file.read_exact(&mut index)?;
    let mut store = vec![0u8; usize::try_from(size)?];
    file.read_exact(&mut store)?;
    let mut compressor = "gzip".to_owned();
    for entry in index.chunks_exact(16) {
        let field = |i: usize| u32::from_be_bytes([entry[i], entry[i + 1], entry[i + 2], entry[i + 3]]);
        if field(0) == 1125 && field(4) == 6 {
            let offset = field(8) as usize;
            let text = store.get(offset..).context("RPM payload compressor outside the header")?;
            let end = text.iter().position(|&b| b == 0).unwrap_or(text.len());
            compressor = String::from_utf8_lossy(&text[..end]).into_owned();
        }
    }
    let payload_start = main_start + 16 + entries * 16 + size;
    file.seek(SeekFrom::Start(payload_start))?;
    let reader = std::io::BufReader::new(file);
    match compressor.as_str() {
        "gzip" | "xz" | "zstd" => cpio(decompress(reader)?, root, links),
        other => bail!("the RPM payload is compressed with {other}; packages are read when they use gzip, xz or zstd"),
    }
}

/// Reads a header structure's counts at `offset`: (index entries, data size), leaving the file
/// at the index.
fn rpm_header(file: &mut std::fs::File, offset: u64) -> Result<(u64, u64)> {
    file.seek(SeekFrom::Start(offset))?;
    let mut intro = [0u8; 16];
    file.read_exact(&mut intro).context("reading an RPM header")?;
    ensure!(intro[..4] == [0x8e, 0xad, 0xe8, 0x01], "corrupt RPM header at byte {offset}");
    let entries = u32::from_be_bytes([intro[8], intro[9], intro[10], intro[11]]);
    let size = u32::from_be_bytes([intro[12], intro[13], intro[14], intro[15]]);
    Ok((u64::from(entries), u64::from(size)))
}

/// A `newc` cpio archive (what rpm writes).
fn cpio(mut reader: impl Read, root: &Path, links: &mut Vec<(String, String)>) -> Result<()> {
    let mut position = 0u64;
    loop {
        let mut header = [0u8; 110];
        reader.read_exact(&mut header).context("reading a cpio header")?;
        position += 110;
        ensure!(&header[..5] == b"07070" && matches!(header[5], b'1' | b'2'), "not a newc cpio archive");
        let field = |i: usize| -> Result<u64> {
            let text = std::str::from_utf8(&header[6 + i * 8..14 + i * 8])?;
            Ok(u64::from_str_radix(text, 16)?)
        };
        let (mode, size, name_size) = (field(1)?, field(6)?, field(11)?);
        let mut name = vec![0u8; usize::try_from(name_size)?];
        reader.read_exact(&mut name)?;
        position += name_size;
        skip(&mut reader, &mut position, 4)?;
        let name = String::from_utf8_lossy(name.strip_suffix(&[0]).unwrap_or(&name)).into_owned();
        if name == "TRAILER!!!" {
            return Ok(());
        }
        let mut data = (&mut reader).take(size);
        match mode & 0o170_000 {
            0o100_000 => write_member(root, &name, &mut data)?,
            0o040_000 => {
                if let Some(dir) = safe_join(root, &name) {
                    std::fs::create_dir_all(dir)?;
                }
            }
            0o120_000 => {
                let mut target = String::new();
                data.read_to_string(&mut target)?;
                links.push((relative(&name), target));
            }
            _ => {}
        }
        std::io::copy(&mut data, &mut std::io::sink())?;
        position += size;
        skip(&mut reader, &mut position, 4)?;
    }
}

/// Skips to the next multiple of `align`.
fn skip(reader: &mut impl Read, position: &mut u64, align: u64) -> Result<()> {
    let pad = (align - *position % align) % align;
    std::io::copy(&mut reader.take(pad), &mut std::io::sink())?;
    *position += pad;
    Ok(())
}

/// The AppImage runtime (an ELF executable) is copied to `AppImage-runtime`; the squashfs
/// payload that follows it is extracted by `unsquashfs` into `squashfs-root/`.
fn unappimage(file: &Path, root: &Path) -> Result<()> {
    let data = std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    let offset = elf_end(&data).context("the AppImage does not start with an ELF runtime")?;
    ensure!(
        data.get(offset..offset + 4) == Some(b"hsqs".as_slice()),
        "no squashfs payload after the AppImage runtime (byte {offset})"
    );
    std::fs::write(root.join("AppImage-runtime"), &data[..offset])?;
    let mut unsquashfs = Command::new("unsquashfs");
    unsquashfs
        .args(["-no-xattrs", "-quiet", "-o", &offset.to_string(), "-d"])
        .arg(root.join("squashfs-root"))
        .arg(file);
    unsquashfs.stdout(std::process::Stdio::null());
    run(&mut unsquashfs).context("extracting the AppImage payload needs unsquashfs (squashfs-tools) on PATH")
}

/// Where an ELF file's last header or segment ends: the AppImage payload offset.
fn elf_end(data: &[u8]) -> Option<usize> {
    if data.get(..4)? != b"\x7fELF" || data.get(4)? != &2 || data.get(5)? != &1 {
        return None;
    }
    let u16_at = |at: usize| Some(u16::from_le_bytes(data.get(at..at + 2)?.try_into().ok()?) as u64);
    let u64_at = |at: usize| Some(u64::from_le_bytes(data.get(at..at + 8)?.try_into().ok()?));
    let (phoff, shoff) = (u64_at(0x20)?, u64_at(0x28)?);
    let (phentsize, phnum, shentsize, shnum) = (u16_at(0x36)?, u16_at(0x38)?, u16_at(0x3a)?, u16_at(0x3c)?);
    let mut end = shoff + shentsize * shnum;
    for i in 0..phnum {
        let header = (phoff + i * phentsize) as usize;
        end = end.max(u64_at(header + 8)? + u64_at(header + 32)?);
    }
    usize::try_from(end).ok()
}

/// MSI: every file of the File table at its install path (Directory table, target names),
/// extracted from the cabinets the Media table names, plus the Binary table's streams (custom
/// action DLLs) under `msi-binary/`.
fn unmsi(file: &Path, root: &Path) -> Result<Vec<String>> {
    let mut package =
        msi::open(file).with_context(|| format!("opening {} as a Windows Installer package", file.display()))?;
    let rows = |package: &mut msi::Package<std::fs::File>, table: &str| -> Result<Vec<msi::Row>> {
        if !package.has_table(table) {
            return Ok(Vec::new());
        }
        Ok(package
            .select_rows(msi::Select::table(table))
            .with_context(|| format!("reading the {table} table"))?
            .collect())
    };
    let text = |row: &msi::Row, column: &str| row[column].as_str().map(str::to_owned);

    let mut directories: BTreeMap<String, (Option<String>, String)> = BTreeMap::new();
    for row in rows(&mut package, "Directory")? {
        let id = text(&row, "Directory").context("a Directory row without a key")?;
        directories.insert(id, (text(&row, "Directory_Parent"), text(&row, "DefaultDir").unwrap_or_default()));
    }
    let mut components: BTreeMap<String, String> = BTreeMap::new();
    for row in rows(&mut package, "Component")? {
        if let (Some(id), Some(dir)) = (text(&row, "Component"), text(&row, "Directory_")) {
            components.insert(id, dir);
        }
    }
    // File key → install path.
    let mut targets: BTreeMap<String, String> = BTreeMap::new();
    for row in rows(&mut package, "File")? {
        let key = text(&row, "File").context("a File row without a key")?;
        let component = text(&row, "Component_").unwrap_or_default();
        let dir = components.get(&component).with_context(|| format!("file {key} names an unknown component"))?;
        let name = long_name(&text(&row, "FileName").unwrap_or_default());
        let dir = directory_path(&directories, dir, 0)?;
        targets.insert(key, if dir.is_empty() { name } else { format!("{dir}/{name}") });
    }

    let mut extracted = 0usize;
    for row in rows(&mut package, "Media")? {
        let Some(cabinet) = text(&row, "Cabinet").filter(|c| !c.is_empty()) else { continue };
        let bytes = match cabinet.strip_prefix('#') {
            Some(stream) => {
                let mut data = Vec::new();
                package
                    .read_stream(stream)
                    .with_context(|| format!("opening the cabinet stream {stream}"))?
                    .read_to_end(&mut data)?;
                data
            }
            None => {
                let external = file.with_file_name(&cabinet);
                std::fs::read(&external)
                    .with_context(|| format!("reading the external cabinet {}", external.display()))?
            }
        };
        let mut cab =
            cab::Cabinet::new(std::io::Cursor::new(bytes)).with_context(|| format!("reading cabinet {cabinet}"))?;
        let names: Vec<String> = cab
            .folder_entries()
            .flat_map(|f| f.file_entries().map(|e| e.name().to_owned()).collect::<Vec<_>>())
            .collect();
        for name in names {
            let target = targets
                .remove(&name)
                .with_context(|| format!("cabinet {cabinet} holds {name}, which no File row names"))?;
            let mut reader =
                cab.read_file(&name).with_context(|| format!("extracting {name} from cabinet {cabinet}"))?;
            write_member(root, &target, &mut reader)?;
            extracted += 1;
        }
    }
    if !targets.is_empty() {
        bail!(
            "the MSI lists files that no cabinet holds: {}",
            targets.values().take(5).cloned().collect::<Vec<_>>().join(", ")
        );
    }

    let binaries: Vec<String> = rows(&mut package, "Binary")?.iter().filter_map(|r| text(r, "Name")).collect();
    for name in &binaries {
        let mut data = Vec::new();
        package
            .read_stream(&format!("Binary.{name}"))
            .with_context(|| format!("reading the Binary table entry {name}"))?
            .read_to_end(&mut data)?;
        write_member(root, &format!("msi-binary/{name}"), &mut data.as_slice())?;
    }

    let mut notes = vec![format!("{extracted} files in cabinets, {} Binary table entries", binaries.len())];
    for row in rows(&mut package, "Property")? {
        if let (Some(name), Some(value)) = (text(&row, "Property"), text(&row, "Value"))
            && matches!(
                name.as_str(),
                "ProductVersion" | "Manufacturer" | "UpgradeCode" | "ALLUSERS" | "MSIINSTALLPERUSER"
            )
        {
            notes.push(format!("{name}={value}"));
        }
    }
    let summary = package.summary_info();
    if let Some(arch) = summary.arch() {
        notes.push(format!("platform {arch}"));
    }
    Ok(notes)
}

/// `short|long` → `long`; `target:source` → `target`.
fn long_name(value: &str) -> String {
    let target = value.split(':').next().unwrap_or(value);
    target.rsplit('|').next().unwrap_or(target).to_owned()
}

fn directory_path(directories: &BTreeMap<String, (Option<String>, String)>, id: &str, depth: usize) -> Result<String> {
    ensure!(depth < 64, "the MSI Directory table has a cycle at {id}");
    let (parent, default_dir) = directories.get(id).with_context(|| format!("unknown MSI directory {id}"))?;
    let parent = parent.as_deref().filter(|p| !p.is_empty() && *p != id);
    let Some(parent) = parent else { return Ok(String::new()) };
    let base = directory_path(directories, parent, depth + 1)?;
    let name = long_name(default_dir);
    Ok(match (base.is_empty(), name.as_str()) {
        (_, "." | "") => base,
        (true, _) => name,
        (false, _) => format!("{base}/{name}"),
    })
}

/// A docker-archive: `manifest.json` names the layers, applied in order with OCI whiteouts.
fn unoci(file: &Path, into: &Path, rootfs: &Path, links: &mut Vec<(String, String)>) -> Result<Vec<String>> {
    let archive_dir = into.join("archive");
    let mut ignored = Vec::new();
    untar(std::io::BufReader::new(std::fs::File::open(file)?), &archive_dir, &mut ignored)?;
    let manifest_path = archive_dir.join("manifest.json");
    let manifest: serde_json::Value = serde_json::from_slice(
        &std::fs::read(&manifest_path).context("the image archive has no manifest.json (not a docker-archive)")?,
    )?;
    let image = manifest.get(0).context("manifest.json lists no image")?;
    let mut notes = Vec::new();
    if let Some(tags) = image["RepoTags"].as_array() {
        notes.push(format!("tags {}", tags.iter().filter_map(|t| t.as_str()).collect::<Vec<_>>().join(", ")));
    }
    if let Some(config) = image["Config"].as_str().and_then(|c| safe_join(&archive_dir, c)) {
        let config: serde_json::Value = serde_json::from_slice(&std::fs::read(&config)?)?;
        let c = &config["config"];
        notes.push(format!(
            "entrypoint {} cmd {} user {} platform {}/{}",
            c["Entrypoint"],
            c["Cmd"],
            c["User"],
            config["os"].as_str().unwrap_or("?"),
            config["architecture"].as_str().unwrap_or("?")
        ));
    }
    for layer in image["Layers"].as_array().context("manifest.json lists no layers")? {
        let layer =
            layer.as_str().and_then(|l| safe_join(&archive_dir, l)).context("a layer path leaves the archive")?;
        apply_layer(decompress(std::io::BufReader::new(std::fs::File::open(&layer)?))?, rootfs, links)?;
    }
    Ok(notes)
}

fn apply_layer(reader: impl Read, rootfs: &Path, links: &mut Vec<(String, String)>) -> Result<()> {
    let mut archive = tar::Archive::new(reader);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let name = relative(&String::from_utf8_lossy(&entry.path_bytes()));
        let (dir, base) = name.rsplit_once('/').unwrap_or(("", name.as_str()));
        if base == ".wh..wh..opq" {
            if let Some(dir) = safe_join(rootfs, dir) {
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir)?;
            }
            continue;
        }
        if let Some(hidden) = base.strip_prefix(".wh.") {
            let gone = if dir.is_empty() { hidden.to_owned() } else { format!("{dir}/{hidden}") };
            if let Some(path) = safe_join(rootfs, &gone) {
                let _ = std::fs::remove_dir_all(&path);
                let _ = std::fs::remove_file(&path);
            }
            links.retain(|(link, _)| *link != gone);
            continue;
        }
        match entry.header().entry_type() {
            tar::EntryType::Regular | tar::EntryType::Continuous => write_member(rootfs, &name, &mut entry)?,
            tar::EntryType::Directory => {
                if let Some(dir) = safe_join(rootfs, &name) {
                    std::fs::create_dir_all(dir)?;
                }
            }
            tar::EntryType::Symlink | tar::EntryType::Link => {
                let target = entry.link_name()?.map(|t| t.to_string_lossy().into_owned()).unwrap_or_default();
                links.retain(|(link, _)| *link != name);
                links.push((name, target));
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package::archive::{Entry, MODE_EXECUTABLE, MODE_FILE, write_tar};

    #[test]
    fn member_names_never_leave_the_folder() {
        let root = Path::new("/r");
        assert_eq!(safe_join(root, "./usr/lib/lighter/lighter"), Some(root.join("usr/lib/lighter/lighter")));
        assert_eq!(safe_join(root, "a\\b.txt"), Some(root.join("a").join("b.txt")));
        for bad in ["../x", "a/../../x", "/etc/passwd", "", "./"] {
            assert_eq!(safe_join(root, bad), None, "{bad}");
        }
    }

    #[test]
    fn msi_names_resolve_to_install_paths() {
        assert_eq!(long_name("LIGHTE~1.EXE|lighter.exe"), "lighter.exe");
        assert_eq!(long_name("PFiles:Source"), "PFiles");
        let mut dirs = BTreeMap::new();
        dirs.insert("TARGETDIR".to_owned(), (None, "SourceDir".to_owned()));
        dirs.insert("ProgramFiles64Folder".to_owned(), (Some("TARGETDIR".to_owned()), "PFiles64".to_owned()));
        dirs.insert("INSTALLFOLDER".to_owned(), (Some("ProgramFiles64Folder".to_owned()), "Lighter".to_owned()));
        dirs.insert("tools".to_owned(), (Some("INSTALLFOLDER".to_owned()), "tools".to_owned()));
        dirs.insert("same".to_owned(), (Some("tools".to_owned()), ".".to_owned()));
        assert_eq!(directory_path(&dirs, "same", 0).unwrap(), "PFiles64/Lighter/tools");
        dirs.insert("loop".to_owned(), (Some("loop2".to_owned()), "a".to_owned()));
        dirs.insert("loop2".to_owned(), (Some("loop".to_owned()), "b".to_owned()));
        assert!(directory_path(&dirs, "loop", 0).is_err());
    }

    fn sample_tar() -> Vec<u8> {
        write_tar(
            Vec::new(),
            vec![
                Entry::dir("usr"),
                Entry::bytes("usr/lib/lighter/lighter", b"elf".to_vec(), MODE_EXECUTABLE),
                Entry::bytes("usr/share/doc/copyright", b"text".to_vec(), MODE_FILE),
                Entry::symlink("usr/bin/lighter", "../lib/lighter/lighter"),
            ],
            0,
        )
        .unwrap()
    }

    #[test]
    fn debs_unpack_their_data_member() {
        let root = crate::testutil::dir("contents-deb");
        let mut xz = crate::package::archive::xz(Vec::new()).unwrap();
        std::io::Write::write_all(&mut xz, &sample_tar()).unwrap();
        let data = xz.finish().unwrap();
        let mut deb = ar::Builder::new(Vec::new());
        deb.append(&ar::Header::new(b"debian-binary".to_vec(), 4), b"2.0\n".as_slice()).unwrap();
        deb.append(&ar::Header::new(b"control.tar.xz".to_vec(), 0), [].as_slice()).unwrap();
        deb.append(&ar::Header::new(b"data.tar.xz".to_vec(), data.len() as u64), data.as_slice()).unwrap();
        let file = root.join("lighter-app_1.0.0-1_amd64.deb");
        std::fs::write(&file, deb.into_inner().unwrap()).unwrap();
        let unpacked = unpack(&file, Artifact::Deb(crate::package::Arch::X86_64), &root.join("out")).unwrap();
        assert_eq!(std::fs::read(unpacked.root.join("usr/lib/lighter/lighter")).unwrap(), b"elf");
        assert_eq!(unpacked.links, [("usr/bin/lighter".to_owned(), "../lib/lighter/lighter".to_owned())]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A newc cpio member.
    fn cpio_member(out: &mut Vec<u8>, name: &str, mode: u32, data: &[u8]) {
        let name_size = name.len() + 1;
        out.extend(
            format!(
                "070701{:08x}{mode:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{name_size:08x}{:08x}",
                1,
                0,
                0,
                1,
                0,
                data.len(),
                0,
                0,
                0,
                0,
                0
            )
            .as_bytes(),
        );
        out.extend(name.as_bytes());
        out.push(0);
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
        out.extend(data);
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
    }

    fn rpm_header(tags: &[(u32, u32, Vec<u8>)]) -> Vec<u8> {
        let mut index: Vec<u8> = Vec::new();
        let mut store: Vec<u8> = Vec::new();
        for (tag, kind, data) in tags {
            for v in [*tag, *kind, store.len() as u32, 1] {
                index.extend(v.to_be_bytes());
            }
            store.extend(data);
        }
        let mut out = vec![0x8e, 0xad, 0xe8, 0x01, 0, 0, 0, 0];
        out.extend((tags.len() as u32).to_be_bytes());
        out.extend((store.len() as u32).to_be_bytes());
        out.extend(index);
        out.extend(store);
        out
    }

    #[test]
    fn rpms_unpack_their_cpio_payload() {
        let root = crate::testutil::dir("contents-rpm");
        let mut payload = Vec::new();
        cpio_member(&mut payload, "./usr/lib/lighter", 0o040_755, b"");
        cpio_member(&mut payload, "./usr/lib/lighter/lighter", 0o100_755, b"elf binary");
        cpio_member(&mut payload, "./usr/bin/lighter", 0o120_777, b"../lib/lighter/lighter");
        cpio_member(&mut payload, "TRAILER!!!", 0, b"");
        let mut xz = crate::package::archive::xz(Vec::new()).unwrap();
        std::io::Write::write_all(&mut xz, &payload).unwrap();
        let payload = xz.finish().unwrap();

        let mut rpm = vec![0xed, 0xab, 0xee, 0xdb];
        rpm.resize(96, 0);
        rpm.extend(rpm_header(&[(1000, 7, vec![1, 2, 3])]));
        while !rpm.len().is_multiple_of(8) {
            rpm.push(0);
        }
        rpm.extend(rpm_header(&[(1000, 6, b"lighter-app\0".to_vec()), (1125, 6, b"xz\0".to_vec())]));
        rpm.extend(payload);
        let file = root.join("lighter-app-1.0.0-1.x86_64.rpm");
        std::fs::write(&file, rpm).unwrap();
        let unpacked = unpack(&file, Artifact::Rpm(crate::package::Arch::X86_64), &root.join("out")).unwrap();
        assert_eq!(std::fs::read(unpacked.root.join("usr/lib/lighter/lighter")).unwrap(), b"elf binary");
        assert_eq!(unpacked.links, [("usr/bin/lighter".to_owned(), "../lib/lighter/lighter".to_owned())]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn oci_layers_apply_in_order_with_whiteouts() {
        let root = crate::testutil::dir("contents-oci");
        let base = write_tar(
            Vec::new(),
            vec![
                Entry::bytes("etc/os-release", b"debian".to_vec(), MODE_FILE),
                Entry::bytes("tmp/old", b"x".to_vec(), MODE_FILE),
            ],
            0,
        )
        .unwrap();
        let ours = write_tar(
            Vec::new(),
            vec![
                Entry::bytes("opt/lighter/lighter", b"elf".to_vec(), MODE_EXECUTABLE),
                Entry::bytes("tmp/.wh.old", Vec::new(), MODE_FILE),
            ],
            0,
        )
        .unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, &ours).unwrap();
        let ours = gz.finish().unwrap();
        let manifest = serde_json::json!([{ "Config": "config.json", "RepoTags": ["localhost/lighter:1.0.0"], "Layers": ["base.tar", "ours.tar.gz"] }]);
        let config = serde_json::json!({ "os": "linux", "architecture": "amd64", "config": { "User": "nonroot", "Entrypoint": ["/opt/lighter/lighter"] } });
        let image = write_tar(
            Vec::new(),
            vec![
                Entry::bytes("manifest.json", manifest.to_string(), MODE_FILE),
                Entry::bytes("config.json", config.to_string(), MODE_FILE),
                Entry::bytes("base.tar", base, MODE_FILE),
                Entry::bytes("ours.tar.gz", ours, MODE_FILE),
            ],
            0,
        )
        .unwrap();
        let file = root.join("lighter-1.0.0-oci-amd64.tar");
        std::fs::write(&file, image).unwrap();
        let unpacked = unpack(&file, Artifact::OciImage(crate::package::Arch::X86_64), &root.join("out")).unwrap();
        assert_eq!(std::fs::read(unpacked.root.join("opt/lighter/lighter")).unwrap(), b"elf");
        assert!(unpacked.root.join("etc/os-release").is_file());
        assert!(!unpacked.root.join("tmp/old").exists(), "the whiteout removed it");
        assert!(
            unpacked.notes.iter().any(|n| n.contains("nonroot") && n.contains("linux/amd64")),
            "{:?}",
            unpacked.notes
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_appimage_payload_starts_where_the_elf_ends() {
        let mut elf = vec![0u8; 0x40];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        elf[0x20..0x28].copy_from_slice(&0x40u64.to_le_bytes()); // phoff
        elf[0x28..0x30].copy_from_slice(&0x1000u64.to_le_bytes()); // shoff
        elf[0x36..0x38].copy_from_slice(&56u16.to_le_bytes());
        elf[0x38..0x3a].copy_from_slice(&1u16.to_le_bytes());
        elf[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes());
        elf[0x3c..0x3e].copy_from_slice(&3u16.to_le_bytes());
        let mut phdr = vec![0u8; 56];
        phdr[8..16].copy_from_slice(&0u64.to_le_bytes());
        phdr[32..40].copy_from_slice(&0x800u64.to_le_bytes());
        elf.extend(phdr);
        assert_eq!(elf_end(&elf), Some(0x1000 + 64 * 3));
        assert_eq!(elf_end(b"MZ"), None);
    }
}
