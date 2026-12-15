//! GIF decoding into composited canvases and lossless re-encoding with frame differencing,
//! transparency for unchanged pixels, minimal palettes and fresh LZW.

use std::collections::HashMap;
use std::num::NonZeroU64;

use gif::{ColorOutput, DecodeOptions, DisposalMethod, Encoder, Frame, MemoryLimit, Repeat};
use lighter_plugin_sdk::CodecError;

use crate::limits;

/// One displayed state of the animation.
pub(crate) struct Canvas<'a> {
    pub rgba: &'a [u8],
    /// Display time in hundredths of a second.
    pub delay_cs: u16,
}

/// Facts about a GIF besides its frames.
#[derive(Debug, Clone, Default)]
pub(crate) struct GifInfo {
    pub width: u32,
    pub height: u32,
    /// `None` when the file has no looping extension (plays once).
    pub repeat: Option<Repeat>,
    pub xmp: Option<Vec<u8>>,
    pub icc: Option<Vec<u8>>,
}

impl GifInfo {
    pub fn plays(&self) -> u32 {
        match self.repeat {
            Some(Repeat::Infinite) => 0,
            None => 1,
            // NETSCAPE stores repetitions after the first play.
            Some(Repeat::Finite(n)) => u32::from(n) + 1,
        }
    }
}

fn decode_error(e: gif::DecodingError) -> CodecError {
    match e {
        gif::DecodingError::Io(e) => CodecError::from(e),
        gif::DecodingError::MemoryLimit => {
            CodecError::LimitExceeded("GIF frame exceeds the decoding memory limit".into())
        }
        other => CodecError::Corrupt(format!("GIF: {other}")),
    }
}

