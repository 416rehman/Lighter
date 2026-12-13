//! TrueType outlines: parsing `glyf`/`loca` into a semantic model, the WOFF2 glyf/loca transform
//! (WOFF2 §5.1-5.3) and the hmtx transform, and their reconstruction.

use lighter_plugin_sdk::CodecError;

use super::sfnt::{be16, be32};
use crate::common::corrupt;

const ON_CURVE: u8 = 0x01;
const X_SHORT: u8 = 0x02;
const Y_SHORT: u8 = 0x04;
const REPEAT: u8 = 0x08;
const X_SAME_OR_POSITIVE: u8 = 0x10;
const Y_SAME_OR_POSITIVE: u8 = 0x20;
const OVERLAP_SIMPLE: u8 = 0x40;

const ARG_1_AND_2_ARE_WORDS: u16 = 0x0001;
const WE_HAVE_A_SCALE: u16 = 0x0008;
const MORE_COMPONENTS: u16 = 0x0020;
const WE_HAVE_AN_X_AND_Y_SCALE: u16 = 0x0040;
const WE_HAVE_A_TWO_BY_TWO: u16 = 0x0080;
const WE_HAVE_INSTRUCTIONS: u16 = 0x0100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Point {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) on_curve: bool,
}

/// What a glyph means, independent of how its bytes are laid out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Glyph {
    Empty,
    Simple { bbox: [i16; 4], end_points: Vec<u16>, instructions: Vec<u8>, points: Vec<Point>, overlap: bool },
    Composite { bbox: [i16; 4], components: Vec<u8>, instructions: Option<Vec<u8>> },
}

impl Glyph {
    pub(crate) fn x_min(&self) -> i16 {
        match self {
            Glyph::Empty => 0,
            Glyph::Simple { bbox, .. } | Glyph::Composite { bbox, .. } => bbox[0],
        }
    }
}

/// The glyf table cannot be expressed by the WOFF2 transform (it is then stored as is).
#[derive(Debug)]
pub(crate) struct Unrepresentable;

fn bbox_at(data: &[u8]) -> Option<[i16; 4]> {
    Some([be16(data, 2)? as i16, be16(data, 4)? as i16, be16(data, 6)? as i16, be16(data, 8)? as i16])
}

/// Glyph byte ranges from `loca` (`long` = indexToLocFormat 1).
pub(crate) fn loca_offsets(loca: &[u8], num_glyphs: usize, long: bool, glyf_len: usize) -> Option<Vec<usize>> {
    let mut offsets = Vec::with_capacity(num_glyphs + 1);
    for i in 0..=num_glyphs {
        let offset = if long { be32(loca, 4 * i)? as usize } else { usize::from(be16(loca, 2 * i)?) * 2 };
        if offset > glyf_len || offsets.last().is_some_and(|&prev| offset < prev) {
            return None;
        }
        offsets.push(offset);
    }
    Some(offsets)
}

/// Length of a composite glyph's component records starting at `data[0]`, and whether any
/// component asks for instructions.
fn component_records(data: &[u8]) -> Option<(usize, bool)> {
    let mut at = 0;
    let mut instructions = false;
    loop {
        let flags = be16(data, at)?;
        at += 4 + if flags & ARG_1_AND_2_ARE_WORDS != 0 { 4 } else { 2 };
        at += if flags & WE_HAVE_A_TWO_BY_TWO != 0 {
            8
        } else if flags & WE_HAVE_AN_X_AND_Y_SCALE != 0 {
            4
        } else if flags & WE_HAVE_A_SCALE != 0 {
            2
        } else {
            0
        };
        if at > data.len() {
            return None;
        }
        instructions |= flags & WE_HAVE_INSTRUCTIONS != 0;
        if flags & MORE_COMPONENTS == 0 {
            return Some((at, instructions));
        }
    }
}

