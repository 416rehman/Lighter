//! Moving files to the Windows Recycle Bin, never deleting them for good.
//!
//! The shell's `IFileOperation` decides for a whole operation whether its items can be recycled.
//! When one of them can't (a path longer than the Recycle Bin accepts, a file over the bin's
//! size limit, a drive without a Recycle Bin), the shell deletes every item of the operation
//! permanently instead, and with `FOF_NO_UI` it does so silently and reports success. A progress
//! sink sees that decision before each delete (`TSF_DELETE_RECYCLE_IF_POSSIBLE` missing from the
//! item's flags) and refuses the delete, which stops the operation with nothing deleted. The
//! items are then tried one at a time, so one file the bin can't take does not hold back the
//! others. The sink also reports where each recycled item landed, so a restore later finds the
//! exact item.

use std::cell::RefCell;
use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::Win32::UI::Shell::{
    COPYENGINE_E_RECYCLE_FORCE_NUKE, FOF_ALLOWUNDO, FOF_NO_UI, FOF_WANTNUKEWARNING, FileOperation, IFileOperation,
    IFileOperationProgressSink, IFileOperationProgressSink_Impl, IShellItem, SHCreateItemFromParsingName,
    SIGDN_FILESYSPATH, TSF_DELETE_RECYCLE_IF_POSSIBLE,
};
use windows::core::{ComObject, HRESULT, PCWSTR, Ref, implement};

use crate::paths;

/// Longest path, in UTF-16 units, that the Recycle Bin keeps (`MAX_PATH` less its terminator).
const MAX_RECYCLE_PATH: usize = 259;

/// What happened to one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Outcome {
    /// In the Recycle Bin; the item's own file (`…\$RECYCLE.BIN\<sid>\$R…`) when the shell said.
    Recycled(Option<PathBuf>),
    /// The shell would have deleted it for good; it was left where it is.
    Refused,
    /// The shell could not move it; the file is where it was.
    Failed(String),
}

/// Moves each path to the Recycle Bin: all in one shell operation when the bin takes them all,
/// otherwise one at a time. One outcome per path, in order.
pub(super) fn recycle(paths: &[&Path]) -> Vec<Outcome> {
    let outcomes = operation(paths);
    if paths.len() < 2 || !outcomes.contains(&Outcome::Refused) {
        return outcomes;
    }
    // The shell judges an operation as a whole and a refusal stops it: try each file that was
    // not recycled on its own.
    paths
        .iter()
        .zip(outcomes)
        .map(|(path, outcome)| match outcome {
            Outcome::Refused => operation(&[*path]).pop().unwrap_or(Outcome::Refused),
            other => other,
        })
        .collect()
}

/// Why the Recycle Bin did not take `path`, for messages.
pub(super) fn refusal_reason(path: &Path) -> String {
    let plain = paths::display_path(path);
    if plain.as_os_str().encode_wide().count() > MAX_RECYCLE_PATH {
        "its path is too long for the Recycle Bin, so it was left where it is".into()
    } else {
        "the Recycle Bin can't take it (it may be larger than the bin allows, or the drive has no Recycle Bin), \
         so it was left where it is"
            .into()
    }
}

/// One `IFileOperation` over `paths`, one outcome per path.
fn operation(paths: &[&Path]) -> Vec<Outcome> {
    com_init();
    let mut outcomes: Vec<Option<Outcome>> = vec![None; paths.len()];
    let mut keys = vec![Vec::new(); paths.len()];
    // SAFETY: COM calls on this thread's apartment; every pointer argument outlives its call.
    let op = match unsafe { CoCreateInstance::<_, IFileOperation>(&FileOperation, None, CLSCTX_ALL) }
        .and_then(|op| unsafe { op.SetOperationFlags(FOF_NO_UI | FOF_ALLOWUNDO | FOF_WANTNUKEWARNING) }.map(|()| op))
    {
        Ok(op) => op,
        Err(e) => return vec![Outcome::Failed(describe(e)); paths.len()],
    };
    for (i, path) in paths.iter().enumerate() {
        let queued = full_path(path).and_then(|full| {
            let name = parsing_name(&full);
            // The shell can accept a long parsing name without returning a
            // restorable bin item. Exclude it before submitting the batch.
            if name.len() > MAX_RECYCLE_PATH + 1 {
                return Err(refusal_reason(&full));
            }
            keys[i] = paths::path_key(&full);
            // SAFETY: `name` is a NUL-terminated wide string that outlives the call.
            unsafe { SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(name.as_ptr()), None) }
                .and_then(|item| unsafe { op.DeleteItem(&item, None) })
                .map_err(describe)
        });
        if let Err(message) = queued {
            outcomes[i] = Some(Outcome::Failed(message));
        }
    }
    if outcomes.iter().all(Option::is_some) {
        return outcomes.into_iter().flatten().collect();
    }
    let sink = ComObject::new(Sink { seen: RefCell::new(Vec::new()) });
    let sink_interface: IFileOperationProgressSink = sink.to_interface();
    // SAFETY: the sink stays alive until after `Unadvise`.
    let performed = unsafe {
        match op.Advise(&sink_interface) {
            Ok(cookie) => {
                // A refusal makes this fail; the sink says which item got what.
                let performed = op.PerformOperations();
                let _ = op.Unadvise(cookie);
                performed
            }
            Err(e) => Err(e),
        }
    };
    let seen = sink.seen.take();
    let stopped = seen.iter().any(|s| matches!(s.verdict, Verdict::Refused));
    for s in seen {
        let Some(i) = keys.iter().position(|k| *k == s.key) else { continue };
        if outcomes[i].is_none() {
            outcomes[i] = Some(match s.verdict {
                Verdict::Refused => Outcome::Refused,
                Verdict::Done(location) => Outcome::Recycled(location),
                Verdict::Failed(code) => Outcome::Failed(describe(windows::core::Error::from(code))),
            });
        }
    }
    paths
        .iter()
        .zip(outcomes)
        .map(|(path, outcome)| {
            outcome.unwrap_or_else(|| {
                if std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
                    // Gone without a word from the sink: every delete that is not a recycle
                    // was refused, so this one was recycled.
                    Outcome::Recycled(None)
                } else if stopped {
                    // The operation stopped at another item's refusal before reaching this one.
                    Outcome::Refused
                } else {
                    Outcome::Failed(match &performed {
                        Err(e) => describe(e.clone()),
                        Ok(()) => "Windows left it where it is".into(),
                    })
                }
            })
        })
        .collect()
}

