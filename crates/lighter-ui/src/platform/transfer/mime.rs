//! What X11 and Wayland transfers offer and accept: the types files and images travel as, and
//! the order a read tries an owner's types in.

use std::path::PathBuf;
use std::sync::Arc;

use super::{ClipboardContent, ClipboardImage, ImageFormat, dib, uri};

pub const URI_LIST: &str = "text/uri-list";
pub const GNOME_COPIED_FILES: &str = "x-special/gnome-copied-files";
pub const TEXT_UTF8: &str = "text/plain;charset=utf-8";
/// The X11 name for UTF-8 text (Wayland uses the MIME type only).
pub const UTF8_STRING: &str = "UTF8_STRING";
pub const TEXT_TYPES: &[&str] =
    &["image/svg+xml", "application/json", "application/xml", "text/xml", TEXT_UTF8, UTF8_STRING, "text/plain"];
const BMP: [&str; 3] = ["image/bmp", "image/x-bmp", "image/x-MS-bmp"];

/// Bytes offered under each type, in the owner's order of preference.
#[derive(Clone, Debug, Default)]
pub struct Offer {
    entries: Vec<(&'static str, Arc<[u8]>)>,
}

impl Offer {
    /// Files for the clipboard: a URI list (every file manager, browsers, terminals), GNOME's
    /// list (Nautilus pastes it as a copy) and the paths as text. `x11` adds `UTF8_STRING`.
    pub fn files(paths: &[PathBuf], x11: bool) -> Offer {
        let text: Arc<[u8]> = uri::plain_paths(paths).into();
        let mut entries = vec![
            (URI_LIST, uri::uri_list(paths).into()),
            (GNOME_COPIED_FILES, uri::gnome_copied_files(paths).into()),
            (TEXT_UTF8, text.clone()),
        ];
        if x11 {
            entries.push((UTF8_STRING, text));
        }
        Offer { entries }
    }

    /// Files for a drag: the URI list every drop target reads.
    pub fn drag(paths: &[PathBuf]) -> Offer {
        Offer { entries: vec![(URI_LIST, uri::uri_list(paths).into())] }
    }

    pub fn of(content: &ClipboardContent, x11: bool) -> Offer {
        match content {
            ClipboardContent::Text(text) => {
                let data: Arc<[u8]> = Arc::from(text.as_bytes());
                let mut entries = vec![(TEXT_UTF8, data.clone()), ("text/plain", data.clone())];
                if x11 {
                    entries.push((UTF8_STRING, data));
                }
                Offer { entries }
            }
            ClipboardContent::Files(paths) => Offer::files(paths, x11),
            ClipboardContent::Image(image) => {
                Offer { entries: vec![(image.format.mime(), Arc::from(image.bytes.as_slice()))] }
            }
        }
    }

