/// What a codec can show while it works. Previews come from the codec's own decode so the UI
/// never decodes a file twice.
///
/// Send previews only when `ResolvedConfig::preview_long_edge()` is `Some(e)`: `None` means no
/// one will look (CLI, server API calls, batches of more than 100 files), so skip every kind,
/// including the work of computing it.
#[derive(Debug, Clone, Copy)]
pub enum Preview<'a> {
    /// RGBA8, row-major, `width * height * 4` bytes, long edge at most `e`. Larger previews are
    /// area-averaged down to `e` by the host, which costs time the codec could have saved.
    Rgba { width: u32, height: u32, pixels: &'a [u8] },
    /// Audio peak envelope, 0-255 per bucket, in time order. At most `e` buckets (one per pixel
    /// of the tile's long edge) and never more than 4096; 256 is plenty for a small tile.
    Waveform { peaks: &'a [u8] },
    /// Real page size of a document, for its architectural drawing.
    PageAspect { width_pt: f32, height_pt: f32, pages: u32 },
}

/// Receives progress from a running codec.
pub trait ProgressSink: Send + Sync {
    /// 0-100. Calls may repeat values; values never need to be monotonic.
    fn progress(&self, percent: u8);

    fn preview(&self, _preview: Preview<'_>) {}

    fn log(&self, _message: &str) {}

    /// Codecs poll this between expensive steps and return `CodecError::Cancelled`.
    fn is_cancelled(&self) -> bool {
        false
    }

    /// True while the user has paused this job.
    fn is_paused(&self) -> bool {
        false
    }

    /// Monotonically incremented each time a paused job resumes so stall timers can reset.
    fn pause_epoch(&self) -> u64 {
        0
    }

    /// Blocks until the job is unpaused or cancelled.
    fn wait_if_paused(&self) {}
}

/// A sink that ignores everything.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullSink;

impl ProgressSink for NullSink {
    fn progress(&self, _percent: u8) {}
}
