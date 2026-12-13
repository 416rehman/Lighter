//! The on-disk layout MakeAppx packs into the sparse package: `AppxManifest.xml` plus the
//! logo assets it references.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::assets::{LOGO_SCALES, LOGOS};
use crate::manifest::{ManifestError, SparseManifest};

/// Files written by [`write_layout`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageLayout {
    pub root: PathBuf,
    pub manifest: PathBuf,
    pub assets: Vec<PathBuf>,
}

#[derive(Debug, thiserror::Error)]
pub enum LayoutError {
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    #[error("cannot write {}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
}

/// Writes `AppxManifest.xml` and every logo (all scales) under `root`, creating it if needed.
/// The same `Assets\` tree must also be installed next to the DLL: for a package with an
/// external location, Windows resolves the `Logo` path inside the install directory.
pub fn write_layout(root: &Path, manifest: &SparseManifest) -> Result<PackageLayout, LayoutError> {
    manifest.validate()?;
    let io_err = |path: &Path| {
        let path = path.to_path_buf();
        move |source| LayoutError::Io { path, source }
    };
    let assets_dir = root.join("Assets");
    fs::create_dir_all(&assets_dir).map_err(io_err(&assets_dir))?;
    let manifest_path = root.join("AppxManifest.xml");
    fs::write(&manifest_path, manifest.to_xml()).map_err(io_err(&manifest_path))?;
    let mut assets = Vec::new();
    for logo in LOGOS {
        for scale in LOGO_SCALES {
            let path = logo.file_name(scale).split('\\').fold(root.to_path_buf(), |p, part| p.join(part));
            fs::write(&path, logo.render_png(scale)).map_err(io_err(&path))?;
            assets.push(path);
        }
    }
    Ok(PackageLayout { root: root.to_path_buf(), manifest: manifest_path, assets })
}

/// `file:///` URI for an absolute Windows path, percent-encoded as `Windows.Foundation.Uri` and
/// the deployment APIs expect. Handles drive paths, UNC shares and `\\?\` extended paths.
pub fn file_uri(path: &str) -> String {
    let path = if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(local) = path.strip_prefix(r"\\?\") {
        local.to_owned()
    } else {
        path.to_owned()
    };
    let (prefix, rest) = match path.strip_prefix(r"\\") {
        Some(share) => ("file://", share.to_owned()),
        None => ("file:///", path),
    };
    let mut uri = String::with_capacity(prefix.len() + rest.len() * 3);
    uri.push_str(prefix);
    for (i, byte) in rest.bytes().enumerate() {
        match byte {
            b'\\' | b'/' => uri.push('/'),
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => uri.push(byte as char),
            // Only the drive letter's colon stays literal.
            b':' if i == 1 && prefix == "file:///" => uri.push(':'),
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::PackageVersion;

    #[test]
    fn layout_contains_manifest_and_every_logo() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = SparseManifest::new("CN=Lighter Test", PackageVersion([1, 0, 0, 0]));
        let layout = write_layout(dir.path(), &manifest).unwrap();
        assert_eq!(fs::read_to_string(&layout.manifest).unwrap(), manifest.to_xml());
        assert_eq!(layout.assets.len(), LOGOS.len() * LOGO_SCALES.len());
        for asset in &layout.assets {
            let bytes = fs::read(asset).unwrap();
            assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "{}", asset.display());
        }
        // Every path the manifest references exists in the layout.
        let xml = manifest.to_xml();
        let doc = roxmltree::Document::parse(&xml).unwrap();
        for node in doc.descendants() {
            for attr in node.attributes() {
                if attr.value().starts_with(r"Assets\") {
                    assert!(dir.path().join(attr.value().replace('\\', "/")).exists(), "{}", attr.value());
                }
            }
            if node.tag_name().name() == "Logo" {
                assert!(dir.path().join(node.text().unwrap().replace('\\', "/")).exists());
            }
        }
    }

    #[test]
    fn invalid_manifest_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = SparseManifest::new("nope", PackageVersion([1, 0, 0, 0]));
        assert!(matches!(write_layout(&dir.path().join("x"), &manifest), Err(LayoutError::Manifest(_))));
        assert!(!dir.path().join("x").exists());
    }

    #[test]
    fn file_uris() {
        assert_eq!(file_uri(r"C:\Program Files\Lighter"), "file:///C:/Program%20Files/Lighter");
        assert_eq!(file_uri(r"C:\a\Lighter.ShellExtension.msix"), "file:///C:/a/Lighter.ShellExtension.msix");
        assert_eq!(file_uri(r"\\?\C:\x#y\é"), "file:///C:/x%23y/%C3%A9");
        assert_eq!(file_uri(r"\\server\share\dir"), "file://server/share/dir");
        assert_eq!(file_uri(r"\\?\UNC\server\share\a:b"), "file://server/share/a%3Ab");
    }
}
