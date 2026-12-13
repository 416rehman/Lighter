//! `Lighter-<ver>-<arch>-portable.zip`: the MSI payload at the
//! zip's root, `README-PORTABLE.txt`, and the `channel` file that tells `lighter update` how
//! this copy was installed.

use std::io::BufWriter;

use anyhow::{Context, Result};

use super::payload::Payload;
use crate::package::archive::{self, Entry, MODE_FILE};
use crate::package::{CHANNEL_FILE, Channel, Output, sbom};

pub const README: &str = "README-PORTABLE.txt";

pub fn build(payload: &Payload, output: Output, mtime: u64) -> Result<()> {
    let mut entries: Vec<Entry> =
        payload.files.iter().map(|file| Entry::file(file.clone(), payload.path(file), MODE_FILE)).collect();
    entries.push(Entry::bytes(README, readme().replace('\n', "\r\n"), MODE_FILE));
    entries.push(Entry::bytes(CHANNEL_FILE, format!("{}\n", Channel::Zip.as_str()), MODE_FILE));
    let file = std::fs::File::create(output.part()).with_context(|| format!("creating {}", output.part().display()))?;
    let writer = archive::write_zip(BufWriter::new(file), entries, mtime, false)?;
    writer.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    output.finish(&sbom::Contents { dists: vec![&payload.dist], components: Vec::new() })?;
    Ok(())
}

/// What to do with the folder, in the order a person needs it.
pub fn readme() -> String {
    "Lighter, portable\n\
     =================\n\
     \n\
     This folder is a complete copy of Lighter that runs from wherever you put it. Nothing is\n\
     registered on this PC when you use the portable edition.\n\
     \n\
     Before you extract\n\
     \x20 Windows marks downloaded files, and every program in this folder would ask again. Unblock\n\
     \x20 the zip first: right-click it > Properties > Unblock, or in PowerShell\n\
     \x20   Unblock-File .\\Lighter-*-portable.zip\n\
     \n\
     Start\n\
     \x20 lighter-app.exe  opens the app.\n\
     \x20 lighter.exe      is the command line, for example: lighter.exe photo.png\n\
     \n\
     File Explorer\n\
     \x20 The portable edition does not add a context menu. The Windows installer adds it\n\
     \x20 automatically for supported files and folders. On Windows 11, look under Show more\n\
     \x20 options if the main menu does not include it.\n\
     \n\
     Use `lighter` in any terminal\n\
     \x20 To add this folder to your user PATH, search Start for Environment Variables.\n\
     \x20 Under User variables select Path, then Edit > New. Paste the full folder path,\n\
     \x20 close the dialogs with OK and open a new terminal. Keep the existing entries.\n\
     \n\
     Update\n\
     \x20 Close Lighter before replacing or moving the folder. Keep all its files together.\n\
     \x20 `lighter update` shows where to download it.\n\
     \n\
     Licenses\n\
     \x20 LICENSE-MIT, LICENSE-APACHE, THIRD_PARTY_NOTICES.txt and the licenses folder.\n"
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_readme_covers_the_portable_lifecycle() {
        let text = readme();
        assert!(!text.contains("shell install") && !text.contains("shell uninstall"));
        for needle in ["Unblock-File", "does not add a context menu", "Windows installer", "user PATH", "Close Lighter"]
        {
            assert!(text.contains(needle), "{needle}");
        }
        assert!(text.lines().all(|l| l.len() <= 96), "lines stay readable in Notepad");
    }

    #[test]
    fn the_zip_holds_the_payload_readme_and_channel() {
        let dir = crate::testutil::dir("windows-portable");
        let dist = dir.join("dist");
        std::fs::create_dir_all(dist.join("tools/qpdf")).unwrap();
        std::fs::create_dir_all(dist.join("sbom")).unwrap();
        std::fs::write(
            dist.join("sbom/lighter.cdx.json"),
            r#"{"metadata":{"component":{"type":"application","bom-ref":"lighter","name":"lighter"}}}"#,
        )
        .unwrap();
        std::fs::write(dist.join("lighter.exe"), b"MZ").unwrap();
        std::fs::write(dist.join("tools/qpdf/qpdf.exe"), b"MZ").unwrap();
        let payload = Payload { dist: dist.clone(), files: vec!["lighter.exe".into(), "tools/qpdf/qpdf.exe".into()] };
        let version = crate::package::Version::parse("1.0.0").unwrap();
        let artifact = crate::package::Artifact::PortableZip(crate::package::Arch::X86_64);
        let output = Output::create_in(&dir.join("out"), artifact, version).unwrap();
        build(&payload, output, 1_700_000_000).unwrap();
        let zip = dir.join("out").join(artifact.file_name(&version));
        let mut archive = zip::ZipArchive::new(std::fs::File::open(&zip).unwrap()).unwrap();
        let mut names: Vec<String> = archive.file_names().map(|name| name.unwrap().into_owned()).collect();
        names.sort();
        assert_eq!(names, ["README-PORTABLE.txt", "channel", "lighter.exe", "tools/qpdf/qpdf.exe"]);
        let mut channel = String::new();
        std::io::Read::read_to_string(&mut archive.by_name("channel").unwrap(), &mut channel).unwrap();
        assert_eq!(channel, "zip\n");
        assert!(crate::package::sbom::path_for(&zip).is_file());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
