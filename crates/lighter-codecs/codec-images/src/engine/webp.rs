//! libwebp: lossy (VP8) and lossless (VP8L) stills and animations.

use std::ffi::{CStr, c_int, c_void};
use std::mem::MaybeUninit;

use image::RgbaImage;
use libwebp_sys as ffi;
use lighter_plugin_sdk::CodecError;

use crate::raster::Picture;

/// Encoder settings.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Settings {
    /// Lossless (VP8L) instead of lossy (VP8).
    pub lossless: bool,
    /// Lossy quality 0-100, or the lossless effort level 0-9 scaled ×10 (ignored when lossless
    /// uses `level`).
    pub quality: f32,
    /// Lossless preset level 0-9.
    pub level: u8,
    /// Lossy method 0-6 (higher = smaller, slower).
    pub method: u8,
    /// Keep RGB under fully transparent pixels.
    pub exact: bool,
    /// The job's thread budget; libwebp splits analysis and encoding over two threads when
    /// it is above one.
    pub threads: usize,
}

struct Hook<'a> {
    cancelled: &'a dyn Fn() -> bool,
}

unsafe extern "C" fn progress_hook(_percent: c_int, picture: *const ffi::WebPPicture) -> c_int {
    // SAFETY: user_data points at a Hook that outlives the WebPEncode call.
    let hook = unsafe { &*((*picture).user_data as *const Hook<'_>) };
    c_int::from(!(hook.cancelled)())
}

fn config(s: &Settings) -> Result<ffi::WebPConfig, CodecError> {
    let mut cfg = MaybeUninit::<ffi::WebPConfig>::uninit();
    // SAFETY: WebPConfigInitInternal initialises every field on success.
    let mut cfg = unsafe {
        if ffi::WebPConfigInitInternal(
            cfg.as_mut_ptr(),
            ffi::WebPPreset::WEBP_PRESET_DEFAULT,
            s.quality,
            ffi::WEBP_ENCODER_ABI_VERSION as c_int,
        ) == 0
        {
            return Err(CodecError::Other("libwebp version mismatch".into()));
        }
        cfg.assume_init()
    };
    if s.lossless {
        // SAFETY: cfg is initialised.
        unsafe { ffi::WebPConfigLosslessPreset(&mut cfg, c_int::from(s.level.min(9))) };
    } else {
        cfg.quality = s.quality.clamp(0.0, 100.0);
        cfg.method = c_int::from(s.method.min(6));
        cfg.use_sharp_yuv = 1;
        cfg.alpha_quality = 100;
    }
    cfg.exact = c_int::from(s.exact);
    cfg.thread_level = c_int::from(s.threads > 1);
    // SAFETY: cfg is initialised.
    if unsafe { ffi::WebPValidateConfig(&cfg) } == 0 {
        return Err(CodecError::Other("invalid libwebp configuration".into()));
    }
    Ok(cfg)
}

/// A WebPPicture holding a copy of RGBA pixels, freed on drop.
struct Pic(ffi::WebPPicture);

impl Pic {
    fn new(img: &RgbaImage) -> Result<Self, CodecError> {
        let mut p = MaybeUninit::<ffi::WebPPicture>::uninit();
        // SAFETY: WebPPictureInitInternal initialises every field on success.
        let mut p = unsafe {
            if ffi::WebPPictureInitInternal(p.as_mut_ptr(), ffi::WEBP_ENCODER_ABI_VERSION as c_int) == 0 {
                return Err(CodecError::Other("libwebp version mismatch".into()));
            }
            Pic(p.assume_init())
        };
        p.0.use_argb = 1;
        p.0.width = img.width() as c_int;
        p.0.height = img.height() as c_int;
        // SAFETY: the buffer holds width*height RGBA pixels with the given stride; libwebp copies it.
        if unsafe { ffi::WebPPictureImportRGBA(&mut p.0, img.as_raw().as_ptr(), (img.width() * 4) as c_int) } == 0 {
            return Err(CodecError::LimitExceeded("libwebp could not allocate the picture".into()));
        }
        Ok(p)
    }
}

impl Drop for Pic {
    fn drop(&mut self) {
        // SAFETY: the picture was initialised; Free is idempotent on its buffers.
        unsafe { ffi::WebPPictureFree(&mut self.0) };
    }
}

fn encoding_error(code: ffi::WebPEncodingError) -> CodecError {
    use ffi::WebPEncodingError as E;
    match code {
        E::VP8_ENC_ERROR_USER_ABORT => CodecError::Cancelled,
        E::VP8_ENC_ERROR_OUT_OF_MEMORY | E::VP8_ENC_ERROR_BITSTREAM_OUT_OF_MEMORY => {
            CodecError::LimitExceeded("libwebp ran out of memory".into())
        }
        E::VP8_ENC_ERROR_BAD_DIMENSION => {
            CodecError::LimitExceeded("image is larger than WebP allows (16383 px per side)".into())
        }
        other => CodecError::Other(format!("libwebp: {other:?}")),
    }
}

/// WebP's limit; larger images cannot be stored.
pub(crate) const MAX_SIDE: u32 = 16_383;

/// Encodes a still image.
pub(crate) fn encode_still(img: &RgbaImage, s: &Settings, cancelled: &dyn Fn() -> bool) -> Result<Vec<u8>, CodecError> {
    if img.width() > MAX_SIDE || img.height() > MAX_SIDE {
        return Err(CodecError::Unsupported(format!("WebP stores at most {MAX_SIDE} px per side")));
    }
    let cfg = config(s)?;
    let mut pic = Pic::new(img)?;
    let hook = Hook { cancelled };
    let mut writer = MaybeUninit::<ffi::WebPMemoryWriter>::uninit();
    // SAFETY: WebPMemoryWriterInit initialises the writer.
    let mut writer = unsafe {
        ffi::WebPMemoryWriterInit(writer.as_mut_ptr());
        writer.assume_init()
    };
    pic.0.writer = Some(ffi::WebPMemoryWrite);
    pic.0.custom_ptr = (&mut writer as *mut ffi::WebPMemoryWriter).cast::<c_void>();
    pic.0.progress_hook = Some(progress_hook);
    pic.0.user_data = (&hook as *const Hook<'_>).cast_mut().cast::<c_void>();
    // SAFETY: cfg and pic are valid; writer and hook outlive the call.
    let ok = unsafe { ffi::WebPEncode(&cfg, &mut pic.0) } != 0;
    let result = if ok {
        // SAFETY: the writer holds `size` bytes at `mem`.
        Ok(unsafe { std::slice::from_raw_parts(writer.mem, writer.size) }.to_vec())
    } else {
        Err(encoding_error(pic.0.error_code))
    };
    // SAFETY: frees the writer's buffer exactly once.
    unsafe { ffi::WebPMemoryWriterClear(&mut writer) };
    result
}

struct AnimEncoder(*mut ffi::WebPAnimEncoder);

impl Drop for AnimEncoder {
    fn drop(&mut self) {
        // SAFETY: created by WebPAnimEncoderNewInternal, deleted once.
        unsafe { ffi::WebPAnimEncoderDelete(self.0) };
    }
}

impl AnimEncoder {
    fn error(&self) -> CodecError {
        // SAFETY: GetError returns a NUL-terminated string owned by the encoder.
        let msg = unsafe { CStr::from_ptr(ffi::WebPAnimEncoderGetError(self.0)) }.to_string_lossy().into_owned();
        if msg.to_ascii_lowercase().contains("memory") {
            CodecError::LimitExceeded(format!("libwebp: {msg}"))
        } else {
            CodecError::Other(format!("libwebp animation: {msg}"))
        }
    }
}

/// Encodes all frames of an animation.
pub(crate) fn encode_animation(
    pic: &Picture,
    s: &Settings,
    minimize: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<u8>, CodecError> {
    let (w, h) = (pic.width(), pic.height());
    if w > MAX_SIDE || h > MAX_SIDE {
        return Err(CodecError::Unsupported(format!("WebP stores at most {MAX_SIDE} px per side")));
    }
    let cfg = config(s)?;
    let mut opts = MaybeUninit::<ffi::WebPAnimEncoderOptions>::uninit();
    // SAFETY: OptionsInitInternal initialises every field on success.
    let mut opts = unsafe {
        if ffi::WebPAnimEncoderOptionsInitInternal(opts.as_mut_ptr(), ffi::WEBP_MUX_ABI_VERSION as c_int) == 0 {
            return Err(CodecError::Other("libwebp mux version mismatch".into()));
        }
        opts.assume_init()
    };
    opts.anim_params.loop_count = pic.loop_count.min(65_535) as c_int;
    opts.anim_params.bgcolor = 0;
    opts.minimize_size = c_int::from(minimize);
    opts.allow_mixed = c_int::from(!s.lossless);
    // SAFETY: opts is initialised; dimensions are within WebP limits.
    let enc = AnimEncoder(unsafe {
        ffi::WebPAnimEncoderNewInternal(w as c_int, h as c_int, &opts, ffi::WEBP_MUX_ABI_VERSION as c_int)
    });
    if enc.0.is_null() {
        return Err(CodecError::LimitExceeded("libwebp could not allocate the animation encoder".into()));
    }
    let mut timestamp: i64 = 0;
    for frame in &pic.frames {
        if cancelled() {
            return Err(CodecError::Cancelled);
        }
        let mut p = Pic::new(&frame.rgba)?;
        // SAFETY: enc, p and cfg are valid for the call; the encoder copies what it needs.
        if unsafe { ffi::WebPAnimEncoderAdd(enc.0, &mut p.0, timestamp.min(i64::from(c_int::MAX)) as c_int, &cfg) } == 0
        {
            return Err(enc.error());
        }
        timestamp += i64::from(frame.delay_ms.max(1));
    }
    // SAFETY: a null frame marks the end of the animation at `timestamp`.
    if unsafe {
        ffi::WebPAnimEncoderAdd(
            enc.0,
            std::ptr::null_mut(),
            timestamp.min(i64::from(c_int::MAX)) as c_int,
            std::ptr::null(),
        )
    } == 0
    {
        return Err(enc.error());
    }
    let mut data = ffi::WebPData::default();
    // SAFETY: Assemble fills `data` with a buffer we free with WebPDataClear.
    if unsafe { ffi::WebPAnimEncoderAssemble(enc.0, &mut data) } == 0 {
        return Err(enc.error());
    }
    // SAFETY: data holds `size` bytes until cleared.
    let out = unsafe { std::slice::from_raw_parts(data.bytes, data.size) }.to_vec();
    // SAFETY: frees the assembled buffer once.
    unsafe { ffi::WebPDataClear(&mut data) };
    Ok(out)
}

/// Decodes a still WebP with libwebp (faster than the pure-Rust decoder for scoring probes).
pub(crate) fn decode_rgba(data: &[u8]) -> Result<RgbaImage, CodecError> {
    let (mut w, mut h): (c_int, c_int) = (0, 0);
    // SAFETY: data is a valid slice; libwebp allocates the output, freed with WebPFree below.
    let ptr = unsafe { ffi::WebPDecodeRGBA(data.as_ptr(), data.len(), &mut w, &mut h) };
    if ptr.is_null() {
        return Err(CodecError::Corrupt("WebP could not be decoded".into()));
    }
    let len = w as usize * h as usize * 4;
    // SAFETY: the decoder returned w*h RGBA pixels.
    let pixels = unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec();
    // SAFETY: allocated by libwebp.
    unsafe { ffi::WebPFree(ptr.cast()) };
    RgbaImage::from_raw(w as u32, h as u32, pixels).ok_or_else(|| CodecError::Corrupt("WebP size mismatch".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::Metadata;
    use crate::raster::Frame;

    fn never() -> bool {
        false
    }

    fn img() -> RgbaImage {
        RgbaImage::from_fn(120, 80, |x, y| {
            image::Rgba([(x * 2) as u8, (y * 3) as u8, (x + y) as u8, if x < 10 { 0 } else { 200 }])
        })
    }

    #[test]
    fn lossless_exact_round_trip() {
        let s = Settings { lossless: true, quality: 100.0, level: 6, method: 4, exact: true, threads: 1 };
        let out = encode_still(&img(), &s, &never).unwrap();
        assert_eq!(decode_rgba(&out).unwrap(), img());
    }

    #[test]
    fn lossy_is_close_and_cancellable() {
        let s = Settings { lossless: false, quality: 85.0, level: 0, method: 4, exact: false, threads: 2 };
        let out = encode_still(&img(), &s, &never).unwrap();
        let back = decode_rgba(&out).unwrap();
        assert!(crate::quality::ssimulacra2(&img(), &back) > 60.0);
        let err = encode_still(&img(), &s, &|| true).unwrap_err();
        assert!(matches!(err, CodecError::Cancelled), "{err:?}");
    }

    #[test]
    fn animation_round_trip() {
        let frames = (0..4)
            .map(|i| Frame {
                rgba: RgbaImage::from_fn(32, 32, |x, _| image::Rgba([(x * 8) as u8, i * 50, 0, 255])),
                delay_ms: 80,
            })
            .collect();
        let pic = Picture { frames, loop_count: 3, rgba16: None, meta: Metadata::new() };
        let s = Settings { lossless: true, quality: 100.0, level: 4, method: 4, exact: true, threads: 1 };
        let out = encode_animation(&pic, &s, true, &never).unwrap();
        let (back, _) =
            crate::decode::decode(crate::ImageFormat::WebP, &out, crate::decode::DecodeOptions::FULL).unwrap();
        assert_eq!(back.frames.len(), 4);
        assert_eq!(back.loop_count, 3);
        assert_eq!(back.frames[2].rgba, pic.frames[2].rgba);
    }
}