pub(crate) fn parse_glyph(data: &[u8]) -> Option<Glyph> {
    if data.is_empty() {
        return Some(Glyph::Empty);
    }
    let contours = be16(data, 0)? as i16;
    let bbox = bbox_at(data)?;
    if contours == 0 {
        return Some(Glyph::Empty);
    }
    if contours < 0 {
        if contours != -1 {
            return None;
        }
        let (len, has_instructions) = component_records(&data[10..])?;
        let components = data[10..10 + len].to_vec();
        let instructions = if has_instructions {
            let at = 10 + len;
            let count = usize::from(be16(data, at)?);
            Some(data.get(at + 2..at + 2 + count)?.to_vec())
        } else {
            None
        };
        return Some(Glyph::Composite { bbox, components, instructions });
    }
    let contours = contours as usize;
    let mut end_points = Vec::with_capacity(contours);
    for i in 0..contours {
        let end = be16(data, 10 + 2 * i)?;
        if end_points.last().is_some_and(|&prev| end <= prev) {
            return None;
        }
        end_points.push(end);
    }
    let points_len = usize::from(*end_points.last()?) + 1;
    let mut at = 10 + 2 * contours;
    let instruction_len = usize::from(be16(data, at)?);
    at += 2;
    let instructions = data.get(at..at + instruction_len)?.to_vec();
    at += instruction_len;
    let mut flags = Vec::with_capacity(points_len);
    while flags.len() < points_len {
        let flag = *data.get(at)?;
        at += 1;
        flags.push(flag);
        if flag & REPEAT != 0 {
            let count = *data.get(at)?;
            at += 1;
            for _ in 0..count {
                flags.push(flag);
            }
        }
    }
    if flags.len() != points_len {
        return None;
    }
    let mut points = Vec::with_capacity(points_len);
    let mut x = 0i32;
    for &flag in &flags {
        if flag & X_SHORT != 0 {
            let d = i32::from(*data.get(at)?);
            at += 1;
            x += if flag & X_SAME_OR_POSITIVE != 0 { d } else { -d };
        } else if flag & X_SAME_OR_POSITIVE == 0 {
            x += i32::from(be16(data, at)? as i16);
            at += 2;
        }
        points.push(Point { x, y: 0, on_curve: flag & ON_CURVE != 0 });
    }
    let mut y = 0i32;
    for (point, &flag) in points.iter_mut().zip(&flags) {
        if flag & Y_SHORT != 0 {
            let d = i32::from(*data.get(at)?);
            at += 1;
            y += if flag & Y_SAME_OR_POSITIVE != 0 { d } else { -d };
        } else if flag & Y_SAME_OR_POSITIVE == 0 {
            y += i32::from(be16(data, at)? as i16);
            at += 2;
        }
        point.y = y;
    }
    Some(Glyph::Simple { bbox, end_points, instructions, points, overlap: flags[0] & OVERLAP_SIMPLE != 0 })
}

/// All glyphs of a TrueType font.
pub(crate) fn parse_glyphs(
    glyf: &[u8],
    loca: &[u8],
    num_glyphs: usize,
    long: bool,
) -> Result<Vec<Glyph>, Unrepresentable> {
    let offsets = loca_offsets(loca, num_glyphs, long, glyf.len()).ok_or(Unrepresentable)?;
    offsets.windows(2).map(|w| parse_glyph(&glyf[w[0]..w[1]]).ok_or(Unrepresentable)).collect()
}

fn computed_bbox(points: &[Point]) -> Option<[i16; 4]> {
    let x_min = points.iter().map(|p| p.x).min()?;
    let y_min = points.iter().map(|p| p.y).min()?;
    let x_max = points.iter().map(|p| p.x).max()?;
    let y_max = points.iter().map(|p| p.y).max()?;
    Some([
        i16::try_from(x_min).ok()?,
        i16::try_from(y_min).ok()?,
        i16::try_from(x_max).ok()?,
        i16::try_from(y_max).ok()?,
    ])
}

pub(crate) fn write_255_u16(out: &mut Vec<u8>, value: u16) {
    match value {
        0..253 => out.push(value as u8),
        253..506 => out.extend_from_slice(&[255, (value - 253) as u8]),
        506..762 => out.extend_from_slice(&[254, (value - 506) as u8]),
        _ => out.extend_from_slice(&[253, (value >> 8) as u8, value as u8]),
    }
}

/// Sequential reader over one stream of the transformed table.
struct Stream<'a> {
    data: &'a [u8],
    at: usize,
    name: &'static str,
}

impl<'a> Stream<'a> {
    fn new(data: &'a [u8], name: &'static str) -> Self {
        Self { data, at: 0, name }
    }

    fn short(&self) -> CodecError {
        corrupt(format!("WOFF2 glyf {} stream is truncated", self.name))
    }

