//! mozjpeg: lossless coefficient transcoding and lossy encoding.

use std::ffi::{c_int, c_uint};
use std::mem;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;

use image::RgbaImage;
use lighter_plugin_sdk::CodecError;
use mozjpeg_sys as ffi;

/// Fatal libjpeg error carried through the unwind.
struct Fatal(String);

#[repr(C)]
struct ErrorState {
    mgr: ffi::jpeg_error_mgr,
    /// Warnings that mean data was lost (premature end, corrupt entropy data).
    damage: Option<c_int>,
}

impl ErrorState {
    fn new() -> Box<Self> {
        // SAFETY: jpeg_error_mgr is a plain C struct; all-zero is a valid starting state that
        // jpeg_std_error fills in.
        let mut state = Box::new(ErrorState { mgr: unsafe { mem::zeroed() }, damage: None });
        // SAFETY: the pointer is to a live, owned error manager.
        unsafe { ffi::jpeg_std_error(&mut state.mgr) };
        state.mgr.error_exit = Some(error_exit);
        state.mgr.emit_message = Some(emit_message);
        state
    }
}

fn message(cinfo: &mut ffi::jpeg_common_struct) -> String {
    // SAFETY: cinfo.err points at our ErrorState for every struct created here.
    let err = unsafe { &*cinfo.err };
    match err.format_message {
        Some(format) => {
            let mut buffer = [0u8; 80];
            // SAFETY: format_message writes at most 80 bytes (JMSG_LENGTH_MAX) into the buffer;
            // the binding declares it as a shared reference although C writes through it, so the
            // function is called through a pointer type that says so.
            unsafe {
                let f = mem::transmute::<
                    unsafe extern "C-unwind" fn(&mut ffi::jpeg_common_struct, &[u8; 80]),
                    unsafe extern "C-unwind" fn(&mut ffi::jpeg_common_struct, &mut [u8; 80]),
                >(format);
                f(cinfo, &mut buffer);
            }
            let end = buffer.iter().position(|&b| b == 0).unwrap_or(buffer.len());
            String::from_utf8_lossy(&buffer[..end]).into_owned()
        }
        None => format!("libjpeg error {}", err.msg_code),
    }
}

extern "C-unwind" fn error_exit(cinfo: &mut ffi::jpeg_common_struct) {
    let msg = message(cinfo);
    std::panic::resume_unwind(Box::new(Fatal(msg)));
}

extern "C-unwind" fn emit_message(cinfo: &mut ffi::jpeg_common_struct, level: c_int) {
    if level >= 0 {
        return;
    }
    // SAFETY: cinfo.err is the first field of our repr(C) ErrorState.
    let state = unsafe { &mut *cinfo.err.cast::<ErrorState>() };
    let code = state.mgr.msg_code;
    if [ffi::JWRN_HIT_MARKER, ffi::JWRN_HUFF_BAD_CODE, ffi::JWRN_MUST_RESYNC, ffi::JWRN_NOT_SEQUENTIAL].contains(&code)
    {
        state.damage.get_or_insert(code);
    }
}

/// Destination manager that appends to a Vec.
#[repr(C)]
struct VecDest {
    mgr: ffi::jpeg_destination_mgr,
    out: Vec<u8>,
    chunk: Vec<u8>,
}

impl VecDest {
    const CHUNK: usize = 1 << 16;

    fn new(capacity: usize) -> Box<Self> {
        let mut d = Box::new(VecDest {
            mgr: ffi::jpeg_destination_mgr {
                next_output_byte: ptr::null_mut(),
                free_in_buffer: 0,
                init_destination: Some(dest_init),
                empty_output_buffer: Some(dest_empty),
                term_destination: Some(dest_term),
            },
            out: Vec::with_capacity(capacity),
            chunk: vec![0; Self::CHUNK],
        });
        d.mgr.next_output_byte = d.chunk.as_mut_ptr();
        d.mgr.free_in_buffer = Self::CHUNK;
        d
    }
}

fn dest(cinfo: &mut ffi::jpeg_compress_struct) -> &mut VecDest {
    // SAFETY: cinfo.dest is the first field of a live VecDest for every compressor created here.
    unsafe { &mut *cinfo.dest.cast::<VecDest>() }
}

