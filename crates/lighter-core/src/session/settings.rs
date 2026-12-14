//! Explicit editing for the desktop. A draft contains just the sparse overrides.
//! Workers continue to resolve against the committed cascade until Apply.

use super::*;

pub struct SettingsDraft {
    session: Session,
    saved: Arc<Cascade>,
    edited: Arc<Cascade>,
}

/// An immutable snapshot for the engine thread. New edits cannot race an earlier Apply.
pub struct SettingsUpdate {
    session: Session,
    settings: Arc<Cascade>,
}

impl Session {
    /// Start an explicit editing session. Use one draft for all compartments in a window.
    pub fn settings_draft(&self) -> SettingsDraft {
        let saved = Arc::new(read(&self.0.cascade).clone());
        SettingsDraft { session: self.clone(), edited: Arc::clone(&saved), saved }
    }
}

impl SettingsDraft {
    pub fn settings(&self) -> &Cascade {
        &self.edited
    }

    pub fn has_changes(&self) -> bool {
        !Arc::ptr_eq(&self.saved, &self.edited) && !self.saved.same_overrides(&self.edited)
    }

    /// True when the pending edit for `key` at `view` differs from the saved cascade.
    pub fn is_key_changed(&self, view: View, key: &str) -> bool {
        self.saved.lookup(view, key) != self.edited.lookup(view, key)
    }

    pub fn set(&mut self, target: Target, key: &str, value: ParamValue) -> Result<(), CascadeError> {
        let view = match target {
            Target::File { file, group, codec } => View::File { file, group, codec },
            Target::Session(scope) => View::Session(scope),
        };
        let draft = Arc::make_mut(&mut self.edited);
        if draft.lookup(view, key).is_some_and(|row| row.value == value) {
            return Ok(());
        }
        draft.set(target, key, value)?;
        // Scrubbing back to an inherited value must not pin it to this file or group.
        if matches!(target, Target::Session(Scope::All)) {
            // All fans out to the groups. Clear only the pins created by this gesture,
            // leaving the independent codec overrides alone.
            if self.saved.lookup(view, key).is_some_and(|r| r.value == value && !r.explicit)
                && (0..draft.index().group_count()).all(|i| {
                    self.saved
                        .lookup(View::Session(Scope::Group(i as u8)), key)
                        .is_none_or(|r| !r.explicit && r.value == value)
                })
            {
                for i in 0..draft.index().group_count() {
                    draft.reset_key(Target::Session(Scope::Group(i as u8)), key);
                }
            }
        } else if !self.saved.lookup(view, key).is_some_and(|r| r.explicit) {
            draft.reset_key(target, key);
            if !draft.lookup(view, key).is_some_and(|r| r.value == value) {
                draft.set(target, key, value)?;
            }
        }
        Ok(())
    }

    pub fn reset(&mut self, target: Target) {
        Arc::make_mut(&mut self.edited).reset(target);
    }

    pub fn discard(&mut self) {
        self.edited = Arc::clone(&self.saved);
    }

    /// Preserve unapplied edits when the underlying Global Defaults change.
    pub fn refresh_defaults(&mut self) {
        let live = read(&self.session.0.cascade);
        Arc::make_mut(&mut self.saved).inherit_globals(&live);
        Arc::make_mut(&mut self.edited).inherit_globals(&live);
    }

    /// File IDs are stable even when the UI renumbers the remaining files.
    pub fn forget(&mut self, file: FileId) {
        Arc::make_mut(&mut self.saved).forget_file(file);
        Arc::make_mut(&mut self.edited).forget_file(file);
    }

    /// Existing files whose effective settings differ. Count codec totals and the
    /// sparse per-file exceptions, never the whole batch while the user scrubs.
    pub fn affected(&self) -> u64 {
        if !self.has_changes() {
            return 0;
        }
        let store = read(&self.session.0.store);
        let changes = Changes::between(&self.saved, &self.edited, &store.table);
        let mut count: u64 =
            store.codecs.iter().zip(&changes.codecs).filter(|(_, changed)| **changed).map(|(c, _)| c.files).sum();
        for (&id, &changed) in &changes.files {
            if let Some(c) = store.table.codec(id) {
                count -= u64::from(changes.codecs[c as usize]);
                count += u64::from(changed);
            }
        }
        count
    }

    /// Freeze one click's edits for the serial engine queue.
    pub fn take_update(&mut self) -> Option<SettingsUpdate> {
        if !self.has_changes() {
            return None;
        }
        self.saved = Arc::clone(&self.edited);
        Some(SettingsUpdate { session: self.session.clone(), settings: Arc::clone(&self.saved) })
    }
}

struct Changes {
    codecs: Vec<bool>,
    files: HashMap<FileId, bool>,
}

impl Changes {
    fn between(before: &Cascade, after: &Cascade, table: &FileTable) -> Self {
        let changed = |id, group, codec| before.resolve(id, group, codec) != after.resolve(id, group, codec);
        let codecs = (0..before.index().codec_count())
            .map(|i| {
                let c = i as u16;
                let group = before.index().codec_group(c).unwrap_or(NO_GROUP);
                // No real file can have this ID. This tests the shared codec configuration.
                changed(FileId(u32::MAX), group, Some(c))
            })
            .collect();
        let mut files = HashMap::new();
        for id in before.overridden_files().chain(after.overridden_files()) {
            if id.0 < table.len() && !table.has_flag(id, flags::REMOVED) {
                files.entry(id).or_insert_with(|| changed(id, table.group(id), table.codec(id)));
            }
        }
        Self { codecs, files }
    }
}

impl SettingsUpdate {
    /// Commit all scopes together, then run each affected file at most once.
    /// Queued files pick up the new settings when they start.
    pub fn apply(self) -> usize {
        let core = &self.session.0;
        let mut next = Arc::unwrap_or_clone(self.settings);
        {
            let mut live = write(&core.cascade);
            next.inherit_globals(&live);
            let mut store = write(&core.store);
            let t = &mut store.table;
            let changes = Changes::between(&live, &next, t);
            for &id in changes.files.keys() {
                let pip = next.has_file_overrides(id);
                t.set_flag(id, flags::FILE_OVERRIDE, pip);
                core.cells.update(id.0, |c| c.with_pip(pip));
            }
            for i in 0..t.len() {
                let id = FileId(i);
                if t.has_flag(id, flags::REMOVED)
                    || !matches!(
                        t.status(id),
                        FileStatus::Active
                            | FileStatus::Done
                            | FileStatus::Optimal
                            | FileStatus::Failed
                            | FileStatus::Cancelled
                    )
                {
                    continue;
                }
                let Some(codec) = t.codec(id) else { continue };
                if *changes.files.get(&id).unwrap_or(&changes.codecs[codec as usize]) {
                    core.set_dirty(t, id, true);
                }
            }
            *live = next;
        }
        self.session.apply()
    }
}
