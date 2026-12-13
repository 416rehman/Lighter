//! The filter row: an inline input over the session that filters the type chips and
//! matches file names (fuzzy, case-insensitive). Names and codec membership are read from the
//! backend in chunks under a per-frame time budget, so a million files never stall a frame.

use std::time::{Duration, Instant};

use crate::backend::{Backend, CodecSummary, FileIndex};

/// Files read per backend call while scanning names or codec membership.
const CHUNK: u32 = 512;
/// Scanning stops for the frame after this long (the rest continues next frame).
pub const SCAN_BUDGET: Duration = Duration::from_micros(1500);
/// Matches kept per strength; ↑/↓ cycle through them.
const MATCH_CAP: usize = 100_000;
/// Chips shown at once before `+N` pages (top five by count).
pub const CHIPS_PER_PAGE: usize = 5;

/// How a name matches the query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strength {
    /// The query is a substring.
    Substring,
    /// The query's characters appear in order.
    Subsequence,
}

/// Fuzzy, case-insensitive match of `needle` (already lower case) in `hay`.
pub fn fuzzy(hay: &str, needle: &str) -> Option<Strength> {
    if needle.is_empty() {
        return None;
    }
    let hay = hay.to_lowercase();
    if hay.contains(needle) {
        return Some(Strength::Substring);
    }
    let mut it = hay.chars();
    needle.chars().all(|c| it.any(|h| h == c)).then_some(Strength::Subsequence)
}

/// File-name matches of the current query, scanned incrementally.
#[derive(Debug, Default)]
struct NameScan {
    needle: String,
    next: FileIndex,
    strong: Vec<FileIndex>,
    weak: Vec<FileIndex>,
}

/// Files of one codec, scanned incrementally.
#[derive(Debug, Default)]
struct MemberScan {
    codec: Option<String>,
    next: FileIndex,
    members: Vec<FileIndex>,
}

/// State of the filter row.
#[derive(Debug, Default)]
pub struct Filter {
    query: String,
    /// Caret as a byte offset into `query` (always on a char boundary).
    caret: usize,
    chips: Vec<CodecSummary>,
    /// Chips skipped by `+N` paging (the selected chip always shows first).
    page: usize,
    /// The selected chip's codec id: the row below shows SESSION · {TYPE}.
    selected: Option<String>,
    /// Index into the combined matches (substring matches first) of the current file match.
    cursor: usize,
    names: NameScan,
    members: MemberScan,
}