extern "C-unwind" fn dest_init(cinfo: &mut ffi::jpeg_compress_struct) {
    let d = dest(cinfo);
    d.mgr.next_output_byte = d.chunk.as_mut_ptr();
    d.mgr.free_in_buffer = d.chunk.len();
}

extern "C-unwind" fn dest_empty(cinfo: &mut ffi::jpeg_compress_struct) -> ffi::boolean {
    let d = dest(cinfo);
    d.out.extend_from_slice(&d.chunk);
    d.mgr.next_output_byte = d.chunk.as_mut_ptr();
    d.mgr.free_in_buffer = d.chunk.len();
    1
}

extern "C-unwind" fn dest_term(cinfo: &mut ffi::jpeg_compress_struct) {
    let d = dest(cinfo);
    let used = d.chunk.len() - d.mgr.free_in_buffer;
    d.out.extend_from_slice(&d.chunk[..used]);
    d.mgr.free_in_buffer = d.chunk.len();
}

/// Owns libjpeg objects so they are destroyed on every exit path, including unwinds.
struct Decompressor {
    cinfo: Box<ffi::jpeg_decompress_struct>,
    _err: Box<ErrorState>,
}

impl Decompressor {
    fn new() -> Self {
        let mut err = ErrorState::new();
        // SAFETY: zeroed is the documented pre-create state; jpeg_CreateDecompress initializes it.
        let mut cinfo: Box<ffi::jpeg_decompress_struct> = Box::new(unsafe { mem::zeroed() });
        cinfo.common.err = &mut err.mgr;
        // SAFETY: cinfo is zeroed and has a valid error manager; size matches the struct.
        unsafe {
            ffi::jpeg_CreateDecompress(
                &mut *cinfo,
                ffi::JPEG_LIB_VERSION,
                mem::size_of::<ffi::jpeg_decompress_struct>(),
            )
        };
        Self { cinfo, _err: err }
    }

    fn damage(&self) -> Option<c_int> {
        // SAFETY: err points at the ErrorState owned by self.
        unsafe { (*self.cinfo.common.err.cast::<ErrorState>()).damage }
    }
}

impl Drop for Decompressor {
    fn drop(&mut self) {
        // SAFETY: the struct was created by jpeg_CreateDecompress; destroy is valid in any state.
        unsafe { ffi::jpeg_destroy_decompress(&mut self.cinfo) };
    }
}

struct Compressor {
    cinfo: Box<ffi::jpeg_compress_struct>,
    _err: Box<ErrorState>,
    dest: Box<VecDest>,
}

impl Compressor {
    fn new(capacity: usize) -> Self {
        let mut err = ErrorState::new();
        // SAFETY: as for Decompressor.
        let mut cinfo: Box<ffi::jpeg_compress_struct> = Box::new(unsafe { mem::zeroed() });
        cinfo.common.err = &mut err.mgr;
        // SAFETY: cinfo is zeroed with a valid error manager.
        unsafe {
            ffi::jpeg_CreateCompress(&mut *cinfo, ffi::JPEG_LIB_VERSION, mem::size_of::<ffi::jpeg_compress_struct>())
        };
        let mut dest = VecDest::new(capacity);
        cinfo.dest = &mut dest.mgr;
        Self { cinfo, _err: err, dest }
    }

    fn write_marker(&mut self, marker: u8, data: &[u8]) {
        // SAFETY: called between jpeg_start/write_coefficients and the first scanline, data is
        // a live slice of at most 65533 bytes (callers split ICC and check XMP).
        unsafe { ffi::jpeg_write_marker(&mut self.cinfo, c_int::from(marker), data.as_ptr(), data.len() as c_uint) };
    }
}

impl Drop for Compressor {
    fn drop(&mut self) {
        // SAFETY: created by jpeg_CreateCompress.
        unsafe { ffi::jpeg_destroy_compress(&mut self.cinfo) };
    }
}