/// The absolute path with the parent folder resolved (as the shell reports items), the file
/// itself left as is.
fn full_path(path: &Path) -> Result<PathBuf, String> {
    let name = path.file_name().ok_or_else(|| format!("{} is not a file", path.display()))?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let parent = parent.canonicalize().map_err(|e| e.to_string())?;
    Ok(parent.join(name))
}

fn com_init() {
    struct Apartment;
    thread_local! {
        static APARTMENT: Apartment = {
            // SAFETY: initializes COM for this thread; the `trash` crate joins the same
            // single-threaded apartment on this thread, so the modes agree.
            let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            Apartment
        };
    }
    APARTMENT.with(|_| {});
}

/// `C:\dir\file` from any form of the path (the shell does not parse `\\?\`).
fn parsing_name(path: &Path) -> Vec<u16> {
    paths::display_path(path).as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

fn describe(e: windows::core::Error) -> String {
    let message = e.message();
    if message.is_empty() { format!("Windows error {:#010x}", e.code().0 as u32) } else { message }
}

enum Verdict {
    Refused,
    Done(Option<PathBuf>),
    Failed(HRESULT),
}

struct Seen {
    key: Vec<u8>,
    verdict: Verdict,
}

/// Refuses permanent deletes and records what happened to each item.
#[implement(IFileOperationProgressSink)]
struct Sink {
    seen: RefCell<Vec<Seen>>,
}

fn file_system_path(item: Ref<'_, IShellItem>) -> Option<PathBuf> {
    let item = item.as_ref()?;
    // SAFETY: the shell allocates the name with the COM allocator; it is copied, then freed.
    unsafe {
        let name = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = PathBuf::from(OsString::from_wide(name.as_wide()));
        CoTaskMemFree(Some(name.0 as *const _));
        Some(path)
    }
}

#[allow(non_snake_case)] // COM's method names
impl IFileOperationProgressSink_Impl for Sink_Impl {
    fn StartOperations(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn FinishOperations(&self, _result: HRESULT) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreRenameItem(&self, _flags: u32, _item: Ref<'_, IShellItem>, _new_name: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostRenameItem(
        &self,
        _flags: u32,
        _item: Ref<'_, IShellItem>,
        _new_name: &PCWSTR,
        _result: HRESULT,
        _new_item: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreMoveItem(
        &self,
        _flags: u32,
        _item: Ref<'_, IShellItem>,
        _destination: Ref<'_, IShellItem>,
        _new_name: &PCWSTR,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostMoveItem(
        &self,
        _flags: u32,
        _item: Ref<'_, IShellItem>,
        _destination: Ref<'_, IShellItem>,
        _new_name: &PCWSTR,
        _result: HRESULT,
        _new_item: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreCopyItem(
        &self,
        _flags: u32,
        _item: Ref<'_, IShellItem>,
        _destination: Ref<'_, IShellItem>,
        _new_name: &PCWSTR,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostCopyItem(
        &self,
        _flags: u32,
        _item: Ref<'_, IShellItem>,
        _destination: Ref<'_, IShellItem>,
        _new_name: &PCWSTR,
        _result: HRESULT,
        _new_item: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreDeleteItem(&self, flags: u32, item: Ref<'_, IShellItem>) -> windows::core::Result<()> {
        if flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 != 0 {
            return Ok(());
        }
        let key = file_system_path(item).map(|p| paths::path_key(&p)).unwrap_or_default();
        self.seen.borrow_mut().push(Seen { key, verdict: Verdict::Refused });
        Err(COPYENGINE_E_RECYCLE_FORCE_NUKE.into())
    }
    fn PostDeleteItem(
        &self,
        _flags: u32,
        item: Ref<'_, IShellItem>,
        result: HRESULT,
        new_item: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        let key = file_system_path(item).map(|p| paths::path_key(&p)).unwrap_or_default();
        let mut seen = self.seen.borrow_mut();
        if seen.iter().any(|s| s.key == key && matches!(s.verdict, Verdict::Refused)) {
            return Ok(());
        }
        let verdict = if result.is_ok() { Verdict::Done(file_system_path(new_item)) } else { Verdict::Failed(result) };
        seen.push(Seen { key, verdict });
        Ok(())
    }
    fn PreNewItem(
        &self,
        _flags: u32,
        _destination: Ref<'_, IShellItem>,
        _new_name: &PCWSTR,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostNewItem(
        &self,
        _flags: u32,
        _destination: Ref<'_, IShellItem>,
        _new_name: &PCWSTR,
        _template_name: &PCWSTR,
        _attributes: u32,
        _result: HRESULT,
        _new_item: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn UpdateProgress(&self, _total: u32, _so_far: u32) -> windows::core::Result<()> {
        Ok(())
    }
    fn ResetTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn PauseTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn ResumeTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
}