    /// An offer of exactly these types (tests stand in for other applications with it).
    #[cfg(test)]
    pub fn custom(entries: Vec<(&'static str, Vec<u8>)>) -> Offer {
        Offer { entries: entries.into_iter().map(|(t, d)| (t, d.into())).collect() }
    }

    pub fn types(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.entries.iter().map(|(t, _)| *t)
    }

    pub fn get(&self, mime: &str) -> Option<&Arc<[u8]>> {
        self.entries.iter().find(|(t, _)| t.eq_ignore_ascii_case(mime)).map(|(_, d)| d)
    }

    /// What a read of this offer yields (reading one's own clipboard needs no round trip).
    pub fn content(&self) -> Option<ClipboardContent> {
        let offered: Vec<String> = self.types().map(str::to_owned).collect();
        read_order(&offered).iter().find_map(|t| parse(t, self.get(t)?.to_vec()))
    }
}

/// The offered types a read asks for, best first: file lists, then images by
/// [`ImageFormat::READ_ORDER`], then bitmaps (converted to PNG), then UTF-8 text.
pub fn read_order(offered: &[String]) -> Vec<String> {
    let mut wanted: Vec<&str> = vec![URI_LIST, GNOME_COPIED_FILES];
    for format in ImageFormat::READ_ORDER {
        wanted.push(format.mime());
        if format == ImageFormat::Jpeg {
            wanted.push("image/jpg");
        }
    }
    wanted.extend(BMP);
    wanted.extend_from_slice(TEXT_TYPES);
    wanted.into_iter().filter_map(|w| offered.iter().find(|o| o.eq_ignore_ascii_case(w)).cloned()).collect()
}

/// The usable content of `data` received as `mime` (`None` when it holds no local files or is
/// not the image it claims to be).
pub fn parse(mime: &str, data: Vec<u8>) -> Option<ClipboardContent> {
    let files = |paths: Vec<PathBuf>| (!paths.is_empty()).then_some(ClipboardContent::Files(paths));
    if mime.eq_ignore_ascii_case(URI_LIST) {
        return files(uri::parse_uri_list(&data));
    }
    if mime.eq_ignore_ascii_case(GNOME_COPIED_FILES) {
        return files(uri::parse_gnome_copied_files(&data));
    }
    if TEXT_TYPES.iter().any(|t| t.eq_ignore_ascii_case(mime)) {
        let text = String::from_utf8(data).ok()?;
        return (!text.is_empty()).then_some(ClipboardContent::Text(text));
    }
    if BMP.iter().any(|b| b.eq_ignore_ascii_case(mime)) {
        return match dib::bmp_to_png(&data) {
            Ok(image) => Some(ClipboardContent::Image(image)),
            Err(why) => {
                tracing::debug!(why, "unreadable clipboard bitmap");
                None
            }
        };
    }
    let format = if mime.eq_ignore_ascii_case("image/jpg") {
        ImageFormat::Jpeg
    } else {
        ImageFormat::READ_ORDER.into_iter().find(|f| f.mime().eq_ignore_ascii_case(mime))?
    };
    ClipboardImage::checked(format, data).map(ClipboardContent::Image)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(types: &[&str]) -> Vec<String> {
        types.iter().map(|t| (*t).to_owned()).collect()
    }

    #[test]
    fn files_beat_images_then_bitmaps_then_text() {
        let offered = owned(&["TARGETS", "image/bmp", "image/PNG", "text/html", "text/uri-list", "image/jpg"]);
        assert_eq!(read_order(&offered), owned(&["text/uri-list", "image/PNG", "image/jpg", "image/bmp"]));
        assert_eq!(
            read_order(&owned(&["text/plain", UTF8_STRING, "image/png"])),
            owned(&["image/png", UTF8_STRING, "text/plain"])
        );
        let text = ClipboardContent::Text("/tmp/image 2.png".into());
        assert_eq!(Offer::of(&text, true).content(), Some(text));
        assert_eq!(parse("application/json", b"{}".to_vec()), Some(ClipboardContent::Text("{}".into())));
        assert!(parse(TEXT_UTF8, vec![255]).is_none());
    }

    #[test]
    fn parses_by_type() {
        let paths = vec![PathBuf::from("/a b/c.png")];
        assert_eq!(parse(URI_LIST, uri::uri_list(&paths)), Some(ClipboardContent::Files(paths.clone())));
        assert_eq!(
            parse(GNOME_COPIED_FILES, uri::gnome_copied_files(&paths)),
            Some(ClipboardContent::Files(paths.clone()))
        );
        // A link copied in a browser is no file.
        assert_eq!(parse(URI_LIST, b"https://example.com/x.png\r\n".to_vec()), None);
        let png = b"\x89PNG\r\n\x1a\n....".to_vec();
        let image = ClipboardImage { format: ImageFormat::Png, bytes: png.clone() };
        assert_eq!(parse("image/png", png.clone()), Some(ClipboardContent::Image(image)));
        assert_eq!(parse("image/png", b"GIF89a".to_vec()).map(|c| matches!(c, ClipboardContent::Image(_))), Some(true));
        assert_eq!(parse("image/png", b"text".to_vec()), None);
        assert_eq!(parse("text/html", png), None);
    }

    #[test]
    fn offers_read_back_as_written() {
        let paths = vec![PathBuf::from("/x/1.min.png"), PathBuf::from("/y/2.min.pdf")];
        let offer = Offer::files(&paths, true);
        assert_eq!(offer.types().collect::<Vec<_>>(), [URI_LIST, GNOME_COPIED_FILES, TEXT_UTF8, UTF8_STRING]);
        assert_eq!(offer.content(), Some(ClipboardContent::Files(paths.clone())));
        assert_eq!(offer.get(UTF8_STRING).map(|d| d.to_vec()), Some(b"/x/1.min.png\n/y/2.min.pdf".to_vec()));
        assert_eq!(Offer::drag(&paths).types().collect::<Vec<_>>(), [URI_LIST]);
        let image = ClipboardImage { format: ImageFormat::WebP, bytes: b"RIFF\0\0\0\0WEBPVP8 ".to_vec() };
        let offer = Offer::of(&ClipboardContent::Image(image.clone()), false);
        assert_eq!(offer.types().collect::<Vec<_>>(), ["image/webp"]);
        assert_eq!(offer.content(), Some(ClipboardContent::Image(image)));
    }
}
