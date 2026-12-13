//! Which selected items Lighter can take: files and folders on this machine. Remote locations
//! (SFTP, SMB, WebDAV, other hosts) and virtual ones (Trash, Network) are left out, so a mixed
//! selection hands over just its local part; a selection with nothing local shows no menu.

use std::path::PathBuf;

use crate::uri::{self, FileUri};

/// The local path of one selected item, from its URI and, when that is not a `file:` URI, its
/// activation URI: items in Recent or Starred are listed under their own scheme but stand for
/// a real file. A `file:` URI is final; its activation URI is never consulted.
pub(crate) fn local_path(uri: Option<&[u8]>, activation_uri: impl FnOnce() -> Option<Vec<u8>>) -> Option<PathBuf> {
    match uri.map(uri::parse) {
        Some(FileUri::Local(path)) => Some(path),
        Some(FileUri::Remote | FileUri::Invalid) => None,
        Some(FileUri::OtherScheme) | None => match uri::parse(&activation_uri()?) {
            FileUri::Local(path) => Some(path),
            _ => None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(uri: Option<&str>, activation: Option<&str>) -> Option<PathBuf> {
        local_path(uri.map(str::as_bytes), || activation.map(|a| a.as_bytes().to_vec()))
    }

    #[test]
    fn local_files_and_folders_resolve_without_the_activation_uri() {
        let path = local_path(Some(b"file:///home/ana/Pictures"), || panic!("activation URI read for a file: URI"));
        assert_eq!(path, Some(PathBuf::from("/home/ana/Pictures")));
    }

    #[test]
    fn recent_and_starred_items_resolve_through_their_target() {
        assert_eq!(resolve(Some("recent:///5f1c"), Some("file:///home/ana/a.pdf")), Some("/home/ana/a.pdf".into()));
        assert_eq!(resolve(None, Some("file:///home/ana/b.pdf")), Some("/home/ana/b.pdf".into()));
    }

    #[test]
    fn remote_and_virtual_items_are_skipped() {
        assert_eq!(resolve(Some("sftp://host/home/a.png"), Some("sftp://host/home/a.png")), None);
        assert_eq!(resolve(Some("trash:///a.png"), Some("trash:///a.png")), None);
        assert_eq!(resolve(Some("network:///"), None), None);
        assert_eq!(resolve(Some("file://nas/share/a.png"), Some("file:///never/used")), None);
        assert_eq!(resolve(Some("file:///bad#uri"), Some("file:///never/used")), None);
        assert_eq!(resolve(None, None), None);
    }
}