impl Filter {
    pub fn new() -> Filter {
        Filter::default()
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn caret(&self) -> usize {
        self.caret
    }

    pub fn selected(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    /// Replaces the codec list (after `GroupsChanged`); a selection whose codec left clears.
    pub fn set_chips(&mut self, chips: Vec<CodecSummary>) {
        if let Some(sel) = &self.selected
            && !chips.iter().any(|c| &c.id == sel)
        {
            self.selected = None;
        }
        self.chips = chips;
        self.page = self.page.min(self.chips.len());
    }

    pub fn chips(&self) -> &[CodecSummary] {
        &self.chips
    }

    pub fn chip(&self, id: &str) -> Option<&CodecSummary> {
        self.chips.iter().find(|c| c.id == id)
    }

    /// Chips the query keeps, most files first (all of them while the query is empty).
    pub fn filtered(&self) -> Vec<usize> {
        let needle = self.query.trim().to_lowercase();
        (0..self.chips.len())
            .filter(|&i| {
                needle.is_empty() || fuzzy(&self.chips[i].name, &needle).is_some() || self.chips[i].id == needle
            })
            .collect()
    }

    /// Chips in display order for the current page. On the first page the selected chip keeps
    /// its place by count (render 11) unless `lead`; on later pages, and with `lead` (when the
    /// row cannot reach it), it comes first so it never pages away. The caller fits as many as
    /// the row has room for.
    pub fn page_order(&self, lead: bool) -> Vec<usize> {
        let kept = self.filtered();
        let selected = self.selected.as_ref().and_then(|s| kept.iter().copied().find(|&i| &self.chips[i].id == s));
        let rest: Vec<usize> = kept.iter().copied().filter(|&i| Some(i) != selected).collect();
        let start = if rest.is_empty() { 0 } else { self.page % rest.len() };
        if start == 0 && !lead {
            return kept;
        }
        selected.into_iter().chain(rest[start..].iter().copied()).chain(rest[..start].iter().copied()).collect()
    }

    /// `+N`: the next chips replace the shown ones (`shown` non-selected chips were visible).
    pub fn next_page(&mut self, shown: usize) {
        let rest = self.filtered().len() - usize::from(self.selected_kept());
        if rest == 0 {
            return;
        }
        self.page = (self.page + shown.max(1)) % rest;
    }

    fn selected_kept(&self) -> bool {
        let kept = self.filtered();
        self.selected.as_ref().is_some_and(|s| kept.iter().any(|&i| &self.chips[i].id == s))
    }

    /// Toggles a chip: selecting one shows its SESSION · {TYPE}; again clears it.
    pub fn toggle_chip(&mut self, id: &str) {
        if self.selected.as_deref() == Some(id) {
            self.selected = None;
        } else {
            self.selected = Some(id.to_owned());
        }
    }

    pub fn clear_selection(&mut self) -> bool {
        self.selected.take().is_some()
    }

    /// The chip the query names exactly (by name or id, case-insensitive): a type match.
    pub fn type_match(&self) -> Option<&CodecSummary> {
        let q = self.query.trim().to_lowercase();
        if q.is_empty() {
            return None;
        }
        self.chips.iter().find(|c| c.name.to_lowercase() == q || c.id == q)
    }

    /// The codec whose files are lit: the selected chip, else the type match.
    pub fn lit_codec(&self) -> Option<&str> {
        self.selected.as_deref().or_else(|| self.type_match().map(|c| c.id.as_str()))
    }

    // -------------------------------------------------------------------------------------
    // Editing

    pub fn insert(&mut self, text: &str) {
        let text: String = text.chars().filter(|c| !c.is_control()).collect();
        if text.is_empty() {
            return;
        }
        self.query.insert_str(self.caret, &text);
        self.caret += text.len();
        self.query_changed();
    }

    /// Backspace: the character before the caret.
    pub fn backspace(&mut self) -> bool {
        let Some((i, _)) = self.query[..self.caret].char_indices().next_back() else { return false };
        self.query.replace_range(i..self.caret, "");
        self.caret = i;
        self.query_changed();
        true
    }

    /// Delete: the character after the caret.
    pub fn delete(&mut self) -> bool {
        let Some(c) = self.query[self.caret..].chars().next() else { return false };
        self.query.replace_range(self.caret..self.caret + c.len_utf8(), "");
        self.query_changed();
        true
    }

    pub fn move_caret(&mut self, delta: i32) -> bool {
        let before = self.caret;
        if delta < 0 {
            if let Some((i, _)) = self.query[..self.caret].char_indices().next_back() {
                self.caret = i;
            }
        } else if let Some(c) = self.query[self.caret..].chars().next() {
            self.caret += c.len_utf8();
        }
        before != self.caret
    }

    pub fn caret_to(&mut self, end: bool) {
        self.caret = if end { self.query.len() } else { 0 };
    }

    pub fn clear_query(&mut self) -> bool {
        if self.query.is_empty() {
            return false;
        }
        self.query.clear();
        self.caret = 0;
        self.query_changed();
        true
    }

    fn query_changed(&mut self) {
        self.page = 0;
        self.cursor = 0;
        self.names = NameScan { needle: self.query.trim().to_lowercase(), ..NameScan::default() };
    }

    // -------------------------------------------------------------------------------------
    // Scanning

    /// Reads names and codec membership for up to [`SCAN_BUDGET`]; `files` is the session's
    /// file count. Returns true when anything new was found.
    pub fn scan(&mut self, backend: &dyn Backend, files: FileIndex) -> bool {
        let start = Instant::now();
        let mut found = false;
        let lit = self.lit_codec().map(str::to_owned);
        if self.members.codec != lit {
            self.members = MemberScan { codec: lit, ..MemberScan::default() };
            found = true;
        }
        while let Some(codec) = self.members.codec.clone()
            && self.members.next < files
            && start.elapsed() < SCAN_BUDGET
        {
            let count = CHUNK.min(files - self.members.next);
            let members = backend.codec_members(&codec, self.members.next, count);
            found |= !members.is_empty();
            self.members.members.extend(members);
            self.members.next += count;
        }
        while !self.names.needle.is_empty() && self.names.next < files && start.elapsed() < SCAN_BUDGET {
            let count = CHUNK.min(files - self.names.next);
            let names = backend.file_names(self.names.next, count);
            if names.is_empty() {
                break;
            }
            for (k, name) in names.iter().enumerate() {
                let index = self.names.next + k as FileIndex;
                match fuzzy(name, &self.names.needle) {
                    Some(Strength::Substring) if self.names.strong.len() < MATCH_CAP => {
                        self.names.strong.push(index);
                        found = true;
                    }
                    Some(Strength::Subsequence) if self.names.weak.len() < MATCH_CAP => {
                        self.names.weak.push(index);
                        found = true;
                    }
                    _ => {}
                }
            }
            self.names.next += names.len() as FileIndex;
        }
        found
    }

    /// More scanning remains for `files` files.
    pub fn scanning(&self, files: FileIndex) -> bool {
        self.members.codec.as_deref() != self.lit_codec()
            || (self.members.codec.is_some() && self.members.next < files)
            || (!self.names.needle.is_empty() && self.names.next < files)
    }

    /// The session was cleared or renumbered: start over.
    pub fn restart_scans(&mut self) {
        self.members = MemberScan::default();
        self.names = NameScan { needle: self.query.trim().to_lowercase(), ..NameScan::default() };
        self.cursor = 0;
    }

    /// Files of the lit codec found so far, ascending.
    pub fn members(&self) -> &[FileIndex] {
        &self.members.members
    }

    /// The codec [`Filter::members`] belong to.
    pub fn members_codec(&self) -> Option<&str> {
        self.members.codec.as_deref()
    }

    /// File-name matches so far.
    pub fn match_count(&self) -> usize {
        self.names.strong.len() + self.names.weak.len()
    }

    /// The current file match (substring matches first, then fuzzy ones).
    pub fn current_match(&self) -> Option<FileIndex> {
        let n = self.match_count();
        if n == 0 {
            return None;
        }
        let i = self.cursor % n;
        Some(if i < self.names.strong.len() {
            self.names.strong[i]
        } else {
            self.names.weak[i - self.names.strong.len()]
        })
    }

    /// ↑/↓: the previous or next file match.
    pub fn cycle(&mut self, delta: i32) -> bool {
        let n = self.match_count();
        if n == 0 {
            return false;
        }
        self.cursor = ((self.cursor % n) as i64 + i64::from(delta)).rem_euclid(n as i64) as usize;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{BackendError, BackendEvent, BackendStatus, FileInfo, GroupSummary, Origin, Scope};
    use crate::backend::{CancelTarget, Submission, SurfaceData, Totals, Waker};
    use crate::cells::CellMirror;
    use lighter_plugin_sdk::ParamValue;

    struct Names(Vec<(String, &'static str)>);

    impl Backend for Names {
        fn connect(&mut self, _: Waker) {}
        fn status(&self) -> BackendStatus {
            BackendStatus::Connected
        }
        fn submit(&mut self, _: Submission) -> Result<(), BackendError> {
            Ok(())
        }
        fn poll(&mut self, _: &mut Vec<BackendEvent>) {}
        fn drain_cells(&mut self, _: &mut CellMirror) {}
        fn file(&self, _: FileIndex) -> Option<FileInfo> {
            None
        }
        fn surface(&self, _: FileIndex) -> Option<SurfaceData> {
            None
        }
        fn groups(&self) -> Vec<GroupSummary> {
            Vec::new()
        }
        fn totals(&self) -> Totals {
            Totals::default()
        }
        fn value(&self, _: &Scope, _: &str) -> Option<(ParamValue, Origin)> {
            None
        }
        fn set_override(&mut self, _: Scope, _: &str, _: ParamValue) -> Result<(), BackendError> {
            Ok(())
        }
        fn reset(&mut self, _: Scope) -> Result<(), BackendError> {
            Ok(())
        }
        fn apply(&mut self, _: Scope) -> Result<(), BackendError> {
            Ok(())
        }
        fn undo(&mut self) -> Result<(), BackendError> {
            Ok(())
        }
        fn redo(&mut self) -> Result<(), BackendError> {
            Ok(())
        }
        fn cancel(&mut self, _: CancelTarget) -> Result<(), BackendError> {
            Ok(())
        }
        fn remove(&mut self, _: &[FileIndex]) -> Result<(), BackendError> {
            Ok(())
        }
        fn file_names(&self, first: FileIndex, count: u32) -> Vec<String> {
            self.0.iter().skip(first as usize).take(count as usize).map(|(n, _)| n.clone()).collect()
        }
        fn codec_members(&self, codec: &str, first: FileIndex, count: u32) -> Vec<FileIndex> {
            (first..first + count).filter(|&i| self.0.get(i as usize).is_some_and(|(_, c)| *c == codec)).collect()
        }
    }

    fn chip(id: &str, name: &str, files: u64) -> CodecSummary {
        CodecSummary { id: id.into(), name: name.into(), group: 0, files, bytes: files * 1000 }
    }

    #[test]
    fn fuzzy_prefers_substrings() {
        assert_eq!(fuzzy("Hero_A.png", "hero"), Some(Strength::Substring));
        assert_eq!(fuzzy("hero_a.png", "hap"), Some(Strength::Subsequence));
        assert_eq!(fuzzy("hero_a.png", "zz"), None);
        assert_eq!(fuzzy("anything", ""), None);
    }

    #[test]
    fn typing_scans_names_and_cycles_matches() {
        let files: Vec<(String, &str)> = (0..10_000)
            .map(|i| (if i % 1000 == 7 { format!("hero_{i}.png") } else { format!("IMG_{i:05}.jpg") }, "jpeg"))
            .collect();
        let backend = Names(files);
        let mut f = Filter::new();
        f.insert("hero");
        assert_eq!(f.query(), "hero");
        while f.scanning(10_000) {
            f.scan(&backend, 10_000);
        }
        assert_eq!(f.match_count(), 10);
        assert_eq!(f.current_match(), Some(7));
        assert!(f.cycle(1));
        assert_eq!(f.current_match(), Some(1007));
        f.cycle(-2);
        assert_eq!(f.current_match(), Some(9007));
        assert!(f.backspace());
        assert_eq!(f.query(), "her");
        assert!(f.scanning(10_000), "a new query scans again");
    }

    #[test]
    fn chips_filter_page_and_keep_the_selection_first() {
        let mut f = Filter::new();
        f.set_chips(vec![
            chip("png", "PNG", 4210),
            chip("pdf", "PDF", 1840),
            chip("mp4", "MP4", 920),
            chip("svg", "SVG", 42),
            chip("wav", "WAV", 18),
            chip("gif", "GIF", 9),
            chip("tiff", "TIFF", 3),
        ]);
        assert_eq!(f.page_order(false)[..3], [0, 1, 2]);
        f.toggle_chip("svg");
        assert_eq!(f.page_order(false)[..5], [0, 1, 2, 3, 4], "on the first page it keeps its place");
        assert_eq!(f.page_order(true)[0], 3, "or leads when the row cannot reach it");
        f.next_page(4);
        assert_eq!(f.page_order(false)[..3], [3, 5, 6], "later pages lead with it");
        f.insert("svg");
        assert_eq!(f.filtered(), [3]);
        assert_eq!(f.type_match().map(|c| c.id.as_str()), Some("svg"));
        f.toggle_chip("svg");
        assert_eq!(f.selected(), None);
        assert_eq!(f.lit_codec(), Some("svg"), "an exact type name lights its files");
    }

    #[test]
    fn codec_members_are_scanned_for_the_lit_type() {
        let files: Vec<(String, &str)> =
            (0..9000).map(|i| (format!("f{i}"), if i % 3 == 0 { "svg" } else { "png" })).collect();
        let backend = Names(files);
        let mut f = Filter::new();
        f.set_chips(vec![chip("png", "PNG", 6000), chip("svg", "SVG", 3000)]);
        f.toggle_chip("svg");
        while f.scanning(9000) {
            f.scan(&backend, 9000);
        }
        assert_eq!(f.members().len(), 3000);
        assert_eq!(&f.members()[..3], &[0, 3, 6]);
    }

    #[test]
    fn caret_edits_respect_characters() {
        let mut f = Filter::new();
        f.insert("aé");
        assert!(f.move_caret(-1));
        f.insert("b");
        assert_eq!(f.query(), "abé");
        assert!(f.delete());
        assert_eq!(f.query(), "ab");
        f.caret_to(false);
        assert!(!f.backspace());
        assert!(f.clear_query());
    }
}
