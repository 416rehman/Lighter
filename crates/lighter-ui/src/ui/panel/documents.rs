//! Document edits, page counts and the selected page's on-demand preview.
use super::file::{Line, PlanView};
use super::{Backend, FileTab, Key, Modifiers, Panel, PanelEvent, Scope, Setting, Stop, UiAction};
use crate::backend::{Preview, Waker};
use crate::engine::documents::{DocumentPlan, PageMode, format_label, page_preview};
use codec_docs::{
    convert,
    pdf::pages::{self, Source},
};
use lighter_plugin_sdk::{CodecError, ProgressSink};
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
    Cancel,
    Retry,
}

impl Tool {
    pub const ALL: [Self; 18] = [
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
        Self::Cancel,
        Self::Retry,
    ];
    fn extension(self) -> Option<&'static str> {
        match self {
            Self::Pdf => Some("pdf"),
            Self::Docx => Some("docx"),
            Self::Odt => Some("odt"),
            Self::Txt => Some("txt"),
            Self::Png => Some("png"),
            Self::Jpeg => Some("jpg"),
            _ => None,
        }
    }
    pub fn help(self) -> &'static str {
        match self {
            Self::Pdf => "Keep selected PDF pages in order, or create a PDF from document text.",
            Self::Docx => "Create an editable Word document from the text.",
            Self::Odt => "Create an editable OpenDocument text file.",
            Self::Txt => "Save the text in a UTF-8 file.",
            Self::Png => "Save one PNG per selected page. Change the resolution under Compress.",
            Self::Jpeg => "Save one JPEG per selected page. Set DPI and intensity under Compress.",
            Self::Extract => "Use only the selected pages, in the order entered.",
            Self::Split => "Save one document per range or one image per page. Leave blank for every page.",
            Self::Combine => "Assemble the selected pages from each PDF, in the chosen order.",
            Self::Add => "Choose more PDFs to append to the list.",
            Self::Previous => "Review the previous PDF and edit its selection.",
            Self::Next => "Review the next PDF and edit its selection.",
            Self::Earlier => "Move this PDF one place earlier in the output.",
            Self::Later => "Move this PDF one place later in the output.",
            Self::Remove => "Remove this PDF from the list. Its file stays on disk.",
            Self::Range => "Enter page numbers or ranges such as 1, 3-5. Clear the field to use every page.",
            Self::Cancel => "Stop reading the page count.",
            Self::Retry => "Read the document again.",
        }
    }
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
    mode: PageMode,
    format: Option<Tool>,
    task: Option<Task<Vec<u32>>>,
    preview_key: Option<(PathBuf, u32)>,
    rendering: Option<Task<Preview>>,
    pub(super) preview: Option<Preview>,
    pub(super) error: Option<String>,
    dirty: bool,
}

#[derive(Default)]
struct Cancel(AtomicBool);
impl ProgressSink for Cancel {
    fn progress(&self, _percent: u8) {}
    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

struct Task<T> {
    rx: Receiver<Result<T, String>>,
    cancel: Arc<Cancel>,
}

impl<T: Send + 'static> Task<T> {
    fn start(
        name: &str,
        wake: Waker,
        run: impl FnOnce(&Cancel) -> Result<T, CodecError> + Send + 'static,
    ) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel(1);
        let cancel = Arc::new(Cancel::default());
        let token = cancel.clone();
        std::thread::Builder::new().name(name.into()).spawn(move || {
            let result = run(&token).map_err(|e| e.to_string());
            if tx.send(result).is_ok() {
                wake.wake();
            }
        })?;
        Ok(Self { rx, cancel })
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.cancel.0.store(true, Ordering::Relaxed);
    }
}