fn run<T>(f: impl FnOnce() -> Result<T, CodecError>) -> Result<T, CodecError> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(payload) => match payload.downcast::<Fatal>() {
            Ok(fatal) => Err(classify(&fatal.0)),
            Err(other) => std::panic::resume_unwind(other),
        },
    }
}

fn classify(msg: &str) -> CodecError {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("insufficient memory") || lower.contains("maximum supported image dimension") {
        CodecError::LimitExceeded(format!("JPEG: {msg}"))
    } else {
        CodecError::Corrupt(format!("JPEG: {msg}"))
    }
}

/// Marker segments to write: (APPn/COM code, payload).
pub(crate) type Markers = Vec<(u8, Vec<u8>)>;

pub(crate) struct Transcoded {
    pub progressive: Vec<u8>,
    /// Baseline (sequential, optimized Huffman) output, when requested.
    pub baseline: Option<Vec<u8>>,
    /// Preview rendered from the coefficients (see [`TranscodeOptions::preview`]).
    pub preview: Option<RgbaImage>,
}

/// What [`transcode`] produces besides the progressive file.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TranscodeOptions {
    /// Also produce a sequential file (smaller for tiny images).
    pub baseline: bool,
    /// Render a preview at least this many pixels on its long side (or the full size) from
    /// the coefficients the transcode reads anyway.
    pub preview: Option<u32>,
    /// The source has an Adobe APP14 marker; without one, CMYK data is not inverted and no
    /// Adobe marker may be added.
    pub adobe: bool,
}

/// Re-codes the entropy layer of a JPEG without touching coefficients: bit-exact pixels.
pub(crate) fn transcode(data: &[u8], markers: &Markers, opts: TranscodeOptions) -> Result<Transcoded, CodecError> {
    run(|| {
        let mut d = Decompressor::new();
        // SAFETY: data outlives the decompressor's use of it (d is dropped in this scope).
        unsafe {
            ffi::jpeg_mem_src(&mut d.cinfo, data.as_ptr(), data.len() as _);
            ffi::jpeg_read_header(&mut d.cinfo, 1);
        }
        // SAFETY: header has been read.
        let coefs = unsafe { ffi::jpeg_read_coefficients(&mut d.cinfo) };
        if coefs.is_null() {
            return Err(CodecError::Corrupt("JPEG: coefficients could not be read".into()));
        }
        if let Some(code) = d.damage() {
            return Err(CodecError::Corrupt(format!("JPEG data is damaged or truncated (libjpeg warning {code})")));
        }
        let preview = opts.preview.map(|edge| coefficient_preview(&mut d, coefs, edge));
        let encode = |progressive: bool| -> Result<Vec<u8>, CodecError> {
            let mut c = Compressor::new(data.len());
            // SAFETY: both structs are live; coefs belongs to d and stays valid until d finishes.
            unsafe {
                ffi::jpeg_copy_critical_parameters(&d.cinfo, &mut c.cinfo);
                c.cinfo.optimize_coding = 1;
                if !opts.adobe
                    && matches!(c.cinfo.jpeg_color_space, ffi::J_COLOR_SPACE::JCS_CMYK | ffi::J_COLOR_SPACE::JCS_YCCK)
                {
                    c.cinfo.write_Adobe_marker = 0;
                }
                if progressive {
                    ffi::jpeg_simple_progression(&mut c.cinfo);
                } else {
                    c.cinfo.num_scans = 0;
                    c.cinfo.scan_info = ptr::null();
                    ffi::jpeg_c_set_bool_param(&mut c.cinfo, ffi::JBOOLEAN_OPTIMIZE_SCANS, 0);
                }
                ffi::jpeg_write_coefficients(&mut c.cinfo, coefs);
            }
            for (m, payload) in markers {
                c.write_marker(*m, payload);
            }
            // SAFETY: all coefficients are supplied by jpeg_write_coefficients.
            unsafe { ffi::jpeg_finish_compress(&mut c.cinfo) };
            Ok(mem::take(&mut c.dest.out))
        };
        let progressive = encode(true)?;
        let baseline = if opts.baseline { Some(encode(false)?) } else { None };
        // SAFETY: decompression is complete.
        unsafe { ffi::jpeg_finish_decompress(&mut d.cinfo) };
        Ok(Transcoded { progressive, baseline, preview })
    })
}

