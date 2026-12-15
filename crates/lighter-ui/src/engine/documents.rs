//! Select or assemble pages, convert that selection, then optimize each output.
//! All intermediates live in the session job's private scratch directory.

use codec_docs::pdf::pages::{self, Source};
use lighter_core::session::{ExportFile, ExportJob, ExportPlan};
use lighter_plugin_sdk::{CodecError, ProgressSink};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PageMode {
    #[default]
    Extract,
    Split,
    Combine,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentPlan {
    pub base: PathBuf,
    pub sources: Vec<Source>,
    pub mode: PageMode,
    /// A document extension, "png" or "jpg".
    pub format: &'static str,
}

/// A codec reporting 100% only completes its own part of the export.
struct Stage<'a> {
    sink: &'a dyn ProgressSink,
    from: u8,
    to: u8,
}
impl<'a> Stage<'a> {
    fn new(sink: &'a dyn ProgressSink, from: u8, to: u8) -> Self {
        Self { sink, from, to }
    }
}
impl ProgressSink for Stage<'_> {
    fn progress(&self, percent: u8) {
        self.sink.progress(self.from + (u16::from(self.to - self.from) * u16::from(percent.min(100)) / 100) as u8);
    }

    fn log(&self, message: &str) {
        self.sink.log(message);
    }

    fn is_cancelled(&self) -> bool {
        self.sink.is_cancelled()
    }

    fn is_paused(&self) -> bool {
        self.sink.is_paused()
    }

    fn pause_epoch(&self) -> u64 {
        self.sink.pause_epoch()
    }

    fn wait_if_paused(&self) {
        self.sink.wait_if_paused();
    }
}

pub(crate) fn format_label(extension: &str) -> String {
    if extension == "jpg" { "JPEG".into() } else { extension.to_ascii_uppercase() }
}

impl DocumentPlan {
    pub fn image(&self) -> bool {
        matches!(self.format, "png" | "jpg")
    }

    fn assemble(&self, job: &ExportJob<'_>, sink: &dyn ProgressSink) -> Result<Vec<(PathBuf, String)>, CodecError> {
        let scratch = job.input.scratch();
        let original = job.input.materialize()?;
        let mut files = self.sources.clone();
        for file in &mut files {
            if file.path == self.base {
                file.path.clone_from(&original);
            }
        }
        let first = files.first().ok_or_else(|| CodecError::Other("Choose a document to export".into()))?;
        if self.mode == PageMode::Combine && files.len() < 2 {
            return Err(CodecError::Other("Add at least one other PDF to combine".into()));
        }
        // Each selected page becomes its own image irrespective of range grouping.
        if self.mode == PageMode::Split && !self.image() {
            let all = first.pages.trim().is_empty();
            let outputs = if all {
                Vec::new()
            } else {
                first
                    .pages
                    .split(',')
                    .enumerate()
                    .map(|(i, range)| (range.trim().to_owned(), scratch.join(format!("part-{i}.pdf"))))
                    .collect()
            };
            // The all-pages fast path writes siblings of the input. Give it a private source.
            let input = if all {
                let copy = scratch.join("split.pdf");
                std::fs::copy(&original, &copy)?;
                copy
            } else {
                original
            };
            let parts = pages::split(job.host, sink, &input, &outputs)?;
            let label = if all { "page" } else { "part" };
            let width = parts.len().to_string().len().max(2);
            return Ok(parts
                .into_iter()
                .enumerate()
                .map(|(i, path)| (path, format!(" - {label} {:0width$}", i + 1)))
                .collect());
        }
        if self.mode == PageMode::Extract && first.pages.trim().is_empty() && self.format != "pdf" {
            return Ok(vec![(original, String::new())]);
        }
        let assembled = pages::combine(job.host, sink, &files, &scratch.join("pages.pdf"))?;
        let suffix = if self.mode == PageMode::Combine { " - combined" } else { " - selection" };
        Ok(vec![(assembled, suffix.into())])
    }

    fn render(&self, job: &ExportJob<'_>, selection: &Path) -> Result<Vec<(PathBuf, String)>, CodecError> {
        let sink = Stage::new(job.sink, 15, 45);
        let dpi = job.config.number(&codec_docs::DPI) as u32;
        // Keep page renders lossless until the image codec applies the chosen JPEG settings.
        #[cfg(not(windows))]
        let images = {
            use codec_docs::pdf::render::{self, ImageFormat};
            render::pdf_to_images(job.host, &sink, selection, job.input.scratch(), ImageFormat::Png, dpi)?
        };
        #[cfg(windows)]
        let images = render_isolated(&sink, selection, job.input.scratch(), dpi, None)?;
        let mut numbers: Box<dyn Iterator<Item = u32>> = if self.mode == PageMode::Combine {
            Box::new(1..)
        } else {
            let total = pages::page_count(job.host, &sink, &job.input.materialize()?)?;
            Box::new(pages::page_numbers(&self.sources[0].pages, total)?)
        };
        let prefix = if self.mode == PageMode::Combine { " - combined" } else { "" };
        let width = images.len().to_string().len().max(2);
        images
            .into_iter()
            .map(|path| {
                let number = numbers.next().ok_or_else(|| CodecError::Other("Unexpected page count".into()))?;
                Ok((path, format!("{prefix} - page {number:0width$}")))
            })
            .collect()
    }
}

