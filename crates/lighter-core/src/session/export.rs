//! Stage a file's selected content, optimize each output, then publish the set together.

use super::*;
use std::any::Any;

/// File-specific instructions that travel with the scalar settings.
pub trait ExportPlan: Any + std::fmt::Debug + Send + Sync {
    fn prepare(&self, job: &ExportJob<'_>) -> Result<Vec<ExportFile>, CodecError>;
}

impl dyn ExportPlan {
    pub fn downcast_ref<T: ExportPlan>(&self) -> Option<&T> {
        (self as &dyn Any).downcast_ref()
    }
}

pub struct ExportJob<'a> {
    pub input: &'a InputSource,
    pub config: &'a ResolvedConfig,
    pub sink: &'a dyn ProgressSink,
    pub host: &'a dyn HostServices,
    services: &'a Services,
}

/// A complete result in private scratch space. Only the engine may publish it.
pub struct ExportFile {
    path: PathBuf,
    suffix: String,
    extension: String,
    dimensions: Option<(u32, u32)>,
    notes: Vec<String>,
}

impl<'a> ExportJob<'a> {
    pub(super) fn new(
        core: &'a SessionCore,
        input: &'a InputSource,
        config: &'a ResolvedConfig,
        sink: &'a dyn ProgressSink,
    ) -> Self {
        Self { input, config, sink, host: core.engine.host.as_ref(), services: &core.engine.services }
    }

    /// Apply the destination codec once. If there is nothing to gain, keep the
    /// selected pages or converted document, never the original unedited file.
    pub fn optimize(
        &self,
        path: PathBuf,
        suffix: &str,
        extension: &str,
        config: &ResolvedConfig,
        sink: &dyn ProgressSink,
    ) -> Result<ExportFile, CodecError> {
        let scratch = self.input.scratch();
        if !pipeline::valid_extension(extension)
            || suffix.contains(['/', '\\', ':'])
            || !path.canonicalize()?.starts_with(scratch.canonicalize()?)
        {
            return Err(CodecError::Other("Invalid staged export".into()));
        }
        let staged = InputSource::from_path(&path, scratch)?;
        let codec = self
            .services
            .registry
            .sniff(staged.header(), staged.name())
            .ok_or_else(|| CodecError::Unsupported(format!("Cannot optimize {}", staged.name())))?;
        let mut result = ExportFile {
            path,
            suffix: suffix.into(),
            extension: extension.into(),
            dimensions: None,
            notes: Vec::new(),
        };
        let mut actual = staged.extension();
        let mut written = staged.len();
        if let Some(out) = pipeline::compress(self.services, codec, &staged, config, sink)? {
            written = out.len;
            if !out.extension.is_empty() {
                actual = out.extension;
            }
            result.dimensions = out.output.width.zip(out.output.height);
            result.notes = out.output.notes;
            match out.output.data {
                OutputData::Bytes(data) => fs::write(&result.path, data)?,
                OutputData::File(path) => result.path = path,
            }
        }
        if written == 0 || output::format_changed(extension, &actual) {
            return Err(CodecError::Other(format!("Could not create a {} file", extension.to_ascii_uppercase())));
        }
        if config.max_size_for(staged.len()).is_some_and(|limit| written > limit)
            && !result.notes.iter().any(|note| note == crate::solver::NOTE_UNREACHABLE)
        {
            result.notes.push(crate::solver::NOTE_UNREACHABLE.into());
        }
        Ok(result)
    }
}