/// A preview of a JPEG at least `edge` pixels on its long side (or full size), rendered from
/// its DCT coefficients without a full decode.
pub(crate) fn preview(data: &[u8], edge: u32) -> Result<RgbaImage, CodecError> {
    run(|| {
        let mut d = Decompressor::new();
        // SAFETY: data outlives the decompressor's use of it (d is dropped in this scope).
        unsafe {
            ffi::jpeg_mem_src(&mut d.cinfo, data.as_ptr(), data.len() as _);
            ffi::jpeg_read_header(&mut d.cinfo, 1);
        }
        // SAFETY: header has been read.
        let coefs = unsafe { ffi::jpeg_read_coefficients(&mut d.cinfo) };
        if coefs.is_null() {
            return Err(CodecError::Corrupt("JPEG: coefficients could not be read".into()));
        }
        let img = coefficient_preview(&mut d, coefs, edge);
        // SAFETY: all coefficients were read; this releases them.
        unsafe { ffi::jpeg_finish_decompress(&mut d.cinfo) };
        Ok(img)
    })
}

/// Box-filter weights that take an 8-point IDCT straight to `k` (1, 2, 4 or 8) averaged
/// samples per block side: `basis[i][u]` is the mean of the JPEG IDCT basis `u` over output
/// sample `i`'s 8/k pixels, so rendering at k/8 scale equals decoding and area-averaging.
fn reduced_basis(k: usize) -> Vec<[f32; 8]> {
    let r = 8 / k;
    (0..k)
        .map(|i| {
            let mut row = [0f32; 8];
            for (u, w) in row.iter_mut().enumerate() {
                let c = if u == 0 { std::f64::consts::FRAC_1_SQRT_2 } else { 1.0 };
                let sum: f64 =
                    (i * r..(i + 1) * r).map(|x| (((2 * x + 1) * u) as f64 * std::f64::consts::PI / 16.0).cos()).sum();
                *w = (c / 2.0 * sum / r as f64) as f32;
            }
            row
        })
        .collect()
}

