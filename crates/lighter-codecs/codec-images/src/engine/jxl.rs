//! libjxl (vendored via `jpegxl-src`): lossless and lossy encoding of pixels, lossless
//! recompression of JPEG files and restoring such files to the original JPEG. Pixel decoding
//! uses jxl-oxide (`crate::decode`).

use std::ffi::{c_int, c_void};
use std::ptr;

use lighter_plugin_sdk::CodecError;

use crate::raster::Picture;

#[allow(non_camel_case_types)]
type JXL_BOOL = c_int;

#[repr(C)]
struct JxlEncoder {
    _opaque: [u8; 0],
}

#[repr(C)]
struct JxlEncoderFrameSettings {
    _opaque: [u8; 0],
}

#[repr(C)]
struct JxlDecoder {
    _opaque: [u8; 0],
}

const JXL_DEC_SUCCESS: c_int = 0;
const JXL_DEC_ERROR: c_int = 1;
const JXL_DEC_NEED_MORE_INPUT: c_int = 2;
const JXL_DEC_NEED_IMAGE_OUT_BUFFER: c_int = 5;
const JXL_DEC_JPEG_NEED_MORE_OUTPUT: c_int = 6;
const JXL_DEC_FULL_IMAGE: c_int = 0x1000;
const JXL_DEC_JPEG_RECONSTRUCTION: c_int = 0x2000;