impl SessionCore {
    pub(super) fn publish_export(
        &self,
        id: FileId,
        info: &JobInfo,
        prev: Option<&CommitRecord>,
        files: Vec<ExportFile>,
        job: &ExportJob<'_>,
    ) -> Result<Finish, CodecError> {
        let first = files.first().ok_or_else(|| CodecError::Other("No files to save".into()))?;
        let original =
            info.path.as_deref().ok_or_else(|| CodecError::Other("Save the original to disk first".into()))?;
        let out_cfg = read(&self.engine.global).output();
        let dir = output_directory(original, OutputMode::Beside, &out_cfg.folder, info.from_result)?;
        let dimensions = first.dimensions;
        let ext = output::format_changed(&output::extension_lowercase(&info.name), &first.extension)
            .then(|| first.extension.clone());
        let stem = output::split_name(&info.name).0;
        let taken = |p: &Path| lock(&self.engine.replacing).contains(&paths::path_key(p));
        let mut pending = Vec::with_capacity(files.len());
        let mut notes = Vec::new();
        let mut out_len = 0;
        for item in files {
            if job.sink.is_cancelled() {
                return Err(CodecError::Cancelled);
            }
            let size = fs::metadata(&item.path)?.len();
            let mut temp = TempFile::adopt(&item.path, &dir).map_err(|e| write_error(&dir, &e))?;
            temp.finish().map_err(|e| write_error(&dir, &e))?;
            out_len += size;
            for note in item.notes {
                if !notes.contains(&note) {
                    notes.push(note);
                }
            }
            pending.push((temp, item.suffix, item.extension, size));
        }
        let _gate = read(&self.disk_gate);
        if job.sink.is_cancelled() || read(&self.store).table.has_flag(id, flags::REMOVED) {
            return Err(CodecError::Cancelled);
        }
        if let Some(prev) = prev.filter(|c| c.mode == CommitMode::Overwrite) {
            self.uncommit(id, info, prev)?;
        }
        let journal = self.journal().map_err(|e| tracing::warn!(error = %e, "undo journal unavailable")).ok();
        let mut additional = Vec::new();
        for (part, (temp, suffix, extension, size)) in pending.into_iter().enumerate() {
            let path = output::publish_noclobber_with_suffix(
                temp,
                &dir,
                stem,
                Some(OsStr::new(&extension)),
                OutputMode::Beside,
                &suffix,
                &taken,
            )
            .map_err(|e| {
                if part == 0 {
                    write_error(&dir, &e)
                } else {
                    CodecError::Io(format!("{part} files saved before the error: {e}"))
                }
            })?;
            if part == 0 {
                let record = CommitRecord {
                    mode: CommitMode::Beside,
                    out_mtime: fs::metadata(&path).and_then(|m| m.modified()).ok(),
                    output: path,
                    out_len: size,
                    original_trash: None,
                };
                self.record(id, original, job.input.len(), record, journal.as_deref());
            } else {
                if let Some(journal) = &journal {
                    let entry = CommitEntry {
                        mode: CommitMode::Beside,
                        original: paths::display_path(original),
                        output: paths::display_path(&path),
                        original_size: job.input.len(),
                        output_size: size,
                        original_trash: None,
                    };
                    if let Err(e) = journal.commit_part(id.0, part as u32, &entry) {
                        tracing::warn!(error = %e, "cannot append to the undo journal");
                    }
                }
                additional.push(path);
            }
        }
        let mut x = lock(&self.extras);
        if additional.is_empty() {
            if let Some(dims) = dimensions {
                x.dimensions.insert(id.0, dims);
            }
        } else {
            x.additional_outputs.insert(id.0, additional);
        }
        Ok(Finish::Done { out_len, ssim: None, ext, notes })
    }
}

impl Session {
    pub fn export<T: ExportPlan + Clone>(&self, file: FileId) -> Option<T> {
        read(&self.0.cascade).exports.get(&file)?.downcast_ref::<T>().cloned()
    }

    fn with_outputs<T: Default>(&self, id: FileId, inspect: impl FnOnce(&Path, &[PathBuf]) -> T) -> T {
        let store = read(&self.0.store);
        if id.0 >= store.table.len()
            || store.table.status(id) != FileStatus::Done
            || store.table.has_flag(id, flags::REMOVED)
        {
            return T::default();
        }
        let x = lock(&self.0.extras);
        let Some(first) = x.commits.get(&id.0) else { return T::default() };
        let rest = x.additional_outputs.get(&id.0).map_or(&[][..], Vec::as_slice);
        inspect(&first.output, rest)
    }

    /// Every file in the latest export, in output order.
    pub fn output_paths(&self, id: FileId) -> Vec<PathBuf> {
        self.with_outputs(id, |first, rest| std::iter::once(first.to_owned()).chain(rest.iter().cloned()).collect())
    }