/// Renders the image at k/8 scale (k = 1, 2, 4 or 8, the smallest that reaches `edge` on the
/// long side) from the coefficients, with the reduced IDCT of [`reduced_basis`]. At k = 1 this
/// is the DC image, which costs almost nothing.
fn coefficient_preview(d: &mut Decompressor, coefs: *mut *mut ffi::jvirt_barray_control, edge: u32) -> RgbaImage {
    let n = d.cinfo.num_components.clamp(1, 4) as usize;
    // SAFETY: comp_info has num_components entries after jpeg_read_header.
    let comps: Vec<ffi::jpeg_component_info> = (0..n).map(|i| unsafe { ptr::read(d.cinfo.comp_info.add(i)) }).collect();
    let max_h = comps.iter().map(|c| c.h_samp_factor).max().unwrap_or(1).max(1) as usize;
    let max_v = comps.iter().map(|c| c.v_samp_factor).max().unwrap_or(1).max(1) as usize;
    let (w, h) = (d.cinfo.image_width as usize, d.cinfo.image_height as usize);
    let long = w.max(h);
    let k = [1usize, 2, 4].into_iter().find(|&k| (long * k).div_ceil(8) >= edge as usize).unwrap_or(8);
    let basis = reduced_basis(k);
    let out_w = (w * k).div_ceil(8).max(1);
    let out_h = (h * k).div_ceil(8).max(1);
    // Each component at k samples per block side.
    let mut planes: Vec<Vec<u8>> = Vec::with_capacity(n);
    for (ci, comp) in comps.iter().enumerate() {
        let (bw, bh) = (comp.width_in_blocks as usize, comp.height_in_blocks as usize);
        let stride = bw * k;
        let mut q = [1f32; 64];
        if !comp.quant_table.is_null() {
            // SAFETY: quant_table is set for every component after jpeg_read_coefficients;
            // quantval is in natural order like the coefficients.
            let table = unsafe { &(*comp.quant_table).quantval };
            for (q, &t) in q.iter_mut().zip(table) {
                *q = f32::from(t);
            }
        }
        let mut plane = vec![0u8; stride * bh * k];
        let mut tmp = [[0f32; 8]; 8];
        for row in 0..bh {
            // SAFETY: access_virt_barray is provided by the memory manager; row < height_in_blocks.
            let blocks = unsafe {
                let mem = &*d.cinfo.common.mem;
                let access = mem.access_virt_barray.expect("libjpeg memory manager");
                access(&mut d.cinfo.common, *coefs.add(ci), row as c_uint, 1, 0)
            };
            // SAFETY: the returned row holds width_in_blocks blocks.
            let blocks = unsafe { std::slice::from_raw_parts(*blocks, bw) };
            for (bx, b) in blocks.iter().enumerate() {
                if k == 1 {
                    plane[row * stride + bx] = (f32::from(b[0]) * q[0] / 8.0 + 128.5).clamp(0.0, 255.0) as u8;
                    continue;
                }
                // Horizontal pass per frequency row v, then vertical per output row.
                for (v, t) in tmp.iter_mut().enumerate() {
                    for (i, out) in t.iter_mut().take(k).enumerate() {
                        *out = (0..8).map(|u| basis[i][u] * f32::from(b[v * 8 + u]) * q[v * 8 + u]).sum();
                    }
                }
                for (j, wj) in basis.iter().enumerate() {
                    let at = (row * k + j) * stride + bx * k;
                    for i in 0..k {
                        let s: f32 = (0..8).map(|v| wj[v] * tmp[v][i]).sum();
                        plane[at + i] = (s + 128.5).clamp(0.0, 255.0) as u8;
                    }
                }
            }
        }
        planes.push(plane);
    }
    let ycc = matches!(d.cinfo.jpeg_color_space, ffi::J_COLOR_SPACE::JCS_YCbCr | ffi::J_COLOR_SPACE::JCS_YCCK);
    let mut img = RgbaImage::new(out_w as u32, out_h as u32);
    for (y, line) in img.as_mut().chunks_exact_mut(out_w * 4).enumerate() {
        for (x, px) in line.chunks_exact_mut(4).enumerate() {
            let sample = |ci: usize| -> f32 {
                let c = &comps[ci];
                let (pw, ph) = (c.width_in_blocks as usize * k, c.height_in_blocks as usize * k);
                let sx = (x * c.h_samp_factor as usize / max_h).min(pw - 1);
                let sy = (y * c.v_samp_factor as usize / max_v).min(ph - 1);
                f32::from(planes[ci][sy * pw + sx])
            };
            let rgba = match n {
                1 | 2 => {
                    let v = sample(0) as u8;
                    [v, v, v, 255]
                }
                _ => {
                    let (a, b, c) = (sample(0), sample(1), sample(2));
                    let (mut r, mut g, mut bl) = if ycc {
                        (
                            a + 1.402 * (c - 128.0),
                            a - 0.344_136 * (b - 128.0) - 0.714_136 * (c - 128.0),
                            a + 1.772 * (b - 128.0),
                        )
                    } else {
                        (a, b, c)
                    };
                    if n == 4 {
                        // Adobe CMYK/YCCK is stored inverted.
                        let k = sample(3) / 255.0;
                        r *= k;
                        g *= k;
                        bl *= k;
                    }
                    [r.clamp(0.0, 255.0) as u8, g.clamp(0.0, 255.0) as u8, bl.clamp(0.0, 255.0) as u8, 255]
                }
            };
            px.copy_from_slice(&rgba);
        }
    }
    img
}

/// Chroma subsampling for lossy encodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Subsampling {
    S444,
    S422,
    S420,
}

impl Subsampling {
    pub(crate) fn from_factors(f: (u8, u8)) -> Self {
        match f {
            (1, 1) => Subsampling::S444,
            (2, 1) => Subsampling::S422,
            _ => Subsampling::S420,
        }
    }
}

/// Lossy mozjpeg encode (progressive, trellis, optimized scans) of RGBA pixels. Alpha is
/// ignored; images with transparency never get here (see `Job::target`).
pub(crate) fn encode(
    img: &RgbaImage,
    quality: f32,
    gray: bool,
    subsampling: Subsampling,
    markers: &Markers,
) -> Result<Vec<u8>, CodecError> {
    encode_with(img, quality, gray, subsampling, markers, ffi::JCP_MAX_COMPRESSION)
}

