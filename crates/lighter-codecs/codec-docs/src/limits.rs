//! Resource limits for untrusted documents. Everything a document can make us allocate is bounded
//! here so a hostile file fails with `LimitExceeded` instead of exhausting memory.

/// Largest document loaded into memory.
pub(crate) const MAX_DOCUMENT_BYTES: u64 = 1 << 30;

/// Largest decoded PDF stream (content streams, fonts, ICC profiles, embedded files).
pub(crate) const MAX_STREAM_DECODED: usize = 512 << 20;

/// Largest decoded content stream walked during analysis.
pub(crate) const MAX_CONTENT_DECODED: usize = 256 << 20;

/// Largest raster decoded in-process (samples, not pixels).
pub(crate) const MAX_IMAGE_BYTES: u64 = 1 << 30;

/// Largest raster in pixels (a 16384 x 16384 scan).
pub(crate) const MAX_IMAGE_PIXELS: u64 = 1 << 28;

/// Largest decoded font program considered for subsetting.
pub(crate) const MAX_FONT_BYTES: usize = 64 << 20;

/// Content-stream operators walked per document; bounds analysis time on hostile input.
pub(crate) const MAX_OPERATORS: u64 = 200_000_000;

/// Form XObject nesting walked before a content owner is treated as unanalysable.
pub(crate) const MAX_FORM_DEPTH: usize = 28;

/// Zip archives: entry count, total declared uncompressed size, largest single entry.
pub(crate) const MAX_ZIP_ENTRIES: usize = 250_000;
pub(crate) const MAX_ZIP_TOTAL_UNCOMPRESSED: u64 = 8 << 30;
pub(crate) const MAX_ZIP_ENTRY: u64 = 1 << 30;

/// Expansion ratio above which a large entry is treated as a zip bomb. Deflate cannot exceed
/// about 1032:1, so only near-empty filler gets close; below the floor such an entry is cheap to
/// inflate and highly repetitive XML is legitimate there.
pub(crate) const MAX_ZIP_RATIO: u64 = 1000;
pub(crate) const ZIP_RATIO_FLOOR: u64 = 64 << 20;

/// The same idea for the whole archive, so many small bomb members cannot add up: past the floor
/// the declared total may be at most this multiple of the archive's size. Real documents stay far
/// below it (even repetitive spreadsheets expand about 20:1 overall).
pub(crate) const MAX_ZIP_TOTAL_RATIO: u64 = 200;
pub(crate) const ZIP_TOTAL_FLOOR: u64 = 1 << 30;

/// Zopfli runs on inputs of at least this size within a modelled time budget per document (see
/// `deflate::Budget`); the rest uses zlib-rs at level 9.
pub(crate) const ZOPFLI_MIN_INPUT: usize = 2048;
pub(crate) const ZOPFLI_BUDGET_MS: u64 = 250;
