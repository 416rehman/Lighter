//! Encoded assets derived from the mark: PNG logos for the sparse package and a multi-size
//! `.ico` for installers and shortcuts.

use crate::art::{self, IconImage, Image};

/// A logo file referenced by the sparse package manifest, at one DPI scale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogoAsset {
    /// Manifest-relative path of the unqualified asset, e.g. `Assets\StoreLogo.png`.
    pub manifest_path: &'static str,
    /// Logical size in pixels.
    pub nominal: u32,
}

pub const STORE_LOGO: LogoAsset = LogoAsset { manifest_path: r"Assets\StoreLogo.png", nominal: 50 };
pub const SQUARE_150_LOGO: LogoAsset = LogoAsset { manifest_path: r"Assets\Square150x150Logo.png", nominal: 150 };
pub const SQUARE_44_LOGO: LogoAsset = LogoAsset { manifest_path: r"Assets\Square44x44Logo.png", nominal: 44 };
pub const LOGOS: [LogoAsset; 3] = [STORE_LOGO, SQUARE_150_LOGO, SQUARE_44_LOGO];

/// DPI scales written for every logo. The unqualified file is the 100 % asset; `scale-200` and
/// `scale-400` variants follow the MRT naming convention and are picked up when a `resources.pri`
/// is generated for the package.
pub const LOGO_SCALES: [u32; 3] = [1, 2, 4];

impl LogoAsset {
    /// Relative file path (with `\` separators) of the asset at `scale`.
    pub fn file_name(&self, scale: u32) -> String {
        if scale == 1 {
            return self.manifest_path.to_owned();
        }
        let stem = self.manifest_path.strip_suffix(".png").unwrap_or(self.manifest_path);
        format!("{stem}.scale-{}.png", scale * 100)
    }

    pub fn render_png(&self, scale: u32) -> Vec<u8> {
        encode_png(&art::plated_mark(self.nominal, scale))
    }
}

/// Encodes a straight-alpha RGBA8 image as PNG (filter "Sub" per row, zlib level 9).
pub fn encode_png(image: &Image) -> Vec<u8> {
    art::encode_png(image, &zlib)
}

fn zlib(raw: &[u8]) -> Vec<u8> {
    miniz_oxide::deflate::compress_to_vec_zlib(raw, 9)
}

/// The application icon (`art::app_icon_images`) as an `.ico` file, for installers and
/// shortcuts.
pub fn app_ico() -> Vec<u8> {
    let payloads = art::app_icon_images(&zlib);
    let images: Vec<IconImage<'_>> = payloads.iter().map(|(size, data)| IconImage { size: *size, data }).collect();
    art::ico_file(&images)
}

/// A multi-resolution `.ico` of the bare mark in one ink: DIB images from 16 to 64 px and a
/// PNG-compressed 256 px image, the layout Explorer and the taskbar expect.
pub fn mark_ico(ink: [u8; 3]) -> Vec<u8> {
    let mut sizes: Vec<u32> = art::MENU_ICON_SIZES.to_vec();
    sizes.extend([64, 256]);
    let payloads: Vec<(u32, Vec<u8>)> = sizes
        .into_iter()
        .map(|size| {
            let image = art::mark(size, ink);
            let data = if size >= 256 { encode_png(&image) } else { art::icon_dib(&image) };
            (size, data)
        })
        .collect();
    let images: Vec<IconImage<'_>> = payloads.iter().map(|(size, data)| IconImage { size: *size, data }).collect();
    art::ico_file(&images)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(bytes: &[u8]) -> (png::OutputInfo, Vec<u8>) {
        let mut reader = png::Decoder::new(std::io::Cursor::new(bytes)).read_info().expect("valid png");
        let mut buf = vec![0; reader.output_buffer_size().expect("bounded size")];
        let info = reader.next_frame(&mut buf).expect("frame");
        buf.truncate(info.buffer_size());
        (info, buf)
    }

    #[test]
    fn png_round_trips_through_an_independent_decoder() {
        let image = art::plated_mark(44, 2);
        let (info, pixels) = decode(&encode_png(&image));
        assert_eq!((info.width, info.height), (88, 88));
        assert_eq!(info.color_type, png::ColorType::Rgba);
        assert_eq!(pixels, image.rgba);
    }

    #[test]
    fn logo_names_follow_mrt_qualifiers() {
        assert_eq!(SQUARE_44_LOGO.file_name(1), r"Assets\Square44x44Logo.png");
        assert_eq!(SQUARE_44_LOGO.file_name(2), r"Assets\Square44x44Logo.scale-200.png");
        assert_eq!(STORE_LOGO.file_name(4), r"Assets\StoreLogo.scale-400.png");
    }

    #[test]
    fn logos_are_small() {
        for logo in LOGOS {
            for scale in LOGO_SCALES {
                let bytes = logo.render_png(scale);
                assert!(bytes.len() < 64 * 1024, "{} @{scale}x is {} bytes", logo.manifest_path, bytes.len());
                let (info, _) = decode(&bytes);
                assert_eq!(info.width, logo.nominal * scale);
            }
        }
    }

    #[test]
    fn ico_contains_every_size_and_a_png_256() {
        let ico = mark_ico(art::PRIMARY_INK);
        let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
        assert_eq!(count, art::MENU_ICON_SIZES.len() + 2);
        let last = 6 + 16 * (count - 1);
        let offset = u32::from_le_bytes(ico[last + 12..last + 16].try_into().unwrap()) as usize;
        assert_eq!(&ico[offset..offset + 8], b"\x89PNG\r\n\x1a\n");
    }
}