fn encode_with(
    img: &RgbaImage,
    quality: f32,
    gray: bool,
    subsampling: Subsampling,
    markers: &Markers,
    profile: ffi::JINT_COMPRESS_PROFILE_VALUE,
) -> Result<Vec<u8>, CodecError> {
    let (w, h) = img.dimensions();
    run(|| {
        let mut c = Compressor::new((w as usize * h as usize) / 4);
        c.cinfo.image_width = w;
        c.cinfo.image_height = h;
        c.cinfo.input_components = if gray { 1 } else { 4 };
        c.cinfo.in_color_space =
            if gray { ffi::J_COLOR_SPACE::JCS_GRAYSCALE } else { ffi::J_COLOR_SPACE::JCS_EXT_RGBA };
        // SAFETY: fields above are set as jpeg_set_defaults requires; the profile is read by it.
        unsafe {
            ffi::jpeg_c_set_int_param(&mut c.cinfo, ffi::J_INT_PARAM::JINT_COMPRESS_PROFILE, profile as c_int);
            ffi::jpeg_set_defaults(&mut c.cinfo);
            ffi::jpeg_set_quality(&mut c.cinfo, quality.round().clamp(1.0, 100.0) as c_int, 0);
        }
        if !gray {
            let (h0, v0) = match subsampling {
                Subsampling::S444 => (1, 1),
                Subsampling::S422 => (2, 1),
                Subsampling::S420 => (2, 2),
            };
            // SAFETY: jpeg_set_defaults allocated three component infos for YCbCr output.
            unsafe {
                let comps = std::slice::from_raw_parts_mut(c.cinfo.comp_info, 3);
                comps[0].h_samp_factor = h0;
                comps[0].v_samp_factor = v0;
                for comp in &mut comps[1..] {
                    comp.h_samp_factor = 1;
                    comp.v_samp_factor = 1;
                }
            }
        }
        // SAFETY: parameters are complete.
        unsafe { ffi::jpeg_start_compress(&mut c.cinfo, 1) };
        for (m, payload) in markers {
            c.write_marker(*m, payload);
        }
        let gray_rows: Vec<u8>;
        let (src, stride): (&[u8], usize) = if gray {
            gray_rows = img.as_raw().chunks_exact(4).map(|p| p[0]).collect();
            (&gray_rows, w as usize)
        } else {
            (img.as_raw(), w as usize * 4)
        };
        let mut rows: Vec<*const u8> = Vec::with_capacity(16);
        while c.cinfo.next_scanline < h {
            rows.clear();
            let start = c.cinfo.next_scanline as usize;
            let end = (start + 16).min(h as usize);
            for r in start..end {
                rows.push(src[r * stride..].as_ptr());
            }
            // SAFETY: each pointer addresses a full input row that outlives the call.
            unsafe { ffi::jpeg_write_scanlines(&mut c.cinfo, rows.as_ptr(), rows.len() as c_uint) };
        }
        // SAFETY: all scanlines written.
        unsafe { ffi::jpeg_finish_compress(&mut c.cinfo) };
        Ok(mem::take(&mut c.dest.out))
    })
}

