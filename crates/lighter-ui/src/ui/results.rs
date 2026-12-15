//! Result controls always act on the engine's committed path, including collisions,
//! alternate formats and in-place optimizations. No filesystem lookups during paint.

use std::path::PathBuf;

use crate::measured::format_size;

use super::{Focus, Scope, Ui, UiAction};
use crate::backend::{Backend, FileIndex, FileInfo};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResultAction {
    Open,
    Reveal,
    CopyPath,
    OpenOriginal,
    RevealOriginal,
    CopyOriginalPath,
    Rerun,
    Remove,
    UseResult,
}

impl ResultAction {
    pub const RESULT: [Self; 3] = [Self::Open, Self::Reveal, Self::CopyPath];
    pub const ORIGINAL: [Self; 3] = [Self::OpenOriginal, Self::RevealOriginal, Self::CopyOriginalPath];
    pub const ALL: [Self; 9] = [
        Self::Open,
        Self::Reveal,
        Self::CopyPath,
        Self::OpenOriginal,
        Self::RevealOriginal,
        Self::CopyOriginalPath,
        Self::Rerun,
        Self::Remove,
        Self::UseResult,
    ];

    pub fn original(self) -> bool {
        Self::ORIGINAL.contains(&self)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Open => "Open result",
            Self::OpenOriginal => "Open original",
            Self::Reveal => "Show in folder",
            Self::RevealOriginal => "Show original in folder",
            Self::CopyPath => "Copy path",
            Self::CopyOriginalPath => "Copy original path",
            Self::Rerun => "Run again",
            Self::Remove => "Remove from list",
            Self::UseResult => "Use result",
        }
    }
}

/// Kept with the FILE header until the selected file or its settings change.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct FileResult {
    pub name: String,
    pub original: bool,
    pub count: usize,
    pub heading: &'static str,
    pub size: String,
}

impl FileResult {
    pub fn read(backend: &dyn Backend, index: FileIndex, info: &FileInfo) -> Option<Self> {
        let size = info.bytes_out?;
        if info.error.is_some() {
            return None;
        }
        let (path, original) = match backend.output_path(index) {
            Some(path) => (path, false),
            None if size == info.bytes_in => (info.path.clone()?, true),
            None => return None,
        };
        let mut size = format_size(size);
        if backend.target_missed(index) {
            size.push_str(" · Over target");
        }
        if !original && info.path.is_some() && backend.source_path(index).is_none() {
            size.push_str(" · Undo restores original");
        }
        let heading = if original { "Done · Unchanged" } else { "Saved" };
        let count = if original { 1 } else { backend.output_count(index).max(1) };
        Some(Self { name: path.file_name()?.to_string_lossy().into_owned(), original, count, heading, size })
    }

    pub fn source(backend: &dyn Backend, index: FileIndex, info: &FileInfo, result: Option<&Self>) -> Option<Self> {
        if result.is_some_and(|r| r.original) {
            return None;
        }
        let path = backend.source_path(index)?;
        Some(Self {
            name: path.file_name()?.to_string_lossy().into_owned(),
            original: true,
            count: 1,
            heading: "Original",
            size: format_size(info.bytes_in),
        })
    }

    pub fn actions(&self) -> [ResultAction; 3] {
        if self.original { ResultAction::ORIGINAL } else { ResultAction::RESULT }
    }
}

/// The tile or hover readout names the actual output. The file settings header keeps the input.
pub(super) fn display_file(backend: &dyn Backend, index: FileIndex) -> Option<FileInfo> {
    let mut info = backend.file(index)?;
    if info.bytes_out.is_some()
        && info.error.is_none()
        && let Some(path) = backend.output_path(index)
        && let Some(name) = path.file_name()
    {
        info.name = format!("Saved · {}", name.to_string_lossy());
    }
    Some(info)
}

impl Ui {
    /// Never resolve a shortcut against an entire band or a multi-file square.
    pub(super) fn result_file(&self) -> Option<FileIndex> {
        if let Some(Scope::File(i)) = self.panel.scope() {
            return Some(*i);
        }
        if self.panel.is_open() || self.text_field.is_some() {
            return None;
        }
        if let Some(Focus::Tile(slot)) = self.focus {
            return self.tiles.get(slot).map(|t| t.index);
        }
        if let Some(tile) = self.hovered_tile.and_then(|slot| self.tiles.get(slot)) {
            return Some(tile.index);
        }
        if let Some(square) = self.mosaic.hovered()
            && let [i] = square.files.as_slice()
        {
            return Some(*i);
        }
        (self.file_count() == 1).then_some(0)
    }

    pub(super) fn result_action(&mut self, file: FileIndex, action: ResultAction) {
        match action {
            ResultAction::UseResult => {
                let result = self.backend.import_results(&[file]);
                self.report(result);
                return;
            }
            ResultAction::Rerun => {
                let result = self.backend.rerun(&[file]);
                self.report(result);
                self.redraw = true;
                return;
            }
            ResultAction::Remove => {
                self.remove_files(&[file]);
                return;
            }
            _ => {}
        }
        // Resolve again on activation: undo, removal or a rerun may have invalidated the
        // path since the last frame. Do not reveal a source as a failed job's result.
        let original = action.original();
        let path = if original { self.backend.source_path(file) } else { self.result_path(file, false) };
        let Some(path) = path else {
            self.show_notice(if original { "Original unavailable" } else { "No result file available" }.into());
            return;
        };
        self.send_result_action(path, action);
    }

    fn send_result_action(&mut self, path: PathBuf, action: ResultAction) {
        self.actions.push(match action {
            ResultAction::Open | ResultAction::OpenOriginal => UiAction::OpenFile(path),
            ResultAction::Reveal | ResultAction::RevealOriginal => UiAction::Reveal(path),
            ResultAction::CopyPath | ResultAction::CopyOriginalPath => {
                let Some(text) = path.to_str() else {
                    self.show_notice("This path cannot be copied as text".into());
                    return;
                };
                self.copy_feedback = Some("Path copied");
                UiAction::CopyText(text.to_owned())
            }
            ResultAction::Rerun | ResultAction::Remove | ResultAction::UseResult => return,
        });
    }
}