    fn bytes(&mut self, n: usize) -> Result<&'a [u8], CodecError> {
        let slice = self.data.get(self.at..self.at + n).ok_or_else(|| self.short())?;
        self.at += n;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, CodecError> {
        Ok(self.bytes(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, CodecError> {
        let b = self.bytes(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn u255(&mut self) -> Result<u16, CodecError> {
        Ok(match self.u8()? {
            253 => self.u16()?,
            255 => u16::from(self.u8()?) + 253,
            254 => u16::from(self.u8()?) + 506,
            code => u16::from(code),
        })
    }
}

fn encode_triplet(flags: &mut Vec<u8>, glyph: &mut Vec<u8>, on_curve: bool, dx: i32, dy: i32) {
    let (ax, ay) = (dx.unsigned_abs(), dy.unsigned_abs());
    let on = if on_curve { 0 } else { 128 };
    let x_sign = u8::from(dx >= 0);
    let y_sign = u8::from(dy >= 0);
    let xy_sign = x_sign + 2 * y_sign;
    if dx == 0 && ay < 1280 {
        flags.push(on + ((ay & 0xF00) >> 7) as u8 + y_sign);
        glyph.push(ay as u8);
    } else if dy == 0 && ax < 1280 {
        flags.push(on + 10 + ((ax & 0xF00) >> 7) as u8 + x_sign);
        glyph.push(ax as u8);
    } else if ax < 65 && ay < 65 {
        flags.push(on + 20 + ((ax - 1) & 0x30) as u8 + (((ay - 1) & 0x30) >> 2) as u8 + xy_sign);
        glyph.push((((ax - 1) & 0xF) << 4 | ((ay - 1) & 0xF)) as u8);
    } else if ax < 769 && ay < 769 {
        flags.push(on + 84 + 12 * (((ax - 1) & 0x300) >> 8) as u8 + (((ay - 1) & 0x300) >> 6) as u8 + xy_sign);
        glyph.extend_from_slice(&[(ax - 1) as u8, (ay - 1) as u8]);
    } else if ax < 4096 && ay < 4096 {
        flags.push(on + 120 + xy_sign);
        glyph.extend_from_slice(&[(ax >> 4) as u8, ((ax & 0xF) << 4 | ay >> 8) as u8, ay as u8]);
    } else {
        flags.push(on + 124 + xy_sign);
        glyph.extend_from_slice(&[(ax >> 8) as u8, ax as u8, (ay >> 8) as u8, ay as u8]);
    }
}

fn decode_triplet(flag: u8, glyph: &mut Stream<'_>) -> Result<(bool, i32, i32), CodecError> {
    let on_curve = flag & 0x80 == 0;
    let flag = flag & 0x7F;
    let sign = |bit: u8, v: i32| if bit & 1 != 0 { v } else { -v };
    let (dx, dy) = if flag < 10 {
        (0, sign(flag, (i32::from(flag & 14) << 7) + i32::from(glyph.u8()?)))
    } else if flag < 20 {
        (sign(flag, (i32::from((flag - 10) & 14) << 7) + i32::from(glyph.u8()?)), 0)
    } else if flag < 84 {
        let b0 = i32::from(flag - 20);
        let b1 = i32::from(glyph.u8()?);
        (sign(flag, 1 + (b0 & 0x30) + (b1 >> 4)), sign(flag >> 1, 1 + ((b0 & 0x0C) << 2) + (b1 & 0x0F)))
    } else if flag < 120 {
        let b0 = i32::from(flag - 84);
        let (b1, b2) = (i32::from(glyph.u8()?), i32::from(glyph.u8()?));
        (sign(flag, 1 + ((b0 / 12) << 8) + b1), sign(flag >> 1, 1 + (((b0 % 12) >> 2) << 8) + b2))
    } else if flag < 124 {
        let b = glyph.bytes(3)?;
        let (b0, b1, b2) = (i32::from(b[0]), i32::from(b[1]), i32::from(b[2]));
        (sign(flag, (b0 << 4) + (b1 >> 4)), sign(flag >> 1, ((b1 & 0x0F) << 8) + b2))
    } else {
        let b = glyph.bytes(4)?;
        (sign(flag, i32::from(b[0]) << 8 | i32::from(b[1])), sign(flag >> 1, i32::from(b[2]) << 8 | i32::from(b[3])))
    };
    Ok((on_curve, dx, dy))
}

/// The transformed glyf table and the size of the glyf table a decoder rebuilds from it.
/// `long_loca` must match the font's `head.indexToLocFormat`, which decoders keep.
pub(crate) fn transform(glyphs: &[Glyph], long_loca: bool) -> Result<(Vec<u8>, usize), Unrepresentable> {
    let num_glyphs = u16::try_from(glyphs.len()).map_err(|_| Unrepresentable)?;
    let mut n_contour = Vec::with_capacity(glyphs.len() * 2);
    let mut n_points = Vec::new();
    let mut flags = Vec::new();
    let mut glyph_stream = Vec::new();
    let mut composite = Vec::new();
    let bitmap_len = glyphs.len().div_ceil(32) * 4;
    let mut bbox_bitmap = vec![0u8; bitmap_len];
    let mut bbox_stream = Vec::new();
    let mut instructions = Vec::new();
    let mut overlap = vec![0u8; glyphs.len().div_ceil(8)];
    let mut any_overlap = false;
    let mut reconstructed = 0usize;
    let mut scratch = Vec::new();
    for (i, glyph) in glyphs.iter().enumerate() {
        scratch.clear();
        write_glyph(&mut scratch, glyph).map_err(|_| Unrepresentable)?;
        reconstructed += scratch.len().div_ceil(4) * 4;
        let mut explicit_bbox = |bbox: &[i16; 4]| {
            bbox_bitmap[i >> 3] |= 0x80 >> (i & 7);
            for v in bbox {
                bbox_stream.extend_from_slice(&v.to_be_bytes());
            }
        };
        match glyph {
            Glyph::Empty => n_contour.extend_from_slice(&0u16.to_be_bytes()),
            Glyph::Simple { bbox, end_points, instructions: code, points, overlap: overlaps } => {
                n_contour.extend_from_slice(&(end_points.len() as u16).to_be_bytes());
                let mut previous: i32 = -1;
                for &end in end_points {
                    write_255_u16(&mut n_points, (i32::from(end) - previous) as u16);
                    previous = i32::from(end);
                }
                let (mut x, mut y) = (0i32, 0i32);
                for point in points {
                    if i16::try_from(point.x).is_err() || i16::try_from(point.y).is_err() {
                        return Err(Unrepresentable);
                    }
                    encode_triplet(&mut flags, &mut glyph_stream, point.on_curve, point.x - x, point.y - y);
                    (x, y) = (point.x, point.y);
                }
                write_255_u16(&mut glyph_stream, u16::try_from(code.len()).map_err(|_| Unrepresentable)?);
                instructions.extend_from_slice(code);
                if computed_bbox(points).as_ref() != Some(bbox) {
                    explicit_bbox(bbox);
                }
                if *overlaps {
                    overlap[i >> 3] |= 0x80 >> (i & 7);
                    any_overlap = true;
                }
            }
            Glyph::Composite { bbox, components, instructions: code } => {
                n_contour.extend_from_slice(&(-1i16).to_be_bytes());
                explicit_bbox(bbox);
                composite.extend_from_slice(components);
                if let Some(code) = code {
                    write_255_u16(&mut glyph_stream, u16::try_from(code.len()).map_err(|_| Unrepresentable)?);
                    instructions.extend_from_slice(code);
                }
            }
        }
    }
    // Decoders pad every glyph to 4 bytes; short offsets (halved into a u16) end at 128 KiB.
    if !long_loca && reconstructed > 0x1FFFE {
        return Err(Unrepresentable);
    }
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&u16::from(any_overlap).to_be_bytes());
    out.extend_from_slice(&num_glyphs.to_be_bytes());
    out.extend_from_slice(&u16::from(long_loca).to_be_bytes());
    for len in [
        n_contour.len(),
        n_points.len(),
        flags.len(),
        glyph_stream.len(),
        composite.len(),
        bbox_bitmap.len() + bbox_stream.len(),
        instructions.len(),
    ] {
        out.extend_from_slice(&u32::try_from(len).map_err(|_| Unrepresentable)?.to_be_bytes());
    }
    for stream in [&n_contour, &n_points, &flags, &glyph_stream, &composite, &bbox_bitmap, &bbox_stream, &instructions]
    {
        out.extend_from_slice(stream);
    }
    if any_overlap {
        out.extend_from_slice(&overlap);
    }
    Ok((out, reconstructed))
}

/// Writes a glyph in standard glyf form (compact flags, short/same coordinates).
pub(crate) fn write_glyph(out: &mut Vec<u8>, glyph: &Glyph) -> Result<(), CodecError> {
    match glyph {
        Glyph::Empty => {}
        Glyph::Simple { bbox, end_points, instructions, points, overlap } => {
            out.extend_from_slice(&(end_points.len() as i16).to_be_bytes());
            for v in bbox {
                out.extend_from_slice(&v.to_be_bytes());
            }
            for end in end_points {
                out.extend_from_slice(&end.to_be_bytes());
            }
            let code_len = u16::try_from(instructions.len()).map_err(|_| corrupt("glyph instructions are too long"))?;
            out.extend_from_slice(&code_len.to_be_bytes());
            out.extend_from_slice(instructions);
            let mut flag_bytes: Vec<u8> = Vec::with_capacity(points.len());
            let mut xs = Vec::new();
            let mut ys = Vec::new();
            let (mut last_x, mut last_y) = (0i32, 0i32);
            let mut last_flag: Option<u8> = None;
            let mut repeat = 0u8;
            for (i, point) in points.iter().enumerate() {
                let mut flag = u8::from(point.on_curve);
                if i == 0 && *overlap {
                    flag |= OVERLAP_SIMPLE;
                }
                let dx = point.x - last_x;
                let dy = point.y - last_y;
                let delta = |d: i32| i16::try_from(d).map_err(|_| corrupt("glyph coordinate is out of range"));
                if dx == 0 {
                    flag |= X_SAME_OR_POSITIVE;
                } else if dx.abs() < 256 {
                    flag |= X_SHORT | if dx > 0 { X_SAME_OR_POSITIVE } else { 0 };
                    xs.push(dx.unsigned_abs() as u8);
                } else {
                    xs.extend_from_slice(&delta(dx)?.to_be_bytes());
                }
                if dy == 0 {
                    flag |= Y_SAME_OR_POSITIVE;
                } else if dy.abs() < 256 {
                    flag |= Y_SHORT | if dy > 0 { Y_SAME_OR_POSITIVE } else { 0 };
                    ys.push(dy.unsigned_abs() as u8);
                } else {
                    ys.extend_from_slice(&delta(dy)?.to_be_bytes());
                }
                if last_flag == Some(flag) && repeat < 255 {
                    if repeat == 0 {
                        let last = flag_bytes.len() - 1;
                        flag_bytes[last] |= REPEAT;
                        flag_bytes.push(1);
                    } else {
                        let last = flag_bytes.len() - 1;
                        flag_bytes[last] += 1;
                    }
                    repeat += 1;
                } else {
                    flag_bytes.push(flag);
                    repeat = 0;
                }
                last_flag = Some(flag);
                (last_x, last_y) = (point.x, point.y);
            }
            out.extend_from_slice(&flag_bytes);
            out.extend_from_slice(&xs);
            out.extend_from_slice(&ys);
        }
        Glyph::Composite { bbox, components, instructions } => {
            out.extend_from_slice(&(-1i16).to_be_bytes());
            for v in bbox {
                out.extend_from_slice(&v.to_be_bytes());
            }
            out.extend_from_slice(components);
            if let Some(code) = instructions {
                let len = u16::try_from(code.len()).map_err(|_| corrupt("glyph instructions are too long"))?;
                out.extend_from_slice(&len.to_be_bytes());
                out.extend_from_slice(code);
            }
        }
    }
    Ok(())
}

/// `glyf` and `loca` written compactly (2-byte glyph alignment), with short offsets when they
/// fit. Returns the tables and whether `loca` uses long offsets.
pub(crate) fn compile(glyphs: &[Glyph]) -> Result<(Vec<u8>, Vec<u8>, bool), CodecError> {
    let mut glyf = Vec::new();
    let mut offsets = Vec::with_capacity(glyphs.len() + 1);
    for glyph in glyphs {
        offsets.push(glyf.len());
        write_glyph(&mut glyf, glyph)?;
        glyf.resize(glyf.len().div_ceil(2) * 2, 0);
    }
    offsets.push(glyf.len());
    let long = glyf.len() > 0x1FFFE;
    let mut loca = Vec::with_capacity(offsets.len() * if long { 4 } else { 2 });
    for offset in offsets {
        if long {
            let offset = u32::try_from(offset).map_err(|_| corrupt("glyf table exceeds 4 GiB"))?;
            loca.extend_from_slice(&offset.to_be_bytes());
        } else {
            loca.extend_from_slice(&((offset / 2) as u16).to_be_bytes());
        }
    }
    Ok((glyf, loca, long))
}

/// Rebuilt `glyf` and `loca`, the index format, and every glyph's xMin (for hmtx).
pub(crate) struct Reconstructed {
    pub(crate) glyf: Vec<u8>,
    pub(crate) loca: Vec<u8>,
    pub(crate) long_loca: bool,
    pub(crate) x_mins: Vec<i16>,
}

pub(crate) fn reconstruct(data: &[u8], max_output: usize) -> Result<Reconstructed, CodecError> {
    let short = || corrupt("WOFF2 transformed glyf header is truncated");
    let option_flags = be16(data, 2).ok_or_else(short)?;
    let num_glyphs = usize::from(be16(data, 4).ok_or_else(short)?);
    let long_loca = match be16(data, 6).ok_or_else(short)? {
        0 => false,
        1 => true,
        _ => return Err(corrupt("WOFF2 transformed glyf has an invalid index format")),
    };
    let mut at = 36usize;
    let mut take = |len: u32| -> Result<&[u8], CodecError> {
        let len = len as usize;
        let slice = data
            .get(at..at.checked_add(len).ok_or_else(short)?)
            .ok_or_else(|| corrupt("WOFF2 transformed glyf streams exceed the table"))?;
        at += len;
        Ok(slice)
    };
    let sizes: Vec<u32> = (0..7).map(|i| be32(data, 8 + 4 * i).ok_or_else(short)).collect::<Result<_, _>>()?;
    let mut n_contour = Stream::new(take(sizes[0])?, "contour count");
    let mut n_points = Stream::new(take(sizes[1])?, "point count");
    let mut flag_stream = Stream::new(take(sizes[2])?, "flag");
    let mut glyph_stream = Stream::new(take(sizes[3])?, "glyph");
    let mut composite_stream = Stream::new(take(sizes[4])?, "composite");
    let bbox_all = take(sizes[5])?;
    let mut instruction_stream = Stream::new(take(sizes[6])?, "instruction");
    let overlap_bitmap = if option_flags & 1 != 0 { Some(take(num_glyphs.div_ceil(8) as u32)?) } else { None };
    let bitmap_len = num_glyphs.div_ceil(32) * 4;
    if bbox_all.len() < bitmap_len {
        return Err(corrupt("WOFF2 glyf bbox bitmap is truncated"));
    }
    let (bbox_bitmap, bbox_rest) = bbox_all.split_at(bitmap_len);
    let mut bbox_stream = Stream::new(bbox_rest, "bbox");
    let bit = |bitmap: &[u8], i: usize| bitmap[i >> 3] & (0x80 >> (i & 7)) != 0;

    let mut glyf = Vec::new();
    let mut offsets = Vec::with_capacity(num_glyphs + 1);
    let mut x_mins = Vec::with_capacity(num_glyphs);
    for i in 0..num_glyphs {
        offsets.push(glyf.len());
        let contours = n_contour.u16()? as i16;
        let explicit = bit(bbox_bitmap, i);
        let read_bbox = |s: &mut Stream<'_>| -> Result<[i16; 4], CodecError> {
            Ok([s.u16()? as i16, s.u16()? as i16, s.u16()? as i16, s.u16()? as i16])
        };
        let glyph = match contours {
            0 => {
                if explicit {
                    return Err(corrupt("WOFF2 empty glyph has a bounding box"));
                }
                Glyph::Empty
            }
            -1 => {
                if !explicit {
                    return Err(corrupt("WOFF2 composite glyph lacks its bounding box"));
                }
                let bbox = read_bbox(&mut bbox_stream)?;
                let rest = &composite_stream.data[composite_stream.at..];
                let (len, has_instructions) =
                    component_records(rest).ok_or_else(|| corrupt("WOFF2 composite glyph data is truncated"))?;
                let components = composite_stream.bytes(len)?.to_vec();
                let instructions = if has_instructions {
                    let count = usize::from(glyph_stream.u255()?);
                    Some(instruction_stream.bytes(count)?.to_vec())
                } else {
                    None
                };
                Glyph::Composite { bbox, components, instructions }
            }
            n if n > 0 => {
                let mut end_points = Vec::with_capacity(n as usize);
                let mut total: u32 = 0;
                for _ in 0..n {
                    total += u32::from(n_points.u255()?);
                    let end = total.checked_sub(1).and_then(|e| u16::try_from(e).ok());
                    end_points.push(end.ok_or_else(|| corrupt("WOFF2 glyph has an invalid point count"))?);
                }
                let mut points = Vec::with_capacity(total as usize);
                let (mut x, mut y) = (0i32, 0i32);
                for _ in 0..total {
                    let (on_curve, dx, dy) = decode_triplet(flag_stream.u8()?, &mut glyph_stream)?;
                    x += dx;
                    y += dy;
                    points.push(Point { x, y, on_curve });
                }
                let count = usize::from(glyph_stream.u255()?);
                let instructions = instruction_stream.bytes(count)?.to_vec();
                let bbox = if explicit {
                    read_bbox(&mut bbox_stream)?
                } else {
                    computed_bbox(&points).ok_or_else(|| corrupt("WOFF2 glyph coordinates are out of range"))?
                };
                let overlap = overlap_bitmap.is_some_and(|b| bit(b, i));
                Glyph::Simple { bbox, end_points, instructions, points, overlap }
            }
            _ => return Err(corrupt("WOFF2 glyph has an invalid contour count")),
        };
        x_mins.push(glyph.x_min());
        write_glyph(&mut glyf, &glyph)?;
        glyf.resize(glyf.len().div_ceil(4) * 4, 0);
        if glyf.len() > max_output {
            return Err(crate::common::limit("WOFF2 glyf expands beyond the font size limit"));
        }
    }
    offsets.push(glyf.len());
    if !long_loca && glyf.len() > 0x1FFFE {
        return Err(corrupt("WOFF2 glyf is too large for short loca offsets"));
    }
    let mut loca = Vec::with_capacity((num_glyphs + 1) * if long_loca { 4 } else { 2 });
    for offset in offsets {
        if long_loca {
            loca.extend_from_slice(&(offset as u32).to_be_bytes());
        } else {
            loca.extend_from_slice(&((offset / 2) as u16).to_be_bytes());
        }
    }
    Ok(Reconstructed { glyf, loca, long_loca, x_mins })
}

/// The transformed hmtx (lsb arrays dropped where they equal xMin), when that saves bytes.
pub(crate) fn transform_hmtx(hmtx: &[u8], num_hmetrics: usize, x_mins: &[i16]) -> Option<Vec<u8>> {
    let num_glyphs = x_mins.len();
    if num_hmetrics == 0
        || num_hmetrics > num_glyphs
        || hmtx.len() != 4 * num_hmetrics + 2 * (num_glyphs - num_hmetrics)
    {
        return None;
    }
    let lsb = |i: usize| -> i16 {
        let at = if i < num_hmetrics { 4 * i + 2 } else { 4 * num_hmetrics + 2 * (i - num_hmetrics) };
        be16(hmtx, at).map_or(i16::MIN, |v| v as i16)
    };
    let proportional = (0..num_hmetrics).all(|i| lsb(i) == x_mins[i]);
    let monospaced = num_glyphs > num_hmetrics && (num_hmetrics..num_glyphs).all(|i| lsb(i) == x_mins[i]);
    if !proportional && !monospaced {
        return None;
    }
    let flags = u8::from(proportional) | u8::from(monospaced) << 1;
    let mut out = vec![flags];
    for i in 0..num_hmetrics {
        out.extend_from_slice(&hmtx[4 * i..4 * i + 2]);
    }
    if !proportional {
        for i in 0..num_hmetrics {
            out.extend_from_slice(&lsb(i).to_be_bytes());
        }
    }
    if !monospaced {
        out.extend_from_slice(&hmtx[4 * num_hmetrics..]);
    }
    Some(out)
}

pub(crate) fn reconstruct_hmtx(data: &[u8], num_hmetrics: usize, x_mins: &[i16]) -> Result<Vec<u8>, CodecError> {
    let num_glyphs = x_mins.len();
    let bad = || corrupt("WOFF2 transformed hmtx is malformed");
    let flags = *data.first().ok_or_else(bad)?;
    if flags & 0xFC != 0 || flags & 3 == 0 || num_hmetrics == 0 || num_hmetrics > num_glyphs {
        return Err(bad());
    }
    let mut stream = Stream::new(&data[1..], "hmtx");
    let advances: Vec<u16> = (0..num_hmetrics).map(|_| stream.u16()).collect::<Result<_, _>>().map_err(|_| bad())?;
    let mut out = Vec::with_capacity(4 * num_hmetrics + 2 * (num_glyphs - num_hmetrics));
    let mut proportional = Vec::with_capacity(num_hmetrics);
    for &x_min in &x_mins[..num_hmetrics] {
        proportional.push(if flags & 1 != 0 { x_min } else { stream.u16().map_err(|_| bad())? as i16 });
    }
    for (advance, lsb) in advances.iter().zip(&proportional) {
        out.extend_from_slice(&advance.to_be_bytes());
        out.extend_from_slice(&lsb.to_be_bytes());
    }
    for &x_min in &x_mins[num_hmetrics..] {
        let lsb = if flags & 2 != 0 { x_min } else { stream.u16().map_err(|_| bad())? as i16 };
        out.extend_from_slice(&lsb.to_be_bytes());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triplets_roundtrip_every_class() {
        let deltas = [
            (0, 0),
            (0, 5),
            (0, -1279),
            (7, 0),
            (-1279, 0),
            (1, 1),
            (-64, 64),
            (65, -3),
            (768, -768),
            (-769, 200),
            (4095, -4095),
            (4096, 1),
            (-32768, 32767),
            (65535, -65535),
            (0, 1280),
            (1280, 0),
        ];
        for (dx, dy) in deltas {
            for on_curve in [true, false] {
                let (mut flags, mut bytes) = (Vec::new(), Vec::new());
                encode_triplet(&mut flags, &mut bytes, on_curve, dx, dy);
                let mut stream = Stream::new(&bytes, "test");
                assert_eq!(decode_triplet(flags[0], &mut stream).unwrap(), (on_curve, dx, dy), "{dx},{dy}");
                assert_eq!(stream.at, bytes.len());
            }
        }
    }

    #[test]
    fn u255_roundtrip() {
        for value in [0u16, 1, 252, 253, 254, 505, 506, 761, 762, 1000, 65535] {
            let mut out = Vec::new();
            write_255_u16(&mut out, value);
            assert_eq!(Stream::new(&out, "t").u255().unwrap(), value);
        }
    }

    pub(crate) fn square(x0: i32, size: i32) -> Glyph {
        let points = vec![
            Point { x: x0, y: 0, on_curve: true },
            Point { x: x0, y: size, on_curve: true },
            Point { x: x0 + size, y: size, on_curve: false },
            Point { x: x0 + size, y: 0, on_curve: true },
        ];
        let bbox = computed_bbox(&points).unwrap();
        Glyph::Simple { bbox, end_points: vec![3], instructions: vec![0xB0, 0x01], points, overlap: false }
    }

    #[test]
    fn glyf_transform_roundtrip() {
        let mut glyphs = vec![Glyph::Empty, square(10, 500), square(-300, 2000)];
        if let Glyph::Simple { bbox, overlap, .. } = &mut glyphs[2] {
            bbox[0] -= 5;
            *overlap = true;
        }
        let mut components = Vec::new();
        components.extend_from_slice(&(MORE_COMPONENTS | ARG_1_AND_2_ARE_WORDS | WE_HAVE_INSTRUCTIONS).to_be_bytes());
        components.extend_from_slice(&[0, 1, 0, 10, 0xFF, 0xF0]);
        components.extend_from_slice(&WE_HAVE_A_SCALE.to_be_bytes());
        components.extend_from_slice(&[0, 2, 5, 6, 0x40, 0x00]);
        glyphs.push(Glyph::Composite { bbox: [-300, 0, 1700, 2000], components, instructions: Some(vec![1, 2, 3]) });

        let (transformed, glyf_len) = transform(&glyphs, false).unwrap();
        let rebuilt = reconstruct(&transformed, 1 << 20).unwrap();
        assert_eq!(rebuilt.glyf.len(), glyf_len);
        let parsed = parse_glyphs(&rebuilt.glyf, &rebuilt.loca, glyphs.len(), false).unwrap();
        assert_eq!(parsed, glyphs);
        assert_eq!(rebuilt.x_mins, vec![0, 10, -305, -300]);

        let hmtx: Vec<u8> = [(600u16, 0i16), (520, 10), (2100, -305), (2000, -300)]
            .iter()
            .flat_map(|(a, l)| [a.to_be_bytes(), l.to_be_bytes()].concat())
            .collect();
        let packed = transform_hmtx(&hmtx, 4, &rebuilt.x_mins).unwrap();
        assert_eq!(packed.len(), 1 + 8);
        assert_eq!(reconstruct_hmtx(&packed, 4, &rebuilt.x_mins).unwrap(), hmtx);
    }

    #[test]
    fn hostile_transformed_glyf_is_rejected() {
        let (transformed, _) = transform(&[square(0, 100), square(5, 50)], true).unwrap();
        for cut in [10, 40, transformed.len() - 1] {
            assert!(reconstruct(&transformed[..cut], 1 << 20).is_err());
        }
        let mut bad_format = transformed.clone();
        bad_format[7] = 9;
        assert!(reconstruct(&bad_format, 1 << 20).is_err());
        assert!(reconstruct(&transformed, 8).is_err(), "output limit");
        let mut huge = transformed;
        huge[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(reconstruct(&huge, 1 << 20).is_err());
    }
}