/// A JPEG as cameras and most software write it: baseline with the standard Huffman tables.
#[cfg(test)]
pub(crate) fn encode_plain(img: &RgbaImage, quality: f32, markers: &Markers) -> Vec<u8> {
    encode_with(img, quality, false, Subsampling::S420, markers, ffi::JCP_FASTEST).expect("plain JPEG encodes")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn photo(w: u32, h: u32) -> RgbaImage {
        RgbaImage::from_fn(w, h, |x, y| {
            let n = ((x * 7919 + y * 104_729) % 17) as u8;
            image::Rgba([(x * 255 / w) as u8 ^ n, (y * 255 / h) as u8, ((x + y) % 256) as u8, 255])
        })
    }

    #[test]
    fn lossy_then_lossless_transcode_is_bit_exact() {
        let img = photo(200, 120);
        let jpeg = encode(&img, 90.0, false, Subsampling::S420, &Vec::new()).unwrap();
        let opts = TranscodeOptions { baseline: true, preview: Some(20), adobe: false };
        let t = transcode(&jpeg, &vec![(0xFE, b"hi".to_vec())], opts).unwrap();
        let a = crate::decode::decode_jpeg_pixels(&jpeg, 200, 120).unwrap();
        for out in [&t.progressive, t.baseline.as_ref().unwrap()] {
            let b = crate::decode::decode_jpeg_pixels(out, 200, 120).unwrap();
            assert!(a == b, "transcode changed pixels");
        }
        // 1/8 scale reaches 20 px: the DC image.
        assert_eq!(t.preview.unwrap().dimensions(), (25, 15));
        assert!(t.progressive.windows(4).any(|w| w == [0xFF, 0xFE, 0, 4]));
    }

    /// Averages `r`×`r` boxes of `img` (clipped at the edges) into a `w`×`h` image.
    fn box_average(img: &RgbaImage, r: u32, w: u32, h: u32) -> RgbaImage {
        RgbaImage::from_fn(w, h, |x, y| {
            let (mut sum, mut n) = ([0u32; 4], 0u32);
            for sy in y * r..((y + 1) * r).min(img.height()) {
                for sx in x * r..((x + 1) * r).min(img.width()) {
                    for (s, v) in sum.iter_mut().zip(img.get_pixel(sx, sy).0) {
                        *s += u32::from(v);
                    }
                    n += 1;
                }
            }
            image::Rgba(sum.map(|s| ((s + n / 2) / n) as u8))
        })
    }

    /// Mean absolute difference per channel.
    fn mean_diff(a: &RgbaImage, b: &RgbaImage) -> f64 {
        let n = a.as_raw().len() as f64;
        a.as_raw().iter().zip(b.as_raw()).map(|(x, y)| f64::from(x.abs_diff(*y))).sum::<f64>() / n
    }

    #[test]
    fn coefficient_previews_match_the_decoded_image() {
        let img = photo(203, 117);
        let jpeg = encode(&img, 92.0, false, Subsampling::S444, &Vec::new()).unwrap();
        let full = crate::decode::decode_jpeg_pixels(&jpeg, 203, 117).unwrap();
        for (edge, r, size) in
            [(20, 8, (26, 15)), (40, 4, (51, 30)), (90, 2, (102, 59)), (150, 1, (203, 117)), (4096, 1, (203, 117))]
        {
            let p = preview(&jpeg, edge).unwrap();
            assert_eq!(p.dimensions(), size, "edge {edge}");
            // Rendering at k/8 scale equals decoding and area-averaging.
            let reference = box_average(&full, r, size.0, size.1);
            let diff = mean_diff(&p, &reference);
            assert!(diff < 2.5, "edge {edge}: mean difference {diff:.2}");
        }
        assert!(matches!(preview(&jpeg[..40], 64), Err(CodecError::Corrupt(_))));
    }

    #[test]
    fn truncated_jpeg_is_corrupt() {
        let jpeg = encode(&photo(256, 256), 85.0, false, Subsampling::S420, &Vec::new()).unwrap();
        let err = transcode(&jpeg[..jpeg.len() / 2], &Vec::new(), TranscodeOptions::default())
            .err()
            .expect("truncated input must fail");
        assert!(matches!(err, CodecError::Corrupt(_)), "{err:?}");
        let err = transcode(b"\xFF\xD8\xFF\xDB\x00", &Vec::new(), TranscodeOptions::default())
            .err()
            .expect("garbage must fail");
        assert!(matches!(err, CodecError::Corrupt(_)), "{err:?}");
    }

    #[test]
    fn grayscale_encode() {
        let img = RgbaImage::from_fn(64, 64, |x, _| image::Rgba([x as u8 * 4, x as u8 * 4, x as u8 * 4, 255]));
        let jpeg = encode(&img, 80.0, true, Subsampling::S420, &Vec::new()).unwrap();
        let info = crate::container::jpeg::parse(&jpeg).unwrap();
        assert!(info.is_gray());
    }
}