#[repr(C)]
#[derive(Clone, Copy)]
struct JxlPixelFormat {
    num_channels: u32,
    data_type: u32,
    endianness: u32,
    align: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct JxlPreviewHeader {
    xsize: u32,
    ysize: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct JxlAnimationHeader {
    tps_numerator: u32,
    tps_denominator: u32,
    num_loops: u32,
    have_timecodes: JXL_BOOL,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct JxlBasicInfo {
    have_container: JXL_BOOL,
    xsize: u32,
    ysize: u32,
    bits_per_sample: u32,
    exponent_bits_per_sample: u32,
    intensity_target: f32,
    min_nits: f32,
    relative_to_max_display: JXL_BOOL,
    linear_below: f32,
    uses_original_profile: JXL_BOOL,
    have_preview: JXL_BOOL,
    have_animation: JXL_BOOL,
    orientation: u32,
    num_color_channels: u32,
    num_extra_channels: u32,
    alpha_bits: u32,
    alpha_exponent_bits: u32,
    alpha_premultiplied: JXL_BOOL,
    preview: JxlPreviewHeader,
    animation: JxlAnimationHeader,
    intrinsic_xsize: u32,
    intrinsic_ysize: u32,
    padding: [u8; 100],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct JxlBlendInfo {
    blendmode: u32,
    source: u32,
    alpha: u32,
    clamp: JXL_BOOL,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct JxlLayerInfo {
    have_crop: JXL_BOOL,
    crop_x0: i32,
    crop_y0: i32,
    xsize: u32,
    ysize: u32,
    blend_info: JxlBlendInfo,
    save_as_reference: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct JxlFrameHeader {
    duration: u32,
    timecode: u32,
    name_length: u32,
    is_last: JXL_BOOL,
    layer_info: JxlLayerInfo,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct JxlColorEncoding {
    color_space: u32,
    white_point: u32,
    white_point_xy: [f64; 2],
    primaries: u32,
    primaries_red_xy: [f64; 2],
    primaries_green_xy: [f64; 2],
    primaries_blue_xy: [f64; 2],
    transfer_function: u32,
    gamma: f64,
    rendering_intent: u32,
}

type JxlParallelRunner = unsafe extern "C" fn(
    runner_opaque: *mut c_void,
    jpegxl_opaque: *mut c_void,
    init: *mut c_void,
    func: *mut c_void,
    start_range: u32,
    end_range: u32,
) -> c_int;

const JXL_ENC_SUCCESS: c_int = 0;
const JXL_ENC_NEED_MORE_OUTPUT: c_int = 2;
const JXL_TYPE_UINT8: u32 = 2;
const JXL_TYPE_UINT16: u32 = 3;
const JXL_NATIVE_ENDIAN: u32 = 0;
const JXL_ENC_ERR_OOM: c_int = 2;
const JXL_ENC_ERR_JBRD: c_int = 3;
const JXL_ENC_ERR_BAD_INPUT: c_int = 4;
const JXL_ENC_ERR_NOT_SUPPORTED: c_int = 0x80;

const SETTING_EFFORT: c_int = 0;
const SETTING_KEEP_INVISIBLE: c_int = 12;
const SETTING_BROTLI_EFFORT: c_int = 32;
const SETTING_JPEG_KEEP_EXIF: c_int = 35;
const SETTING_JPEG_KEEP_XMP: c_int = 36;
const SETTING_JPEG_KEEP_JUMBF: c_int = 37;

unsafe extern "C" {
    fn JxlEncoderCreate(memory_manager: *const c_void) -> *mut JxlEncoder;
    fn JxlEncoderDestroy(enc: *mut JxlEncoder);
    fn JxlEncoderSetParallelRunner(enc: *mut JxlEncoder, runner: JxlParallelRunner, opaque: *mut c_void) -> c_int;
    fn JxlEncoderGetError(enc: *mut JxlEncoder) -> c_int;
    fn JxlEncoderProcessOutput(enc: *mut JxlEncoder, next_out: *mut *mut u8, avail_out: *mut usize) -> c_int;
    fn JxlEncoderFrameSettingsCreate(
        enc: *mut JxlEncoder,
        source: *const JxlEncoderFrameSettings,
    ) -> *mut JxlEncoderFrameSettings;
    fn JxlEncoderFrameSettingsSetOption(settings: *mut JxlEncoderFrameSettings, option: c_int, value: i64) -> c_int;
    fn JxlEncoderSetFrameLossless(settings: *mut JxlEncoderFrameSettings, lossless: JXL_BOOL) -> c_int;
    fn JxlEncoderSetFrameDistance(settings: *mut JxlEncoderFrameSettings, distance: f32) -> c_int;
    fn JxlEncoderDistanceFromQuality(quality: f32) -> f32;
    fn JxlEncoderInitBasicInfo(info: *mut JxlBasicInfo);
    fn JxlEncoderSetBasicInfo(enc: *mut JxlEncoder, info: *const JxlBasicInfo) -> c_int;
    fn JxlEncoderInitFrameHeader(header: *mut JxlFrameHeader);
    fn JxlEncoderSetFrameHeader(settings: *mut JxlEncoderFrameSettings, header: *const JxlFrameHeader) -> c_int;
    fn JxlColorEncodingSetToSRGB(ce: *mut JxlColorEncoding, is_gray: JXL_BOOL);
    fn JxlEncoderSetColorEncoding(enc: *mut JxlEncoder, ce: *const JxlColorEncoding) -> c_int;
    fn JxlEncoderSetICCProfile(enc: *mut JxlEncoder, icc: *const u8, size: usize) -> c_int;
    fn JxlEncoderAddImageFrame(
        settings: *const JxlEncoderFrameSettings,
        format: *const JxlPixelFormat,
        buffer: *const c_void,
        size: usize,
    ) -> c_int;
    fn JxlEncoderAddJPEGFrame(settings: *const JxlEncoderFrameSettings, buffer: *const u8, size: usize) -> c_int;
    fn JxlEncoderStoreJPEGMetadata(enc: *mut JxlEncoder, store: JXL_BOOL) -> c_int;
    fn JxlEncoderUseContainer(enc: *mut JxlEncoder, use_container: JXL_BOOL) -> c_int;
    fn JxlEncoderCloseInput(enc: *mut JxlEncoder);

    fn JxlThreadParallelRunner(
        runner_opaque: *mut c_void,
        jpegxl_opaque: *mut c_void,
        init: *mut c_void,
        func: *mut c_void,
        start_range: u32,
        end_range: u32,
    ) -> c_int;
    fn JxlThreadParallelRunnerCreate(memory_manager: *const c_void, num_worker_threads: usize) -> *mut c_void;
    fn JxlDecoderCreate(memory_manager: *const c_void) -> *mut JxlDecoder;
    fn JxlDecoderDestroy(dec: *mut JxlDecoder);
    fn JxlDecoderSubscribeEvents(dec: *mut JxlDecoder, events_wanted: c_int) -> c_int;
    fn JxlDecoderSetInput(dec: *mut JxlDecoder, data: *const u8, size: usize) -> c_int;
    fn JxlDecoderCloseInput(dec: *mut JxlDecoder);
    fn JxlDecoderProcessInput(dec: *mut JxlDecoder) -> c_int;
    fn JxlDecoderSetJPEGBuffer(dec: *mut JxlDecoder, data: *mut u8, size: usize) -> c_int;
    fn JxlDecoderReleaseJPEGBuffer(dec: *mut JxlDecoder) -> usize;
    fn JxlThreadParallelRunnerDestroy(runner: *mut c_void);
}

/// Owns an encoder and its thread pool.
struct Encoder {
    enc: *mut JxlEncoder,
    runner: *mut c_void,
}

impl Encoder {
    fn new(threads: usize) -> Result<Self, CodecError> {
        // SAFETY: a null memory manager selects libjxl's default allocator.
        let enc = unsafe { JxlEncoderCreate(ptr::null()) };
        if enc.is_null() {
            return Err(CodecError::LimitExceeded("libjxl could not allocate an encoder".into()));
        }
        let mut this = Self { enc, runner: ptr::null_mut() };
        if threads > 1 {
            // SAFETY: creates a pool owned by `this` and destroyed in Drop after the encoder.
            this.runner = unsafe { JxlThreadParallelRunnerCreate(ptr::null(), threads) };
            if !this.runner.is_null() {
                // SAFETY: the runner outlives the encoder (Drop order below).
                this.status(unsafe { JxlEncoderSetParallelRunner(enc, JxlThreadParallelRunner, this.runner) })?;
            }
        }
        Ok(this)
    }

    fn status(&self, s: c_int) -> Result<(), CodecError> {
        if s == JXL_ENC_SUCCESS {
            return Ok(());
        }
        // SAFETY: enc is live.
        let code = unsafe { JxlEncoderGetError(self.enc) };
        Err(match code {
            JXL_ENC_ERR_OOM => CodecError::LimitExceeded("libjxl ran out of memory".into()),
            JXL_ENC_ERR_JBRD => {
                CodecError::Unsupported("this JPEG cannot be recompressed losslessly to JPEG XL".into())
            }
            JXL_ENC_ERR_BAD_INPUT => CodecError::Corrupt("libjxl rejected the input".into()),
            JXL_ENC_ERR_NOT_SUPPORTED => CodecError::Unsupported("libjxl does not support this input".into()),
            other => CodecError::Other(format!("libjxl encoder error {other}")),
        })
    }

    fn settings(&self, effort: i64) -> Result<*mut JxlEncoderFrameSettings, CodecError> {
        // SAFETY: enc is live; the settings object is owned by the encoder.
        let fs = unsafe { JxlEncoderFrameSettingsCreate(self.enc, ptr::null()) };
        if fs.is_null() {
            return Err(CodecError::Other("libjxl could not create frame settings".into()));
        }
        // SAFETY: fs belongs to enc.
        self.status(unsafe { JxlEncoderFrameSettingsSetOption(fs, SETTING_EFFORT, effort) })?;
        Ok(fs)
    }

    /// Drains the encoded stream; `cancelled` is polled between output chunks.
    fn finish(&self, size_hint: usize, cancelled: &dyn Fn() -> bool) -> Result<Vec<u8>, CodecError> {
        let mut out = vec![0u8; size_hint.clamp(64 << 10, 64 << 20)];
        let mut used = 0usize;
        loop {
            if cancelled() {
                return Err(CodecError::Cancelled);
            }
            let mut avail = out.len() - used;
            // SAFETY: next/avail describe the unused tail of `out`.
            let status = unsafe {
                let mut next = out.as_mut_ptr().add(used);
                let s = JxlEncoderProcessOutput(self.enc, &mut next, &mut avail);
                used = next.offset_from(out.as_ptr()) as usize;
                s
            };
            match status {
                JXL_ENC_SUCCESS => {
                    out.truncate(used);
                    return Ok(out);
                }
                JXL_ENC_NEED_MORE_OUTPUT => {
                    let grow = out.len();
                    out.try_reserve(grow)
                        .map_err(|_| CodecError::LimitExceeded("JPEG XL output does not fit in memory".into()))?;
                    out.resize(out.len() + grow, 0);
                }
                other => return self.status(other).map(|()| Vec::new()),
            }
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: both were created by libjxl and are destroyed once, encoder first.
        unsafe {
            JxlEncoderDestroy(self.enc);
            if !self.runner.is_null() {
                JxlThreadParallelRunnerDestroy(self.runner);
            }
        }
    }
}

/// Encoder settings for pixel input.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Settings {
    /// `None` for lossless, otherwise a quality on libjxl's 0-100 scale.
    pub quality: Option<f32>,
    /// 1 (fastest), 9 (slowest).
    pub effort: u8,
    /// Keep the colour of fully transparent pixels (bit-exact lossless).
    pub keep_invisible: bool,
    pub threads: usize,
}

/// Encodes pixels (all frames of `pic`; 16-bit samples when `pic.rgba16` is set for a still).
pub(crate) fn encode(
    pic: &Picture,
    icc: Option<&[u8]>,
    s: Settings,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<u8>, CodecError> {
    let (w, h) = (pic.width(), pic.height());
    let gray = pic.is_gray();
    let alpha = pic.has_alpha();
    let high = pic.rgba16.as_deref().filter(|v| !pic.is_animated() && !crate::raster::is_8bit_exact(v));
    let channels: u32 = if gray { 1 } else { 3 } + u32::from(alpha);
    let enc = Encoder::new(s.threads)?;
    let mut info = std::mem::MaybeUninit::<JxlBasicInfo>::uninit();
    // SAFETY: InitBasicInfo fills every field.
    let mut info = unsafe {
        JxlEncoderInitBasicInfo(info.as_mut_ptr());
        info.assume_init()
    };
    info.xsize = w;
    info.ysize = h;
    info.bits_per_sample = if high.is_some() { 16 } else { 8 };
    info.num_color_channels = if gray { 1 } else { 3 };
    info.uses_original_profile = JXL_BOOL::from(s.quality.is_none());
    if alpha {
        info.num_extra_channels = 1;
        info.alpha_bits = info.bits_per_sample;
    }
    if pic.is_animated() {
        info.have_animation = 1;
        info.animation = JxlAnimationHeader {
            tps_numerator: 1000,
            tps_denominator: 1,
            num_loops: pic.loop_count,
            have_timecodes: 0,
        };
    }
    // SAFETY: info is fully initialised; enc is live.
    enc.status(unsafe { JxlEncoderSetBasicInfo(enc.enc, &info) })?;
    match icc {
        // SAFETY: the profile slice is valid for the call.
        Some(icc) => enc.status(unsafe { JxlEncoderSetICCProfile(enc.enc, icc.as_ptr(), icc.len()) })?,
        None => {
            let mut ce = std::mem::MaybeUninit::<JxlColorEncoding>::uninit();
            // SAFETY: SetToSRGB fills every field.
            let ce = unsafe {
                JxlColorEncodingSetToSRGB(ce.as_mut_ptr(), JXL_BOOL::from(gray));
                ce.assume_init()
            };
            // SAFETY: ce is initialised.
            enc.status(unsafe { JxlEncoderSetColorEncoding(enc.enc, &ce) })?;
        }
    }
    let fs = enc.settings(i64::from(s.effort))?;
    // SAFETY: fs belongs to enc.
    unsafe {
        match s.quality {
            None => enc.status(JxlEncoderSetFrameLossless(fs, 1))?,
            Some(q) => enc.status(JxlEncoderSetFrameDistance(fs, JxlEncoderDistanceFromQuality(q)))?,
        }
        if s.keep_invisible {
            enc.status(JxlEncoderFrameSettingsSetOption(fs, SETTING_KEEP_INVISIBLE, 1))?;
        }
    }
    let format = JxlPixelFormat {
        num_channels: channels,
        data_type: if high.is_some() { JXL_TYPE_UINT16 } else { JXL_TYPE_UINT8 },
        endianness: JXL_NATIVE_ENDIAN,
        align: 0,
    };
    for (i, frame) in pic.frames.iter().enumerate() {
        if cancelled() {
            return Err(CodecError::Cancelled);
        }
        if pic.is_animated() {
            let mut fh = std::mem::MaybeUninit::<JxlFrameHeader>::uninit();
            // SAFETY: InitFrameHeader fills every field.
            let mut fh = unsafe {
                JxlEncoderInitFrameHeader(fh.as_mut_ptr());
                fh.assume_init()
            };
            fh.duration = frame.delay_ms;
            fh.is_last = JXL_BOOL::from(i + 1 == pic.frames.len());
            // SAFETY: fh is initialised.
            enc.status(unsafe { JxlEncoderSetFrameHeader(fs, &fh) })?;
        }
        let px = frame.rgba.as_raw();
        let pick = |p: &[u8], out: &mut Vec<u8>| {
            if gray {
                out.push(p[0]);
            } else {
                out.extend_from_slice(&p[..3]);
            }
            if alpha {
                out.push(p[3]);
            }
        };
        match high {
            Some(hi) => {
                let mut buf: Vec<u16> = Vec::with_capacity(w as usize * h as usize * channels as usize);
                for p in hi.chunks_exact(4) {
                    if gray {
                        buf.push(p[0]);
                    } else {
                        buf.extend_from_slice(&p[..3]);
                    }
                    if alpha {
                        buf.push(p[3]);
                    }
                }
                // SAFETY: buf holds w*h*channels u16 samples, matching `format`.
                enc.status(unsafe { JxlEncoderAddImageFrame(fs, &format, buf.as_ptr().cast(), buf.len() * 2) })?;
            }
            None if channels == 4 => {
                // SAFETY: RGBA8 matches `format` exactly.
                enc.status(unsafe { JxlEncoderAddImageFrame(fs, &format, px.as_ptr().cast(), px.len()) })?;
            }
            None => {
                let mut buf = Vec::with_capacity(w as usize * h as usize * channels as usize);
                for p in px.chunks_exact(4) {
                    pick(p, &mut buf);
                }
                // SAFETY: buf holds w*h*channels bytes.
                enc.status(unsafe { JxlEncoderAddImageFrame(fs, &format, buf.as_ptr().cast(), buf.len()) })?;
            }
        }
    }
    // SAFETY: all frames are added.
    unsafe { JxlEncoderCloseInput(enc.enc) };
    enc.finish(w as usize * h as usize / 4, cancelled)
}

/// Lossless JPEG → JPEG XL recompression, keeping the data needed to restore the exact JPEG.
/// Metadata segments present in `jpeg` are carried as boxes.
pub(crate) fn recompress_jpeg(
    jpeg: &[u8],
    effort: u8,
    threads: usize,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<u8>, CodecError> {
    let enc = Encoder::new(threads)?;
    // SAFETY: enc is live; options are plain integers.
    unsafe {
        enc.status(JxlEncoderUseContainer(enc.enc, 1))?;
        enc.status(JxlEncoderStoreJPEGMetadata(enc.enc, 1))?;
    }
    let fs = enc.settings(i64::from(effort))?;
    // SAFETY: fs belongs to enc; the JPEG slice is valid for the call (libjxl copies it).
    unsafe {
        for opt in [SETTING_JPEG_KEEP_EXIF, SETTING_JPEG_KEEP_XMP, SETTING_JPEG_KEEP_JUMBF] {
            enc.status(JxlEncoderFrameSettingsSetOption(fs, opt, 1))?;
        }
        enc.status(JxlEncoderFrameSettingsSetOption(fs, SETTING_BROTLI_EFFORT, 9))?;
        enc.status(JxlEncoderAddJPEGFrame(fs, jpeg.as_ptr(), jpeg.len()))?;
        JxlEncoderCloseInput(enc.enc);
    }
    enc.finish(jpeg.len(), cancelled)
}

struct Dec(*mut JxlDecoder);

impl Drop for Dec {
    fn drop(&mut self) {
        // SAFETY: created by JxlDecoderCreate and destroyed once.
        unsafe { JxlDecoderDestroy(self.0) };
    }
}

/// The original JPEG of a file made by lossless JPEG recompression, bit for bit; `None` when the
/// file holds no JPEG reconstruction data.
pub(crate) fn reconstruct_jpeg(data: &[u8], cancelled: &dyn Fn() -> bool) -> Result<Option<Vec<u8>>, CodecError> {
    // SAFETY: a null memory manager selects libjxl's default allocator.
    let dec = Dec(unsafe { JxlDecoderCreate(ptr::null()) });
    if dec.0.is_null() {
        return Err(CodecError::LimitExceeded("not enough memory for the JPEG XL decoder".into()));
    }
    let corrupt = |what: &str| CodecError::Corrupt(format!("JPEG XL: {what}"));
    // SAFETY: dec is live; `data` outlives the decoder (dropped at the end of this function).
    unsafe {
        if JxlDecoderSubscribeEvents(dec.0, JXL_DEC_JPEG_RECONSTRUCTION | JXL_DEC_FULL_IMAGE) != JXL_DEC_SUCCESS
            || JxlDecoderSetInput(dec.0, data.as_ptr(), data.len()) != JXL_DEC_SUCCESS
        {
            return Err(corrupt("the decoder rejected the input"));
        }
        JxlDecoderCloseInput(dec.0);
    }
    let mut out: Vec<u8> = Vec::new();
    let mut active = false;
    loop {
        if cancelled() {
            return Err(CodecError::Cancelled);
        }
        // SAFETY: dec is live; any JPEG buffer set points into `out`, which is not touched until
        // the decoder releases it.
        let status = unsafe { JxlDecoderProcessInput(dec.0) };
        match status {
            JXL_DEC_JPEG_RECONSTRUCTION => {
                out = crate::decode::buffer(data.len() + data.len() / 2 + 4096)?;
                // SAFETY: the buffer stays allocated and unmoved until released below.
                if unsafe { JxlDecoderSetJPEGBuffer(dec.0, out.as_mut_ptr(), out.len()) } != JXL_DEC_SUCCESS {
                    return Err(corrupt("the JPEG output buffer was refused"));
                }
                active = true;
            }
            JXL_DEC_JPEG_NEED_MORE_OUTPUT => {
                // SAFETY: releases the buffer set above; the return value is the unused tail.
                let unused = unsafe { JxlDecoderReleaseJPEGBuffer(dec.0) };
                let written = out.len() - unused;
                let grown = out.len().checked_mul(2).filter(|&n| n <= crate::limits::MAX_INPUT_BYTES as usize);
                let Some(grown) = grown else {
                    return Err(CodecError::LimitExceeded("the restored JPEG is larger than the input limit".into()));
                };
                out.resize(grown, 0);
                // SAFETY: the new buffer region starts after the bytes already written.
                let rest = unsafe { out.as_mut_ptr().add(written) };
                if unsafe { JxlDecoderSetJPEGBuffer(dec.0, rest, grown - written) } != JXL_DEC_SUCCESS {
                    return Err(corrupt("the JPEG output buffer was refused"));
                }
            }
            JXL_DEC_FULL_IMAGE if active => {
                // SAFETY: releases the active buffer; the return value is the unused tail.
                let unused = unsafe { JxlDecoderReleaseJPEGBuffer(dec.0) };
                let end = out.len() - unused;
                out.truncate(end);
                return Ok(Some(out));
            }
            // Pixels are wanted: the file was not made from a JPEG.
            JXL_DEC_NEED_IMAGE_OUT_BUFFER | JXL_DEC_FULL_IMAGE | JXL_DEC_SUCCESS => return Ok(None),
            JXL_DEC_NEED_MORE_INPUT => return Err(corrupt("the file is truncated")),
            JXL_DEC_ERROR => return Err(corrupt("the JPEG reconstruction data is invalid")),
            other => return Err(corrupt(&format!("unexpected decoder state {other}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::{DecodeOptions, decode};
    use crate::meta::Metadata;
    use image::RgbaImage;

    fn never() -> bool {
        false
    }

    #[test]
    fn lossless_round_trip_is_exact() {
        let img = RgbaImage::from_fn(97, 61, |x, y| {
            image::Rgba([(x * 2) as u8, (y * 4) as u8, (x ^ y) as u8, if x > 50 { 128 } else { 255 }])
        });
        let pic = Picture::still(img.clone(), Metadata::new());
        let s = Settings { quality: None, effort: 7, keep_invisible: true, threads: 2 };
        let out = encode(&pic, None, s, &never).unwrap();
        let (back, traits) = decode(crate::ImageFormat::Jxl, &out, DecodeOptions::FULL).unwrap();
        assert!(traits.lossless);
        assert!(back.first() == &img, "lossless JXL changed pixels");
    }

    #[test]
    fn jpeg_recompression_is_smaller_and_reconstructs() {
        let img = RgbaImage::from_fn(160, 120, |x, y| image::Rgba([(x + y) as u8, (x * 3) as u8, (y * 2) as u8, 255]));
        let jpeg = crate::engine::jpeg::encode(&img, 85.0, false, crate::engine::jpeg::Subsampling::S420, &Vec::new())
            .unwrap();
        let jxl = recompress_jpeg(&jpeg, 7, 1, &never).unwrap();
        assert!(jxl.len() < jpeg.len(), "{} vs {}", jxl.len(), jpeg.len());
        assert_eq!(reconstruct_jpeg(&jxl, &never).unwrap(), Some(jpeg));
        let pixels_only = encode(
            &Picture::still(img, Metadata::new()),
            None,
            Settings { quality: None, effort: 1, keep_invisible: false, threads: 1 },
            &never,
        )
        .unwrap();
        assert_eq!(reconstruct_jpeg(&pixels_only, &never).unwrap(), None);
        assert!(matches!(reconstruct_jpeg(&jxl[..jxl.len() / 2], &never), Err(CodecError::Corrupt(_))));
    }

    #[test]
    fn wide_gamut_colour_is_described_after_decoding() {
        // Display P3 primaries with the sRGB curve: libjxl stores it as an enumerated space.
        let p3 = crate::meta::icc::from_cicp(12, 13).unwrap();
        let img = RgbaImage::from_pixel(64, 64, image::Rgba([200, 100, 50, 255]));
        let pic = Picture::still(img, Metadata::new());
        let s = Settings { quality: Some(95.0), effort: 3, keep_invisible: false, threads: 1 };
        let out = encode(&pic, Some(&p3), s, &never).unwrap();
        let (back, _) = decode(crate::ImageFormat::Jxl, &out, DecodeOptions::FULL).unwrap();
        // Rendered in P3 and labelled as such (not read as sRGB): the stored values come back.
        let icc = back.meta.icc.as_deref().expect("a P3 image needs a profile");
        assert_eq!(crate::meta::icc::color_space(icc), Some(*b"RGB "));
        let px = back.first().get_pixel(32, 32).0;
        assert!(px[0].abs_diff(200) <= 3 && px[1].abs_diff(100) <= 3 && px[2].abs_diff(50) <= 3, "{px:?}");
    }

    #[test]
    fn lossy_animation_encodes() {
        let frames = (0..3)
            .map(|i| crate::raster::Frame {
                rgba: RgbaImage::from_fn(40, 30, |x, y| image::Rgba([(x * 6 + i * 40) as u8, (y * 8) as u8, 0, 255])),
                delay_ms: 100,
            })
            .collect();
        let pic = Picture { frames, loop_count: 0, rgba16: None, meta: Metadata::new() };
        let out =
            encode(&pic, None, Settings { quality: Some(80.0), effort: 5, keep_invisible: false, threads: 1 }, &never)
                .unwrap();
        let (back, _) = decode(crate::ImageFormat::Jxl, &out, DecodeOptions::FULL).unwrap();
        assert_eq!(back.frames.len(), 3);
        assert_eq!(back.frames[1].delay_ms, 100);
    }
}