    pub fn output_count(&self, id: FileId) -> usize {
        self.with_outputs(id, |_, rest| 1 + rest.len())
    }

    pub fn is_result_input(&self, id: FileId) -> bool {
        let store = read(&self.0.store);
        id.0 < store.table.len() && store.table.has_flag(id, flags::FROM_RESULT)
    }

    /// Bring the selected exports back for another edit, leaving all saved copies untouched.
    /// Reads headers on the caller's thread. Repeated clicks select existing inputs.
    pub fn import_results(&self, sources: &[FileId]) -> Result<Vec<FileId>, CodecError> {
        let core = &self.0;
        let _walk = lock(&core.walk_lock);
        let mut paths = Vec::new();
        let mut parents = HashSet::new();
        let mut seen = HashSet::new();
        for &id in sources {
            if !seen.insert(id) {
                continue;
            }
            let files = self.output_paths(id);
            let parent = files
                .first()
                .and_then(|p| p.parent())
                .ok_or_else(|| CodecError::Other("No saved result available".into()))?;
            if self.file(id).is_none_or(|f| f.replaced_original) {
                return Err(CodecError::Other("The result replaced its original".into()));
            }
            parents.insert(paths::path_key(parent));
            paths.extend(files);
        }
        // Check all the files first. A missing page mustn't leave a partial selection.
        let known = core.files_in_dirs(|key| parents.contains(key));
        let mut header = Vec::with_capacity(SNIFF_LEN);
        let mut inputs = Vec::with_capacity(paths.len());
        for path in &paths {
            let parent = path.parent().ok_or_else(|| CodecError::Other("Missing output directory".into()))?;
            let name = path.file_name().ok_or_else(|| CodecError::Other("Missing output name".into()))?;
            let size = fs::metadata(path).map_err(|e| read_error(path, &e))?.len();
            let key = paths::path_key(path);
            let existing = known.get(&key).copied();
            let codec = discovery::sniff_path(&core.engine.registry, path, &mut header)
                .map_err(|e| read_error(path, &e))?
                .and_then(|c| core.engine.registry.codec(c))
                .ok_or_else(|| CodecError::Unsupported(format!("Cannot edit {}", name.to_string_lossy())))?;
            inputs.push((parent, existing, key, name, size, codec.index, codec.group));
        }
        let mut ids = Vec::with_capacity(inputs.len());
        let mut cells = Vec::new();
        let full = |_| CodecError::Other("The file list is full".into());
        let mut store = write(&core.store);
        let first = store.table.len();
        for (parent, existing, key, name, size, codec, group) in inputs {
            if let Some(existing) = existing.filter(|&f| !store.table.has_flag(f, flags::REMOVED)) {
                ids.push(existing);
                continue;
            }
            let dir = store.table.intern_root_dir(parent).map_err(full)?;
            let flags = FileStatus::Queued as u16 | flags::EXPLICIT | flags::FROM_RESULT | flags::PAUSED;
            let file = store.add(NewFile { dir, name, size, group, codec, flags }).map_err(full)?;
            lock(&core.dedupe).explicit.insert(key);
            ids.push(file);
            cells.push(initial_cell(group, name, size, FileStatus::Queued).with_value(crate::cells::QUEUED_READY));
        }
        let count = store.table.len() - first;
        core.cells.extend(cells).map_err(|_| full(TableFull))?;
        drop(store);
        if count != 0 {
            core.emit(SessionEvent::FilesAdded { first: FileId(first), count });
        }
        Ok(ids)
    }
}

pub(super) fn output_directory(
    original: &Path,
    mode: OutputMode,
    folder: &str,
    from_result: bool,
) -> Result<PathBuf, CodecError> {
    let dir = original.parent().unwrap_or(Path::new("."));
    let folder = folder.trim();
    // An imported result already lives under the relative output folder.
    if mode == OutputMode::Overwrite || folder.is_empty() || (from_result && dir.ends_with(folder)) {
        return Ok(dir.to_path_buf());
    }
    let target = dir.join(folder);
    fs::create_dir_all(&target).map_err(|e| write_error(&target, &e))?;
    Ok(target)
}