impl Documents {
    fn init(&mut self, path: PathBuf, plan: Option<DocumentPlan>) {
        let pdf = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf"));
        self.base = Some(path.clone());
        if let Some(plan) = plan {
            self.mode = plan.mode;
            self.format = Tool::ALL.into_iter().find(|t| t.extension() == Some(plan.format));
            self.files = plan.sources;
        } else {
            self.format = pdf.then_some(Tool::Pdf);
            self.files.push(Source { path, pages: String::new() });
        }
    }

    fn is_pdf(&self) -> bool {
        self.base.as_deref().and_then(Path::extension).is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
    }

    fn image(&self) -> bool {
        matches!(self.format, Some(Tool::Jpeg | Tool::Png))
    }

    fn index(&self) -> usize {
        if self.mode == PageMode::Combine {
            self.cursor
        } else {
            self.files.iter().position(|s| Some(&s.path) == self.base.as_ref()).unwrap_or(0)
        }
    }

    fn plan(&self) -> Option<DocumentPlan> {
        let format = self.format?.extension()?;
        let base = self.base.clone()?;
        let sources = if self.mode == PageMode::Combine {
            self.files.clone()
        } else {
            let file = self.files.get(self.index())?;
            if format == "pdf" && self.is_pdf() && self.mode == PageMode::Extract && file.pages.trim().is_empty() {
                return None;
            }
            vec![file.clone()]
        };
        Some(DocumentPlan { base, sources, mode: self.mode, format })
    }

    fn start(&mut self, backend: &dyn Backend, index: u32, wake: Waker) {
        let Some(host) = backend.host_services() else {
            self.error = Some("Document tools are still loading.".into());
            return;
        };
        let base = self.base.clone();
        let original = backend.original_path(index);
        let paths = self.files[self.counts.len()..].iter().map(|s| s.path.clone()).collect::<Vec<_>>();
        let task = Task::start("lighter-page-count", wake, move |token| {
            let source = original();
            paths
                .into_iter()
                .map(|path| {
                    let path = if Some(&path) == base.as_ref() { source.as_deref().unwrap_or(&path) } else { &path };
                    pages::page_count(host.as_ref(), token, path)
                })
                .collect()
        });
        match task {
            Ok(task) => self.task = Some(task),
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    fn poll(&mut self) -> bool {
        let Some(task) = self.task.as_ref() else { return false };
        let result = match task.rx.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err("Could not read the page count".into()),
            Ok(r) => r,
        };
        self.task = None;
        match result {
            Ok(counts) => self.counts.extend(counts),
            Err(e) => {
                if !self.counts.is_empty() {
                    self.files.truncate(self.counts.len());
                    self.cursor = self.cursor.min(self.files.len() - 1);
                    self.dirty = true;
                }
                self.error = Some(e);
            }
        }
        true
    }

    fn preview_source(&self) -> Option<(PathBuf, u32)> {
        let index = self.index();
        let source = self.files.get(index)?;
        let count = *self.counts.get(index)?;
        let page = pages::page_numbers(&source.pages, count).ok()?.next()?;
        Some((source.path.clone(), page))
    }

    fn request_preview(&mut self, backend: &dyn Backend, file: u32, wake: &Waker) {
        let desired = self.preview_source();
        if self.preview_key == desired {
            return;
        }
        self.rendering = None;
        self.preview = None;
        self.preview_key.clone_from(&desired);
        let Some((path, page)) = desired else { return };
        let Some(host) = backend.host_services() else { return };
        let original = (Some(&path) == self.base.as_ref()).then(|| backend.original_path(file));
        self.rendering = Task::start("lighter-page-preview", wake.clone(), move |token| {
            // Avoid launching a renderer for every digit of a page number.
            std::thread::sleep(std::time::Duration::from_millis(100));
            if token.is_cancelled() {
                return Err(CodecError::Cancelled);
            }
            let source = original.and_then(|resolve| resolve()).unwrap_or(path);
            page_preview(host.as_ref(), token, &source, page)
        })
        .ok();
    }

    fn poll_preview(&mut self) -> bool {
        let Some(task) = self.rendering.as_ref() else { return false };
        match task.rx.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Ok(Ok(image)) => self.preview = Some(image),
            // Preview availability must never gate an export.
            Ok(Err(message)) => tracing::debug!(%message, "PDF preview unavailable"),
            Err(TryRecvError::Disconnected) => {}
        }
        self.rendering = None;
        true
    }

