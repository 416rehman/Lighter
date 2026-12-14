//! File-scoped document actions. Reading page counts and exporting never block rendering.
use super::{Backend, FileTab, Key, Modifiers, Panel, PanelEvent, Scope, Stop, UiAction};
use crate::backend::Waker;
use codec_docs::{
    convert,
    pdf::pages::{self, Source},
};
use lighter_plugin_sdk::{CodecError, ProgressSink, host::HostServices};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, TryRecvError},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tool {
    Pdf,
    Docx,
    Odt,
    Txt,
    Png,
    Jpeg,
    Extract,
    Split,
    Combine,
    Add,
    Previous,
    Next,
    Earlier,
    Later,
    Remove,
    Range,
    Export,
    Cancel,
    Open,
    Reveal,
    CopyPath,
    Retry,
}

impl Tool {
    pub const ALL: [Self; 22] = [
        Self::Pdf,
        Self::Docx,
        Self::Odt,
        Self::Txt,
        Self::Png,
        Self::Jpeg,
        Self::Extract,
        Self::Split,
        Self::Combine,
        Self::Add,
        Self::Previous,
        Self::Next,
        Self::Earlier,
        Self::Later,
        Self::Remove,
        Self::Range,
        Self::Export,
        Self::Cancel,
        Self::Open,
        Self::Reveal,
        Self::CopyPath,
        Self::Retry,
    ];
    fn extension(self) -> Option<&'static str> {
        match self {
            Self::Pdf => Some("pdf"),
            Self::Docx => Some("docx"),
            Self::Odt => Some("odt"),
            Self::Txt => Some("txt"),
            Self::Png => Some("png"),
            Self::Jpeg => Some("jpeg"),
            _ => None,
        }
    }
    pub fn help(self) -> &'static str {
        match self {
            Self::Pdf => "Reflow the document text into a new PDF.",
            Self::Docx => "Create an editable Word document from the text.",
            Self::Odt => "Create an editable OpenDocument text file.",
            Self::Txt => "Save the text in a UTF-8 file.",
            Self::Png => "Render every page as a lossless PNG image beside the PDF.",
            Self::Jpeg => "Render every page as a JPEG image beside the PDF.",
            Self::Extract => "Save the selected pages as a separate PDF, in the order entered.",
            Self::Split => "Save one PDF per comma-separated range. Leave blank for one file per page.",
            Self::Combine => "Assemble the selected pages from each PDF, in the chosen order.",
            Self::Add => "Choose more PDFs to append to the list.",
            Self::Previous => "Review the previous PDF and edit its selection.",
            Self::Next => "Review the next PDF and edit its selection.",
            Self::Earlier => "Move this PDF one place earlier in the output.",
            Self::Later => "Move this PDF one place later in the output.",
            Self::Remove => "Remove this PDF from the list. Its file stays on disk.",
            Self::Range => "Enter page numbers or ranges such as 1, 3-5. Clear the field to use every page.",
            Self::Export => {
                "Save beside the source. Existing files are never replaced. PDF page assembly may omit forms, signatures and bookmarks."
            }
            Self::Cancel => "Stop this document operation.",
            Self::Open => "Open the saved file.",
            Self::Reveal => "Show the first saved file in its folder.",
            Self::CopyPath => "Copy the path of the saved file.",
            Self::Retry => "Read the document again.",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Line {
    Note(String),
    Choices(Vec<(Tool, String, bool, bool)>),
}

fn action(tool: Tool, label: &str, enabled: bool) -> (Tool, String, bool, bool) {
    (tool, label.into(), false, enabled)
}

#[derive(Default)]
pub(super) struct Documents {
    base: Option<PathBuf>,
    files: Vec<Source>,
    counts: Vec<u32>,
    cursor: usize,
    caret: usize,
    select_all: bool,
    mode: Option<Tool>,
    format: Option<Tool>,
    task: Option<Task>,
    pub(super) error: Option<String>,
    saved: Option<(PathBuf, usize)>,
    pending: Vec<PathBuf>,
    wake: Option<Waker>,
}

#[derive(Default)]
struct Cancel(AtomicBool);
impl ProgressSink for Cancel {
    fn progress(&self, _percent: u8) {}
    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

enum Reply {
    Counted(Vec<(PathBuf, u32)>),
    Saved(PathBuf, usize),
}
struct Task {
    rx: Receiver<Result<Reply, String>>,
    cancel: Arc<Cancel>,
    reading: bool,
}
impl Drop for Task {
    fn drop(&mut self) {
        self.cancel.0.store(true, Ordering::Relaxed);
    }
}

fn named(input: &Path, suffix: &str) -> PathBuf {
    let mut stem = input.file_stem().unwrap_or_default().to_os_string();
    stem.push(suffix);
    input.with_file_name(stem)
}

fn write_pages(
    host: &dyn HostServices,
    sink: &dyn ProgressSink,
    base: &Path,
    mode: Tool,
    files: &[Source],
) -> Result<Reply, CodecError> {
    if matches!(mode, Tool::Png | Tool::Jpeg) {
        let out_dir = base.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        let fmt = if mode == Tool::Png {
            codec_docs::pdf::render::ImageFormat::Png
        } else {
            codec_docs::pdf::render::ImageFormat::Jpeg
        };
        let saved = codec_docs::pdf::render::pdf_to_images(host, sink, base, out_dir, fmt, 150)?;
        let first = saved.first().ok_or_else(|| CodecError::Other("No pages were exported".into()))?;
        return Ok(Reply::Saved(first.clone(), saved.len()));
    }
    if let Some(ext) = mode.extension() {
        return convert::convert(host, sink, base, &base.with_extension(ext)).map(|p| Reply::Saved(p, 1));
    }
    if mode == Tool::Split {
        let input = &files[0];
        let outputs = if input.pages.trim().is_empty() {
            Vec::new()
        } else {
            input
                .pages
                .split(',')
                .enumerate()
                .map(|(i, range)| (range.trim().to_owned(), named(base, &format!(" - part {:02}.pdf", i + 1))))
                .collect()
        };
        let saved = pages::split(host, sink, base, &outputs)?;
        let first = saved.first().ok_or_else(|| CodecError::Other("No pages were saved".into()))?;
        return Ok(Reply::Saved(first.clone(), saved.len()));
    }
    let suffix = if mode == Tool::Combine { " - combined.pdf" } else { " - selection.pdf" };
    pages::combine(host, sink, files, &named(base, suffix)).map(|p| Reply::Saved(p, 1))
}

impl Documents {
    fn start(
        &mut self,
        backend: &dyn Backend,
        reading: bool,
        work: impl FnOnce(&dyn HostServices, &dyn ProgressSink) -> Result<Reply, CodecError> + Send + 'static,
    ) {
        let (Some(host), Some(wake)) = (backend.host_services(), self.wake.clone()) else {
            self.error = Some("Document tools are still loading.".into());
            return;
        };
        let (tx, rx) = mpsc::sync_channel(1);
        let cancel = Arc::new(Cancel::default());
        let token = cancel.clone();
        match std::thread::Builder::new().name("lighter-documents".into()).spawn(move || {
            let reply = work(host.as_ref(), token.as_ref()).map_err(|err| err.to_string());
            let _ = tx.send(reply);
            wake.wake();
        }) {
            Ok(_) => self.task = Some(Task { rx, cancel, reading }),
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    fn poll(&mut self) -> bool {
        let Some(task) = self.task.as_ref() else { return false };
        let result = match task.rx.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err("Document operation interrupted".into()),
            Ok(r) => r,
        };
        self.task = None;
        match result {
            Err(e) => self.error = Some(e),
            Ok(Reply::Counted(parts)) => {
                self.cursor = self.files.len();
                for (path, total) in parts {
                    self.files.push(Source { path, pages: String::new() });
                    self.counts.push(total);
                }
                self.caret = 0;
            }
            Ok(Reply::Saved(path, n)) => self.saved = Some((path, n)),
        }
        true
    }

    fn index(&self) -> usize {
        if self.mode == Some(Tool::Combine) {
            self.cursor
        } else {
            self.files.iter().position(|s| Some(&s.path) == self.base.as_ref()).unwrap_or(0)
        }
    }

    fn selected(&self) -> Result<(u32, u64), String> {
        let i = self.index();
        let count =
            |id: usize| pages::selected_count(&self.files[id].pages, self.counts[id]).map_err(|e| e.to_string());
        let active = count(i)?;
        if self.mode != Some(Tool::Combine) {
            return Ok((active, active.into()));
        }
        let mut sum = 0;
        for id in 0..self.files.len() {
            sum += u64::from(count(id).map_err(|e| format!("PDF {} · {e}", id + 1))?);
        }
        Ok((active, sum))
    }

    fn format_options(&self) -> impl Iterator<Item = Tool> + '_ {
        let ext = self.base.as_deref().and_then(Path::extension).and_then(|s| s.to_str()).unwrap_or("");
        [Tool::Pdf, Tool::Docx, Tool::Odt, Tool::Txt, Tool::Png, Tool::Jpeg].into_iter().filter(move |t| match t {
            Tool::Png | Tool::Jpeg => ext.eq_ignore_ascii_case("pdf"),
            _ => convert::supports(ext, t.extension().unwrap()),
        })
    }

    pub(super) fn lines(&self, tab: FileTab, editing: bool) -> Vec<Line> {
        use Tool::*;
        let mut rows = Vec::new();
        let mode = self.mode.unwrap_or(Extract);
        if let Some(task) = &self.task {
            rows.push(Line::Note(if task.reading { "Reading page counts…" } else { "Saving a new copy…" }.into()));
            rows.push(Line::Choices(vec![action(Cancel, "Cancel", true)]));
            return rows;
        }
        if self.base.is_none() {
            return vec![Line::Note("Save the original to disk to use document tools.".into())];
        }
        if tab == FileTab::Convert {
            let options = self
                .format_options()
                .map(|t| (t, t.extension().unwrap().to_uppercase(), self.format == Some(t), true))
                .collect();
            rows.push(Line::Choices(options));
            let note = if matches!(self.format, Some(Png | Jpeg)) {
                "Exports each PDF page as an image beside the original PDF."
            } else {
                "Text and page breaks only. Layout, images and tables are omitted. Scans require OCR."
            };
            rows.push(Line::Note(note.into()));
            rows.push(Line::Choices(vec![action(Export, "Convert a copy", self.format.is_some())]));
        } else if !self.files.is_empty() {
            let i = self.index();
            let n = self.files.len();
            let mut modes = vec![
                (Extract, "Extract".into(), mode == Extract, true),
                (Split, "Split".into(), mode == Split, true),
                (Combine, "Combine".into(), mode == Combine, true),
            ];
            if mode == Combine {
                modes.push(action(Add, "+ Add PDFs", true));
            }
            rows.push(Line::Choices(modes));
            let active = &self.files[i];
            if mode == Combine {
                let name = active.path.file_name().unwrap_or_default().to_string_lossy();
                rows.push(Line::Note(format!("PDF {} of {n}  ·  {name}", i + 1)));
                if n > 1 {
                    rows.push(Line::Choices(vec![
                        action(Previous, "Previous", i > 0),
                        action(Next, "Next", i + 1 < n),
                        action(Earlier, "Move up", i > 0),
                        action(Later, "Move down", i + 1 < n),
                        action(Remove, "Remove", Some(&active.path) != self.base.as_ref()),
                    ]));
                }
            }
            let mut text = active.pages.clone();
            if editing && self.select_all && !text.is_empty() {
                text = format!("⟦{text}⟧");
            } else if editing {
                text.insert(self.caret.min(text.len()), '│');
            }
            if text.is_empty() {
                text = if mode == Split { "Each page" } else { "All" }.into();
            }
            rows.push(Line::Choices(vec![action(Range, &format!("Pages   {text}"), true)]));
            let count = self.selected();
            let ready = count.is_ok() && (mode != Combine || n > 1);
            let summary = match count {
                Ok((used, total)) => {
                    let source = self.counts[i];
                    let unit = if source == 1 { "page" } else { "pages" };
                    let prefix = if used > source {
                        format!("{used} selected from {source} {unit}, including repeats")
                    } else {
                        format!("{used} of {source} {unit}")
                    };
                    match mode {
                        Combine => format!("{prefix}   ·   {total} pages combined"),
                        Split => {
                            let parts = if active.pages.trim().is_empty() {
                                used as usize
                            } else {
                                active.pages.split(',').count()
                            };
                            let unit = if parts == 1 { "PDF" } else { "PDFs" };
                            format!("{prefix}   ·   {parts} {unit}   ·   One per range")
                        }
                        _ => format!("{prefix}   ·   Enter pages such as 1, 3-5"),
                    }
                }
                Err(e) => e,
            };
            rows.push(Line::Note(summary));
            rows.push(Line::Choices(vec![action(
                Export,
                match mode {
                    Split => "Split PDF",
                    Combine => "Combine PDFs",
                    _ => "Extract pages",
                },
                ready,
            )]));
        } else if self.error.is_some() {
            rows.push(Line::Choices(vec![action(Retry, "Read again", true)]));
        } else {
            rows.push(Line::Note("Reading page count…".into()));
        }
        if let Some((path, n)) = &self.saved {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let mut actions =
                vec![action(Reveal, if *n == 1 { "Show in folder" } else { "Show files in folder" }, true)];
            if *n == 1 {
                rows.insert(0, Line::Note(format!("Saved   {name}")));
                actions.insert(0, action(Open, "Open", true));
                actions.push(action(CopyPath, "Copy path", true));
            } else {
                rows.insert(0, Line::Note(format!("Saved {n} files beside the original")));
            }
            rows.insert(1, Line::Choices(actions));
        }
        rows
    }
}

impl Panel {
    pub(in crate::ui) fn sync_documents(&mut self, backend: &dyn Backend, wake: &Waker) {
        let Some(&Scope::File(i)) = self.scope() else { return };
        let docs = &mut self.documents;
        if docs.poll() {
            self.stale = true;
            self.redraw = true;
            self.page = 0;
        }
        if !self.header.document_tab() {
            return;
        }
        if docs.wake.is_none() {
            docs.wake = Some(wake.clone());
            docs.base = backend.file(i).and_then(|f| f.path);
            let default = docs.format_options().next();
            docs.format = default;
            self.stale = true;
        }
        if self.header.tab == FileTab::Pages && docs.task.is_none() && docs.error.is_none() {
            if docs.files.is_empty()
                && docs.pending.is_empty()
                && let Some(path) = docs.base.clone()
            {
                docs.pending.push(path);
            }
            if !docs.pending.is_empty() {
                let paths = std::mem::take(&mut docs.pending);
                docs.start(backend, true, move |host, sink| {
                    let parts = paths
                        .into_iter()
                        .map(|path| {
                            let n = pages::page_count(host, sink, &path)?;
                            Ok((path, n))
                        })
                        .collect::<Result<_, CodecError>>()?;
                    Ok(Reply::Counted(parts))
                });
                self.stale = true;
            }
        }
    }

    pub(in crate::ui) fn add_pdfs(&mut self, paths: Vec<PathBuf>) {
        if self.header.tab != FileTab::Pages
            || self.documents.mode != Some(Tool::Combine)
            || self.documents.task.is_some()
        {
            return;
        }
        self.documents.error = None;
        self.documents.saved = None;
        self.documents.pending.extend(paths);
        self.redraw = true;
    }

    pub(crate) fn tool_label(&self, tool: Tool) -> Option<&str> {
        self.header.document_lines.iter().find_map(|line| match line {
            Line::Choices(choices) => choices.iter().find(|c| c.0 == tool).map(|c| c.1.as_str()),
            _ => None,
        })
    }

    pub(in crate::ui) fn document_status(&self) -> String {
        self.header
            .document_lines
            .iter()
            .filter_map(|line| match line {
                Line::Note(note) => Some(note.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(". ")
    }

    pub(in crate::ui) fn page_range(&self) -> &str {
        let d = &self.documents;
        d.files.get(d.index()).map_or("", |file| file.pages.as_str())
    }

    pub(super) fn activate_tool(&mut self, tool: Tool, backend: &dyn Backend) {
        use Tool::*;
        if !self.header.document_tab() || self.stop_rect(Stop::Tool(tool)).is_none() {
            return;
        }
        let tab = self.header.tab;
        let docs = &mut self.documents;
        self.editing_range = tool == Range;
        docs.select_all = false;
        self.redraw = true;
        self.stale = true;
        if tool == Cancel {
            if let Some(t) = &docs.task {
                t.cancel.0.store(true, Ordering::Relaxed);
            }
            return;
        }
        if docs.task.is_some() {
            return;
        }
        if matches!(tool, Open | Reveal | CopyPath) {
            let Some((path, _)) = &docs.saved else { return };
            let action = match tool {
                Open => UiAction::OpenFile(path.clone()),
                Reveal => UiAction::Reveal(path.clone()),
                _ => UiAction::CopyText(path.to_string_lossy().to_string()),
            };
            self.events.push(PanelEvent::Action(action));
            return;
        }
        docs.saved = None;
        docs.error = None;
        let i = docs.index();
        match tool {
            Pdf | Docx | Odt | Txt | Png | Jpeg => docs.format = Some(tool),
            Extract | Split | Combine => docs.mode = Some(tool),
            Add => self.events.push(PanelEvent::Action(UiAction::AddPdfs)),
            Previous if i > 0 => docs.cursor -= 1,
            Next if i + 1 < docs.files.len() => docs.cursor += 1,
            Earlier | Later => {
                let dest = if tool == Earlier { i.saturating_sub(1) } else { i + 1 };
                if dest < docs.files.len() {
                    docs.files.swap(i, dest);
                    docs.counts.swap(i, dest);
                    docs.cursor = dest;
                }
            }
            Remove if docs.files.len() > 1 => {
                docs.files.remove(i);
                docs.counts.remove(i);
                docs.cursor = i.min(docs.files.len() - 1);
            }
            Export => {
                let Some(path) = docs.base.clone() else { return };
                let mode =
                    if tab == FileTab::Convert { docs.format.unwrap_or(Pdf) } else { docs.mode.unwrap_or(Extract) };
                let sources = if mode.extension().is_some() {
                    Vec::new()
                } else if mode == Combine {
                    docs.files.clone()
                } else {
                    vec![docs.files[i].clone()]
                };
                docs.start(backend, false, move |host, sink| write_pages(host, sink, &path, mode, &sources));
                self.page = 0;
            }
            _ => {}
        }
        docs.caret = docs.files.get(docs.index()).map_or(0, |f| f.pages.len());
    }

    pub(super) fn range_input(&mut self, text: &str) {
        let d = &mut self.documents;
        let i = d.index();
        let Some(file) = d.files.get_mut(i) else { return };
        if text.is_empty()
            || !text.bytes().all(|c| c.is_ascii_digit() || matches!(c, b',' | b'-' | b' '))
            || text.len() > 4096
            || (!d.select_all && file.pages.len() + text.len() > 4096)
        {
            return;
        }
        if d.select_all {
            file.pages.clear();
            d.select_all = false;
        }
        d.caret = d.caret.min(file.pages.len());
        file.pages.insert_str(d.caret, text);
        d.caret += text.len();
        self.stale = true;
        self.redraw = true;
    }

    pub(super) fn range_key(&mut self, key: Key, mods: Modifiers) -> bool {
        let d = &mut self.documents;
        let i = d.index();
        let Some(file) = d.files.get_mut(i) else { return false };
        let text = &mut file.pages;
        d.caret = d.caret.min(text.len());
        match key {
            Key::Backspace | Key::Delete if d.select_all => {
                text.clear();
                d.caret = 0;
            }
            Key::Backspace if d.caret > 0 => {
                d.caret -= 1;
                text.remove(d.caret);
            }
            Key::Delete if d.caret < text.len() => {
                text.remove(d.caret);
            }
            Key::Home => d.caret = 0,
            Key::End => d.caret = text.len(),
            Key::Left if d.select_all => d.caret = 0,
            Key::Left => d.caret = d.caret.saturating_sub(1),
            Key::Right => d.caret = (d.caret + 1).min(text.len()),
            Key::Escape | Key::Enter | Key::Tab => self.editing_range = false,
            Key::Char('a' | 'A') if mods.ctrl || mods.logo => {
                d.caret = text.len();
                d.select_all = true;
                self.stale = true;
                self.redraw = true;
                return true;
            }
            Key::Backspace | Key::Delete => {}
            _ => return false,
        }
        d.select_all = false;
        self.stale = true;
        self.redraw = true;
        key != Key::Tab
    }
}