/// Decodes every frame, compositing onto a transparent canvas the way browsers do, and calls
/// `on_canvas` with each displayed state.
pub(crate) fn decode(
    data: &[u8],
    mut on_canvas: impl FnMut(usize, Canvas<'_>) -> Result<(), CodecError>,
) -> Result<GifInfo, CodecError> {
    let mut options = DecodeOptions::new();
    options.set_color_output(ColorOutput::Indexed);
    options.set_memory_limit(MemoryLimit::Bytes(NonZeroU64::new(512 << 20).expect("non-zero")));
    options.check_frame_consistency(false);
    let mut decoder = options.read_info(std::io::Cursor::new(data)).map_err(decode_error)?;
    let (w, h) = (u32::from(decoder.width()), u32::from(decoder.height()));
    limits::check_dimensions(w, h)?;
    let global: Option<Vec<u8>> = decoder.global_palette().map(<[u8]>::to_vec);
    let mut canvas = vec![0u8; w as usize * h as usize * 4];
    let mut saved: Option<Vec<u8>> = None;
    let mut index = 0usize;
    while let Some(frame) = decoder.read_next_frame().map_err(decode_error)? {
        limits::check_frame_count(index + 1)?;
        let palette = frame
            .palette
            .as_deref()
            .or(global.as_deref())
            .ok_or_else(|| CodecError::Corrupt("GIF frame has no palette".into()))?;
        if frame.dispose == DisposalMethod::Previous {
            saved = Some(canvas.clone());
        }
        let (fl, ft, fw, fh) =
            (usize::from(frame.left), usize::from(frame.top), usize::from(frame.width), usize::from(frame.height));
        for y in 0..fh {
            let cy = ft + y;
            if cy >= h as usize {
                break;
            }
            for x in 0..fw {
                let cx = fl + x;
                if cx >= w as usize {
                    break;
                }
                let Some(&idx) = frame.buffer.get(y * fw + x) else { continue };
                if Some(idx) == frame.transparent {
                    continue;
                }
                let p = usize::from(idx) * 3;
                let Some(rgb) = palette.get(p..p + 3) else { continue };
                let at = (cy * w as usize + cx) * 4;
                canvas[at..at + 3].copy_from_slice(rgb);
                canvas[at + 3] = 255;
            }
        }
        on_canvas(index, Canvas { rgba: &canvas, delay_cs: frame.delay })?;
        match frame.dispose {
            DisposalMethod::Background => {
                for y in ft..(ft + fh).min(h as usize) {
                    let row = y * w as usize;
                    let x1 = (fl + fw).min(w as usize);
                    if fl < x1 {
                        canvas[(row + fl) * 4..(row + x1) * 4].fill(0);
                    }
                }
            }
            DisposalMethod::Previous => {
                if let Some(s) = saved.take() {
                    canvas = s;
                }
            }
            DisposalMethod::Any | DisposalMethod::Keep => {}
        }
        index += 1;
    }
    if index == 0 {
        return Err(CodecError::Corrupt("GIF has no frames".into()));
    }
    // The decoder reports `Finite(0)` when the file has no looping extension, which must not be
    // written back: a NETSCAPE count of 0 means "forever".
    let repeat = match decoder.repeat() {
        Repeat::Finite(0) => None,
        r => Some(r),
    };
    Ok(GifInfo {
        width: w,
        height: h,
        repeat,
        xmp: decoder.xmp_metadata().map(<[u8]>::to_vec),
        icc: decoder.icc_profile().map(<[u8]>::to_vec),
    })
}

/// A frame waiting to be written; the next canvas may still change its rectangle and disposal.
struct Pending {
    /// Display state before this frame is drawn.
    base: Vec<u8>,
    /// Display state after drawing.
    target: Vec<u8>,
    rect: Rect,
    dispose: DisposalMethod,
    delay: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rect {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

impl Rect {
    fn empty() -> Self {
        Self { x0: usize::MAX, y0: usize::MAX, x1: 0, y1: 0 }
    }

    fn is_empty(&self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }

    fn add(&mut self, x: usize, y: usize) {
        self.x0 = self.x0.min(x);
        self.y0 = self.y0.min(y);
        self.x1 = self.x1.max(x + 1);
        self.y1 = self.y1.max(y + 1);
    }

    fn union(&self, o: &Rect) -> Rect {
        if self.is_empty() {
            return *o;
        }
        if o.is_empty() {
            return *self;
        }
        Rect { x0: self.x0.min(o.x0), y0: self.y0.min(o.y0), x1: self.x1.max(o.x1), y1: self.y1.max(o.y1) }
    }
}

/// A pixel of a prepared frame that leaves the display unchanged (drawn transparent). Opaque
/// colours always have alpha 255 in their low byte, so they never equal it.
const UNCHANGED: u32 = 0;

/// An encoded frame's pixels before palette assignment.
struct Prepared {
    rect: Rect,
    /// Packed RGBA (alpha 255) per pixel of the rectangle, or [`UNCHANGED`].
    pixels: Vec<u32>,
    dispose: DisposalMethod,
    delay: u16,
}

/// Re-encodes displayed canvases as a minimal GIF. Fails with `Unsupported` when a frame needs
/// more than 256 colours (never happens for canvases decoded from a GIF unless compositing
/// mixes palettes beyond the limit).
pub(crate) struct Optimizer {
    width: usize,
    height: usize,
    display: Vec<u8>,
    pending: Option<Pending>,
    done: Vec<Prepared>,
}

impl Optimizer {
    pub(crate) fn new(width: u32, height: u32) -> Self {
        let (w, h) = (width as usize, height as usize);
        Self { width: w, height: h, display: vec![0; w * h * 4], pending: None, done: Vec::new() }
    }

    pub(crate) fn push(&mut self, canvas: &[u8], delay: u16) -> Result<(), CodecError> {
        let w = self.width;
        // Pixels that were visible and must become transparent need a "restore to background"
        // on the previous frame covering them.
        let mut clear = Rect::empty();
        for (i, (d, t)) in self.display.chunks_exact(4).zip(canvas.chunks_exact(4)).enumerate() {
            if d[3] != 0 && t[3] == 0 {
                clear.add(i % w, i / w);
            }
        }
        if !clear.is_empty() {
            let Some(p) = self.pending.as_mut() else {
                return Err(CodecError::Corrupt("GIF canvas starts opaque".into()));
            };
            p.rect = p.rect.union(&clear);
            p.dispose = DisposalMethod::Background;
            // Display after disposing: the previous frame's area cleared.
            let r = p.rect;
            for y in r.y0..r.y1 {
                self.display[(y * w + r.x0) * 4..(y * w + r.x1) * 4].fill(0);
            }
        }
        let mut rect = Rect::empty();
        for (i, (d, t)) in self.display.chunks_exact(4).zip(canvas.chunks_exact(4)).enumerate() {
            if d != t && !(d[3] == 0 && t[3] == 0) {
                rect.add(i % w, i / w);
            }
        }
        // A GIF delay is only 16 bits. Keep a separate unchanged frame if
        // combining the delays would shorten a long pause.
        if rect.is_empty()
            && clear.is_empty()
            && let Some(p) = self.pending.as_mut()
            && let Some(combined) = p.delay.checked_add(delay)
        {
            p.delay = combined;
            return Ok(());
        }
        if rect.is_empty() {
            rect.add(0, 0);
        }
        if let Some(p) = self.pending.take() {
            self.done.push(prepare(&p, w));
        }
        self.pending = Some(Pending {
            base: self.display.clone(),
            target: canvas.to_vec(),
            rect,
            dispose: DisposalMethod::Keep,
            delay,
        });
        self.display.copy_from_slice(canvas);
        Ok(())
    }

    /// Writes the GIF.
    pub(crate) fn finish(mut self, repeat: Option<Repeat>) -> Result<Vec<u8>, CodecError> {
        if let Some(p) = self.pending.take() {
            self.done.push(prepare(&p, self.width));
        }
        // Palette per frame, and a shared one when everything fits.
        let mut union: HashMap<u32, u64> = HashMap::new();
        let mut any_transparent = false;
        let mut frame_colors: Vec<HashMap<u32, u64>> = Vec::with_capacity(self.done.len());
        for f in &self.done {
            let mut colors: HashMap<u32, u64> = HashMap::new();
            let mut transparent = false;
            for &px in &f.pixels {
                if px == UNCHANGED {
                    transparent = true;
                } else {
                    *colors.entry(px).or_default() += 1;
                }
            }
            any_transparent |= transparent;
            if colors.len() + usize::from(transparent) > 256 {
                return Err(CodecError::Unsupported("a GIF frame would need more than 256 colours".into()));
            }
            for (c, n) in &colors {
                *union.entry(*c).or_default() += n;
            }
            frame_colors.push(colors);
        }
        let global = union.len() + usize::from(any_transparent) <= 256;
        let ordered = |m: &HashMap<u32, u64>| {
            let mut v: Vec<(u32, u64)> = m.iter().map(|(c, n)| (*c, *n)).collect();
            v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            v.into_iter().map(|(c, _)| c).collect::<Vec<u32>>()
        };
        let global_colors = if global { ordered(&union) } else { Vec::new() };
        let palette_bytes = |colors: &[u32], transparent: bool| {
            let mut p: Vec<u8> =
                colors.iter().flat_map(|c| [(c >> 24) as u8, (c >> 16) as u8, (c >> 8) as u8]).collect();
            if transparent {
                p.extend_from_slice(&[0, 0, 0]);
            }
            if p.len() < 6 {
                p.resize(6, 0);
            }
            p
        };
        let global_palette = if global { palette_bytes(&global_colors, any_transparent) } else { Vec::new() };
        let mut out = Vec::new();
        {
            let mut enc = Encoder::new(&mut out, self.width as u16, self.height as u16, &global_palette)
                .map_err(|e| CodecError::Other(format!("GIF encoder: {e}")))?;
            if let Some(r) = repeat {
                enc.set_repeat(r).map_err(|e| CodecError::Other(format!("GIF encoder: {e}")))?;
            }
            for (f, colors) in self.done.iter().zip(&frame_colors) {
                let (colors, local) = if global { (global_colors.clone(), None) } else { (ordered(colors), Some(())) };
                let needs_t = f.pixels.contains(&UNCHANGED);
                let transparent_index = (global && any_transparent || needs_t).then_some(colors.len() as u8);
                let lookup: HashMap<u32, u8> = colors.iter().enumerate().map(|(i, c)| (*c, i as u8)).collect();
                let buffer: Vec<u8> = f
                    .pixels
                    .iter()
                    .map(|&p| if p == UNCHANGED { transparent_index.unwrap_or(0) } else { lookup[&p] })
                    .collect();
                let frame = Frame {
                    delay: f.delay,
                    dispose: f.dispose,
                    transparent: transparent_index.filter(|_| needs_t),
                    left: f.rect.x0 as u16,
                    top: f.rect.y0 as u16,
                    width: (f.rect.x1 - f.rect.x0) as u16,
                    height: (f.rect.y1 - f.rect.y0) as u16,
                    palette: local.map(|()| palette_bytes(&colors, needs_t)),
                    buffer: buffer.into(),
                    ..Frame::default()
                };
                enc.write_frame(&frame).map_err(|e| CodecError::Other(format!("GIF encoder: {e}")))?;
            }
        }
        Ok(out)
    }
}

fn prepare(p: &Pending, w: usize) -> Prepared {
    let r = p.rect;
    let mut pixels = Vec::with_capacity((r.x1 - r.x0) * (r.y1 - r.y0));
    for y in r.y0..r.y1 {
        for x in r.x0..r.x1 {
            let at = (y * w + x) * 4;
            let (b, t) = (&p.base[at..at + 4], &p.target[at..at + 4]);
            let unchanged = b == t || (b[3] == 0 && t[3] == 0);
            pixels.push(if unchanged || t[3] == 0 { UNCHANGED } else { u32::from_be_bytes([t[0], t[1], t[2], 255]) });
        }
    }
    Prepared { rect: r, pixels, dispose: p.dispose, delay: p.delay }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An animated GIF: a moving 4×4 red square over white, then over transparency.
    pub(crate) fn sample_animation(frames: usize, transparent_bg: bool) -> Vec<u8> {
        let (w, h) = (32u16, 24u16);
        let mut out = Vec::new();
        {
            let palette = [255, 255, 255, 255, 0, 0, 0, 0, 0];
            let mut enc = Encoder::new(&mut out, w, h, &palette).unwrap();
            enc.set_repeat(Repeat::Infinite).unwrap();
            for i in 0..frames {
                let mut buf = vec![if transparent_bg { 2u8 } else { 0u8 }; usize::from(w) * usize::from(h)];
                for y in 4..8 {
                    for x in (i * 3)..(i * 3 + 4) {
                        buf[y * usize::from(w) + x] = 1;
                    }
                }
                let frame = Frame {
                    width: w,
                    height: h,
                    delay: 5,
                    transparent: transparent_bg.then_some(2),
                    dispose: if transparent_bg { DisposalMethod::Background } else { DisposalMethod::Keep },
                    buffer: buf.into(),
                    ..Frame::default()
                };
                enc.write_frame(&frame).unwrap();
            }
        }
        out
    }

    fn canvases(data: &[u8]) -> (GifInfo, Vec<(Vec<u8>, u16)>) {
        let mut all = Vec::new();
        let info = decode(data, |_, c| {
            all.push((c.rgba.to_vec(), c.delay_cs));
            Ok(())
        })
        .unwrap();
        (info, all)
    }

    #[test]
    fn optimizer_preserves_every_displayed_frame() {
        for transparent in [false, true] {
            let src = sample_animation(6, transparent);
            let (info, frames) = canvases(&src);
            assert_eq!(frames.len(), 6);
            let mut opt = Optimizer::new(info.width, info.height);
            for (c, d) in &frames {
                opt.push(c, *d).unwrap();
            }
            let out = opt.finish(info.repeat).unwrap();
            assert!(out.len() < src.len(), "{} vs {}", out.len(), src.len());
            let (info2, frames2) = canvases(&out);
            assert_eq!(frames2.len(), frames.len());
            assert_eq!(info2.repeat, Some(Repeat::Infinite));
            for (a, b) in frames.iter().zip(&frames2) {
                assert!(a.0 == b.0, "canvas differs (transparent bg: {transparent})");
                assert_eq!(a.1, b.1);
            }
        }
    }

    #[test]
    fn long_identical_frames_do_not_lose_time() {
        let canvas = [255u8; 4];
        let mut opt = Optimizer::new(1, 1);
        opt.push(&canvas, 60_000).unwrap();
        opt.push(&canvas, 5_535).unwrap();
        opt.push(&canvas, 1).unwrap();
        let out = opt.finish(None).unwrap();
        let (_, frames) = canvases(&out);
        assert_eq!(frames.iter().map(|f| f.1).collect::<Vec<_>>(), [65_535, 1]);
        assert!(frames.iter().all(|f| f.0 == canvas));
    }

    #[test]
    fn identical_frames_merge_delays() {
        let (w, h) = (8u32, 8u32);
        let canvas = vec![200u8; (w * h * 4) as usize];
        let mut opt = Optimizer::new(w, h);
        opt.push(&canvas, 10).unwrap();
        opt.push(&canvas, 15).unwrap();
        let out = opt.finish(Some(Repeat::Infinite)).unwrap();
        let (_, frames) = canvases(&out);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].1, 25);
    }

    #[test]
    fn corrupt_gif_is_reported() {
        let src = sample_animation(3, false);
        assert!(decode(&src[..src.len() / 2], |_, _| Ok(())).is_err());
        assert!(decode(b"GIF89a\x01", |_, _| Ok(())).is_err());
    }
}