    fn selected(&self) -> Result<(u32, u64), String> {
        let i = self.index();
        if self.counts.len() != self.files.len() || self.files.is_empty() {
            return Err("Reading page count…".into());
        }
        let count =
            |id: usize| pages::selected_count(&self.files[id].pages, self.counts[id]).map_err(|e| e.to_string());
        let active = count(i)?;
        if self.mode != PageMode::Combine {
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
        [Tool::Pdf, Tool::Jpeg, Tool::Png, Tool::Docx, Tool::Odt, Tool::Txt].into_iter().filter(move |t| match t {
            Tool::Pdf if self.is_pdf() => true,
            Tool::Png | Tool::Jpeg => self.is_pdf(),
            _ => convert::supports(ext, t.extension().unwrap()),
        })
    }

    fn problem(&self, rows: &[Setting]) -> Option<String> {
        if let Some(row) = rows.iter().find(|r| r.mixed && matches!(r.def.key, "dpi" | "max_size")) {
            return super::controls::parse_scalar(row, "").err();
        }
        if self.is_pdf() {
            if let Err(error) = self.selected() {
                return Some(error);
            }
            if self.mode == PageMode::Combine && self.files.len() < 2 {
                return Some("Add another PDF to combine pages".into());
            }
        }
        if self.format == Some(Tool::Jpeg)
            && rows.iter().any(|r| r.def.key == "intensity" && r.value == super::ParamValue::Enum(0))
        {
            return Some("JPEG needs Balanced or Aggressive intensity. Choose PNG to keep lossless quality.".into());
        }
        None
    }

    pub(super) fn summary(&self, rows: &[Setting]) -> String {
        if let Some(error) = self.problem(rows) {
            return error;
        }
        let Some(format) = self.format else { return "Choose an output format".into() };
        let name = format_label(format.extension().unwrap());
        let mut steps = Vec::new();
        if let Ok((used, total)) = self.selected() {
            let i = self.index();
            let input = &self.files[i];
            let pages = input.pages.trim();
            let source = self.counts[i];
            let range = if pages.is_empty() {
                if used == 1 { "1 page".into() } else { format!("All {used} pages") }
            } else if used == 1 {
                let page = pages::page_numbers(pages, source).ok().and_then(|mut p| p.next()).unwrap_or(1);
                format!("Page {page} of {source}")
            } else {
                format!("{used} of {source} pages")
            };
            steps.push(if self.mode == PageMode::Combine {
                format!("{range} · {total} pages combined")
            } else {
                range
            });
            let outputs = if self.image() {
                total
            } else if self.mode == PageMode::Split {
                if pages.is_empty() { total } else { pages.split(',').count() as u64 }
            } else {
                1
            };
            steps.push(if outputs > 1 { format!("{outputs} {name} files") } else { name });
        } else {
            steps.push(name);
        }
        let mut summary = steps.join(" → ");
        let setting = |key: &str| rows.iter().find(|r| r.def.key == key).map(|r| r.def.display(r.value));
        if self.image() {
            summary.push_str(&format!(" · {} DPI", setting("dpi").unwrap_or_else(|| "150".into())));
        }
        if format != Tool::Txt {
            if let Some(intensity) = setting("intensity") {
                summary.push_str(&format!(" · {intensity}"));
            }
            if let Some(target) = setting("max_size").filter(|v| v != "Off") {
                summary.push_str(&format!(" · {target} per file"));
                if self.image() {
                    summary.push_str(" · May reduce dimensions");
                }
            }
        }
        summary
    }

    pub(super) fn describe(&self, tab: FileTab, editing: bool, rows: &[Setting], doc_tab: bool) -> PlanView {
        use Tool::*;
        let mut view = PlanView::default();
        let plan = self.plan();
        if !doc_tab && plan.is_none() {
            return view;
        }
        let lines = &mut view.lines;
        view.copy = plan.is_some();
        view.image = self.image();
        if self.base.is_none() {
            lines.push(Line::Note("Save the original to disk to use document tools.".into()));
            view.blocked = true;
            return view;
        }
        view.blocked = self.format.is_none() || self.problem(rows).is_some();
        if tab == FileTab::Convert {
            let options = self
                .format_options()
                .map(|t| (t, format_label(t.extension().unwrap()), self.format == Some(t), true))
                .collect();
            lines.push(Line::Choices(options));
        }
        if self.is_pdf() && doc_tab {
            if self.task.is_some() {
                lines.push(Line::Note("Reading page count…".into()));
                lines.push(Line::Choices(vec![action(Cancel, "Cancel", true)]));
                return view;
            }
            if self.counts.is_empty() {
                if self.error.is_some() {
                    lines.push(Line::Choices(vec![action(Retry, "Read again", true)]));
                }
                return view;
            }
            let i = self.index();
            let active = &self.files[i];
            if tab == FileTab::Pages {
                let mut modes = vec![
                    (Extract, "Extract".into(), self.mode == PageMode::Extract, true),
                    (Split, "Split".into(), self.mode == PageMode::Split, true),
                    (Combine, "Combine".into(), self.mode == PageMode::Combine, true),
                ];
                if self.mode == PageMode::Combine {
                    modes.push(action(Add, "+ Add PDFs", true));
                }
                lines.push(Line::Choices(modes));
            }
            if self.mode == PageMode::Combine {
                let n = self.files.len();
                let name = active.path.file_name().unwrap_or_default().to_string_lossy();
                lines.push(Line::Note(format!("PDF {} of {n}  ·  {name}", i + 1)));
                if n > 1 {
                    let mut nav = vec![action(Previous, "Previous", i > 0), action(Next, "Next", i + 1 < n)];
                    if tab == FileTab::Pages {
                        nav.extend([
                            action(Earlier, "Move up", i > 0),
                            action(Later, "Move down", i + 1 < n),
                            action(Remove, "Remove", Some(&active.path) != self.base.as_ref()),
                        ]);
                    }
                    lines.push(Line::Choices(nav));
                }
            }
            let mut text = active.pages.clone();
            if editing && self.select_all && !text.is_empty() {
                text = format!("⟦{text}⟧");
            } else if editing {
                text.insert(self.caret.min(text.len()), '│');
            } else if text.is_empty() {
                text = if self.mode == PageMode::Split { "Each page" } else { "All" }.into();
            }
            let hint = match (active.pages.is_empty(), self.counts[i]) {
                (false, _) | (_, 0 | 1) => "",
                (_, 2) => "     e.g. 2",
                (_, 3) => "     e.g. 1, 3",
                _ => "     e.g. 1, 3-4",
            };
            lines.push(Line::Choices(vec![action(Range, &format!("Pages   {text}{hint}"), true)]));
        }
        lines.push(Line::Note(self.summary(rows)));
        if tab == FileTab::Convert
            && self.format.is_some()
            && !self.image()
            && !(self.is_pdf() && self.format == Some(Pdf))
        {
            lines.push(Line::Note(
                "Text and page breaks only. Layout, images and tables are omitted. Scans require OCR.".into(),
            ));
        }
        view
    }
}

impl Panel {
    pub(in crate::ui) fn sync_documents(
        &mut self,
        backend: &mut dyn Backend,
        wake: &Waker,
        previews: &mut crate::preview::PreviewStore,
    ) {
        let Some(&Scope::File(i)) = self.scope() else { return };
        let docs = &mut self.documents;
        if docs.base.is_none() {
            let pdf = self
                .header
                .file
                .as_ref()
                .is_some_and(|f| f.name.rsplit_once('.').is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("pdf")));
            if !(pdf || self.header.document_tab() || self.header.has_document_plan) {
                return;
            }
            let Some(path) = backend.file(i).and_then(|f| f.path) else { return };
            docs.init(path, backend.document_plan(i));
            self.stale = true;
        }
        let counted = docs.poll();
        if counted {
            self.stale = true;
            self.redraw = true;
            self.page = 0;
        }
        if docs.is_pdf() && docs.task.is_none() && docs.error.is_none() && docs.files.len() > docs.counts.len() {
            docs.start(backend, i, wake.clone());
            self.stale = true;
        }
        if docs.is_pdf() && self.files <= 100 && (counted || docs.dirty) {
            docs.request_preview(backend, i, wake);
            if docs.preview.is_none() {
                previews.remove(i);
            }
        }
        if docs.poll_preview() {
            self.redraw = true;
            // The grid can reuse this page after selection moves to the exported image.
            if let Some(image) = &docs.preview
                && docs.preview_key.as_ref().map(|(path, _)| path) == docs.base.as_ref()
            {
                previews.insert(i, image);
            }
        }
        if docs.dirty {
            match backend.set_document_plan(i, docs.plan()) {
                Ok(()) => self.read_for = None,
                Err(err) => self.events.push(PanelEvent::Error(err)),
            }
            docs.dirty = false;
        }
    }

