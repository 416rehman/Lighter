//! Native transfer actions. The event loop owns the OS objects and only handles the final
//! paths or encoded bytes. The engine does the reading and compression in the background.

use std::path::PathBuf;
use std::sync::mpsc::TryRecvError;

use super::{ClipboardContent, FileIndex, Focus, Scope, Ui, UiAction};
use crate::backend::{PasteOutput, SubmitSource};
use crate::cells::Outcome;

impl Ui {
    pub fn paste(&mut self, result: Result<Option<ClipboardContent>, String>) {
        if self.text_field().is_some() {
            // A focused single-line control owns paste. Never import a document or
            // start a batch when the user is editing a value or the file filter.
            match result {
                Ok(Some(ClipboardContent::Text(text))) => {
                    let input: String = text.chars().take(4096).filter(|c| !c.is_control()).collect();
                    if !input.is_empty() {
                        self.text_input(&input);
                    }
                }
                Err(e) => self.show_notice(format!("Cannot paste: {e}")),
                _ => {}
            }
            return;
        }
        if self.paste_job.is_some() {
            return;
        }
        match result {
            Err(e) => self.show_notice(format!("Cannot paste: {e}")),
            Ok(None) => self.show_notice("Paste a file, path, image, SVG, XML or JSON".into()),
            Ok(Some(content)) => match self.backend.paste(content) {
                Ok(rx) => {
                    self.dismiss_unsupported();
                    self.paste_job = Some(rx);
                    self.redraw = true;
                }
                Err(e) => self.report(Err(e)),
            },
        }
    }

    pub(super) fn poll_paste(&mut self) {
        let Some(job) = &self.paste_job else { return };
        match job.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => self.show_notice("Paste interrupted".into()),
            Ok(Err(e)) => self.show_notice(e),
            Ok(Ok(PasteOutput::Paths(paths))) => self.submit(paths, SubmitSource::Clipboard),
            Ok(Ok(PasteOutput::Clipboard(content, label, stamp))) => {
                self.actions.push(UiAction::WriteClipboard(content, label, stamp));
            }
        }
        self.paste_job = None;
        self.redraw = true;
    }

    pub fn clipboard_written(&mut self, result: Result<String, String>) {
        match result {
            Ok(label) => {
                self.copied_rim = true;
                self.show_notice(label);
            }
            Err(e) => self.show_notice(format!("Cannot copy: {e}")),
        }
    }

    fn members(&self, scope: &Scope) -> Vec<FileIndex> {
        match scope {
            Scope::File(i) => vec![*i],
            Scope::SessionAll => (0..self.mirror.len() as u32).collect(),
            Scope::SessionGroup(g) => self
                .mirror
                .cells()
                .iter()
                .enumerate()
                .filter(|(_, cell)| cell.group() == *g)
                .map(|(i, _)| i as u32)
                .collect(),
            Scope::SessionCodec(id) => self.backend.codec_members(id, 0, self.mirror.len() as u32),
            Scope::Selection { files, group: None } => files.clone(),
            Scope::Selection { files, group: Some(g) } => {
                files.iter().copied().filter(|&i| self.mirror.get(i).is_some_and(|c| c.group() == *g)).collect()
            }
            _ => Vec::new(),
        }
    }

    pub(super) fn selected_files(&self) -> Vec<FileIndex> {
        if !self.selected.is_empty() {
            return self.selected.iter().copied().collect();
        }
        if let Some(scope) = self.panel.scope() {
            return self.members(scope);
        }
        if let Some(Focus::Tile(i)) = self.focus
            && let Some(tile) = self.tiles.get(i)
        {
            return vec![tile.index];
        }
        Vec::new()
    }

    pub(super) fn result_path(&self, i: FileIndex, reveal: bool) -> Option<PathBuf> {
        match self.mirror.get(i)?.outcome() {
            Outcome::Saved { .. } => self.backend.output_path(i),
            Outcome::Optimal => self.backend.file(i)?.path,
            _ if reveal => self.backend.file(i)?.path,
            _ => None,
        }
    }

    pub(super) fn export(&mut self, scope: Scope) {
        // Disk-backed tiles can go to the native drag loop immediately. Preparing the paths
        // of a whole band or materializing a byte input may take longer than one frame.
        if let Scope::File(i) = scope
            && let Some(path) = self.result_path(i, false)
        {
            self.start_drag(vec![path]);
            return;
        }
        match self.backend.prepare_export(scope.clone()) {
            Ok(Some(job)) => {
                self.export_job = Some(job);
                return;
            }
            Err(e) => {
                self.report(Err(e));
                return;
            }
            Ok(None) => {}
        }
        let paths: Vec<_> = self.members(&scope).into_iter().filter_map(|i| self.result_path(i, false)).collect();
        self.start_drag(paths);
    }

    pub(super) fn poll_export(&mut self) {
        let Some(job) = &self.export_job else { return };
        match job.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => self.show_notice("Export interrupted".into()),
            Ok(Err(e)) => self.show_notice(e),
            Ok(Ok(paths)) if self.press.is_some_and(|p| p.dragging) => self.start_drag(paths),
            Ok(Ok(_)) => {}
        }
        self.export_job = None;
    }

    fn start_drag(&mut self, paths: Vec<PathBuf>) {
        if !paths.is_empty() {
            // A native drag consumes the corresponding release, even when cancelled.
            self.press = None;
            self.actions.push(UiAction::Export(paths));
        }
    }
}