/// The editor previews only the selected source page. No output is published.
pub(crate) fn page_preview(
    _host: &dyn lighter_plugin_sdk::host::HostServices,
    sink: &dyn ProgressSink,
    pdf: &Path,
    page: u32,
) -> Result<crate::backend::Preview, CodecError> {
    let scratch = tempfile::Builder::new().prefix("lighter-preview-").tempdir()?;
    #[cfg(windows)]
    let paths = render_isolated(sink, pdf, scratch.path(), 0, Some(page))?;
    #[cfg(not(windows))]
    let paths = codec_docs::pdf::render::preview_page(_host, sink, pdf, scratch.path(), page)?;
    let path = paths.first().ok_or_else(|| CodecError::Other("No preview available".into()))?;
    let image = codec_images::display::decode_for_display(&std::fs::read(path)?, "png")
        .map_err(|_| CodecError::Other("Could not decode the PDF preview".into()))?;
    Ok(crate::backend::Preview { width: image.width(), height: image.height(), rgba: image.into_raw().into() })
}

// Windows.Data.Pdf creates a D3D11 device that can outlive the UI's DXGI
// factory. Use the existing headless PDF entry point to isolate those lifetimes.
#[cfg(windows)]
fn render_isolated(
    sink: &dyn ProgressSink,
    pdf: &Path,
    out_dir: &Path,
    dpi: u32,
    preview_page: Option<u32>,
) -> Result<Vec<PathBuf>, CodecError> {
    let mut exe = std::env::current_exe()?;
    // Cargo's integration tests run as deps/<test>-<hash>.exe beside the app.
    // An installed app can itself live in a folder named "deps".
    if let Some((_, hash)) = exe.file_stem().and_then(|s| s.to_str()).and_then(|s| s.rsplit_once('-'))
        && hash.len() == 16
        && hash.bytes().all(|b| b.is_ascii_hexdigit())
        && let Some(dir) = exe.parent().filter(|p| p.ends_with("deps")).and_then(Path::parent)
    {
        exe = dir.join("lighter-app.exe");
    }
    let request = lighter_ipc::pdf_action::Request::PdfToImages {
        pdf: pdf.to_owned(),
        out_dir: out_dir.to_owned(),
        jpeg: false,
        dpi,
        progress: preview_page.is_none(),
        preview_page,
    };
    request
        .invoke(&exe, |percent| sink.progress(percent), || sink.is_cancelled())
        .map_err(|e| if sink.is_cancelled() { CodecError::Cancelled } else { CodecError::Other(e) })
}

impl ExportPlan for DocumentPlan {
    fn prepare(&self, job: &ExportJob<'_>) -> Result<Vec<ExportFile>, CodecError> {
        let pdf = self.base.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"));
        let mut parts = if pdf {
            self.assemble(job, &Stage::new(job.sink, 0, 15))?
        } else {
            vec![(job.input.materialize()?, String::new())]
        };
        let mut config = job.config.clone();
        let start = if self.image() {
            parts = self.render(job, &parts[0].0)?;
            let format =
                codec_images::FORMAT.parse(&format_label(self.format)).map_err(|e| CodecError::Other(e.to_string()))?;
            config.set("format", format);
            45
        } else {
            15
        };
        let count = parts.len();
        let mut result = Vec::with_capacity(count);
        let through = |n: usize| (start + (99 - start) * n / count) as u8;
        for (i, (path, suffix)) in parts.into_iter().enumerate() {
            let from = through(i);
            let to = through(i + 1);
            let (staged, at) = if self.image() || (pdf && self.format == "pdf") {
                (path, from)
            } else {
                let mid = u8::midpoint(from, to);
                let target = job.input.scratch().join(format!("converted-{i}.{}", self.format));
                let converted =
                    codec_docs::convert::convert(job.host, &Stage::new(job.sink, from, mid), &path, &target)?;
                (converted, mid)
            };
            let sink = Stage::new(job.sink, at, to);
            result.push(job.optimize(staged, &suffix, self.format, &config, &sink)?);
            sink.progress(100);
        }
        Ok(result)
    }
}