    pub(in crate::ui) fn add_pdfs(&mut self, paths: Vec<PathBuf>) {
        let docs = &mut self.documents;
        if self.header.tab != FileTab::Pages
            || docs.mode != PageMode::Combine
            || docs.task.is_some()
            || paths.is_empty()
        {
            return;
        }
        docs.error = None;
        docs.cursor = docs.files.len();
        docs.files.extend(paths.into_iter().map(|path| Source { path, pages: String::new() }));
        docs.dirty = true;
        self.redraw = true;
    }

    pub(crate) fn tool_label(&self, tool: Tool) -> Option<&str> {
        self.header.plan.lines.iter().find_map(|line| match line {
            Line::Choices(choices) => choices.iter().find(|c| c.0 == tool).map(|c| c.1.as_str()),
            _ => None,
        })
    }

    pub(in crate::ui) fn plan_status(&self) -> String {
        self.header
            .plan
            .lines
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

    pub(super) fn activate_tool(&mut self, tool: Tool) {
        use Tool::*;
        if !self.header.document_tab() || self.stop_rect(Stop::Tool(tool)).is_none() {
            return;
        }
        let docs = &mut self.documents;
        self.editing_range = tool == Range;
        self.redraw = true;
        self.stale = true;
        if tool == Cancel {
            if let Some(t) = &docs.task {
                t.cancel.0.store(true, Ordering::Relaxed);
            }
            return;
        }
        docs.error = None;
        let i = docs.index();
        match tool {
            Pdf | Docx | Odt | Txt | Png | Jpeg => docs.format = Some(tool),
            Extract => docs.mode = PageMode::Extract,
            Split => docs.mode = PageMode::Split,
            Combine => docs.mode = PageMode::Combine,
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
            _ => {}
        }
        docs.caret = docs.files.get(docs.index()).map_or(0, |f| f.pages.len());
        docs.select_all = tool == Range && docs.caret > 0;
        docs.dirty |= !matches!(tool, Range | Add | Retry);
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
        d.dirty = true;
        self.stale = true;
        self.redraw = true;
    }

    pub(super) fn range_key(&mut self, key: Key, mods: Modifiers) -> bool {
        let d = &mut self.documents;
        let i = d.index();
        let Some(file) = d.files.get_mut(i) else { return false };
        let text = &mut file.pages;
        d.dirty |= matches!(key, Key::Backspace | Key::Delete);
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
