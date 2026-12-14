//! The COM objects Explorer talks to: the class factory, the `Make Lighter` command (top level or
//! one of the submenu entries) and the submenu enumerator.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};

use lighter_ipc::Endpoint;
use windows::Win32::Foundation::{
    CLASS_E_NOAGGREGATION, E_FAIL, E_INVALIDARG, E_NOTIMPL, E_POINTER, E_UNEXPECTED, S_FALSE, S_OK,
};
use windows::Win32::System::Com::{IBindCtx, IClassFactory, IClassFactory_Impl};
use windows::Win32::System::Ole::{IObjectWithSite, IObjectWithSite_Impl};
use windows::Win32::UI::Shell::{
    ECF_DEFAULT, ECF_HASSUBCOMMANDS, ECS_ENABLED, ECS_HIDDEN, IEnumExplorerCommand, IEnumExplorerCommand_Impl,
    IExplorerCommand, IExplorerCommand_Impl, IShellItemArray,
};
use windows_core::{BOOL, GUID, HRESULT, IUnknown, Interface, PWSTR, Ref, implement};

use super::module::{self, Live};
use super::wide::{co_task_string, wide};
use super::{dispatch, selection, settings_file, system};
use crate::SelectionGroup;
use crate::settings::{ShellAction, ShellMode};

pub(crate) const CLSID: GUID = GUID::from_u128(0x6B9B7B00_4C19_4E5A_9F1D_1A9E0F4C1A11);
pub(crate) const TEST_CLSID: GUID = GUID::from_u128(0x6B9B7B00_4C19_4E5A_9F1D_1A9E0F4C1AFE);

/// Which installation an object serves; see [`crate::TEST_CLSID_BRACED`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Profile {
    Installed,
    Test,
}

impl Profile {
    pub(crate) fn for_clsid(clsid: &GUID) -> Option<Profile> {
        match *clsid {
            CLSID => Some(Profile::Installed),
            TEST_CLSID => Some(Profile::Test),
            _ => None,
        }
    }

    /// `\\.\pipe\lighter-ipc-{user_sid}`, or its `shelltest` twin.
    pub(crate) fn endpoint(self) -> Option<Endpoint> {
        let user = Endpoint::for_current_user().ok()?;
        match self {
            Profile::Installed => Some(user),
            Profile::Test => {
                let sid = user.as_os_str().to_str()?.strip_prefix(r"\\.\pipe\lighter-ipc-")?;
                Endpoint::named_pipe(format!(r"\\.\pipe\lighter-ipc-shelltest-{sid}")).ok()
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// The registered command: `Make Lighter`, or the `Lighter` submenu parent.
    Root,
    /// A fixed-mode submenu entry.
    Entry(ShellMode),
}

const ENTRIES: [ShellMode; 3] = [ShellMode::Instant, ShellMode::Aggressive, ShellMode::Slab];

impl Kind {
    fn title(self, submenu: bool) -> &'static str {
        match self {
            Kind::Root if submenu => "Lighter",
            Kind::Root | Kind::Entry(ShellMode::Instant) => crate::TITLE,
            Kind::Entry(ShellMode::Aggressive) => "Make Lighter (Aggressive)",
            Kind::Entry(ShellMode::Slab) => "Open in Lighter\u{2026}",
        }
    }

    /// Stable identity per command, reported through `GetCanonicalName`.
    fn canonical_name(self) -> GUID {
        match self {
            Kind::Root => CLSID,
            Kind::Entry(ShellMode::Instant) => GUID::from_u128(0x6B9B7B01_4C19_4E5A_9F1D_1A9E0F4C1A11),
            Kind::Entry(ShellMode::Aggressive) => GUID::from_u128(0x6B9B7B02_4C19_4E5A_9F1D_1A9E0F4C1A11),
            Kind::Entry(ShellMode::Slab) => GUID::from_u128(0x6B9B7B03_4C19_4E5A_9F1D_1A9E0F4C1A11),
        }
    }
}

/// Runs a COM method body, turning a panic into `E_UNEXPECTED`: unwinding into Explorer would
/// abort the process and take the desktop with it.
fn guard<T>(body: impl FnOnce() -> windows_core::Result<T>) -> windows_core::Result<T> {
    catch_unwind(AssertUnwindSafe(body)).unwrap_or_else(|_| Err(E_UNEXPECTED.into()))
}

#[implement(IExplorerCommand, IObjectWithSite)]
pub(crate) struct Command {
    kind: Kind,
    profile: Profile,
    site: RefCell<Option<IUnknown>>,
    _live: Live,
}

impl Command {
    fn create(kind: Kind, profile: Profile) -> Self {
        Command { kind, profile, site: RefCell::new(None), _live: Live::new() }
    }

    fn submenu(&self) -> bool {
        self.kind == Kind::Root && settings_file::load(self.profile).submenu
    }
}

impl IExplorerCommand_Impl for Command_Impl {
    fn GetTitle(&self, items: Ref<IShellItemArray>) -> windows_core::Result<PWSTR> {
        guard(|| {
            let settings = settings_file::load(self.profile);
            let submenu = self.kind == Kind::Root && settings.submenu;
            let title = if self.kind == Kind::Root && !submenu {
                if selection::text_menu(items.as_ref()) {
                    Kind::Entry(ShellMode::Slab).title(false)
                } else {
                    let group = selection::selection_group(items.as_ref());
                    let action = settings.action_for(group);
                    if action == ShellAction::Default {
                        self.kind.title(false)
                    } else {
                        action.menu_title(group == Some(SelectionGroup::Audio))
                    }
                }
            } else if self.kind == Kind::Entry(ShellMode::Instant) {
                let group = selection::selection_group(items.as_ref());
                let action = settings.action_for(group);
                if matches!(action, ShellAction::Default | ShellAction::Aggressive | ShellAction::Open) {
                    self.kind.title(true)
                } else {
                    action.menu_title(group == Some(SelectionGroup::Audio))
                }
            } else {
                self.kind.title(submenu)
            };
            co_task_string(&wide(title))
        })
    }

    fn GetIcon(&self, _items: Ref<IShellItemArray>) -> windows_core::Result<PWSTR> {
        guard(|| {
            // Entries of the submenu stay text-only; the parent carries the mark.
            if self.kind != Kind::Root {
                return Err(E_NOTIMPL.into());
            }
            let dll = module::path_wide().ok_or_else(|| windows_core::Error::from(E_FAIL))?;
            let mut location = dll.to_vec();
            location.extend(format!(",-{}", system::menu_icon_resource()).encode_utf16());
            location.push(0);
            co_task_string(&location)
        })
    }

    fn GetToolTip(&self, _items: Ref<IShellItemArray>) -> windows_core::Result<PWSTR> {
        Err(E_NOTIMPL.into())
    }

    fn GetCanonicalName(&self) -> windows_core::Result<GUID> {
        Ok(self.kind.canonical_name())
    }

    fn GetState(&self, items: Ref<IShellItemArray>, ok_to_be_slow: BOOL) -> windows_core::Result<u32> {
        guard(|| {
            let compression = matches!(self.kind, Kind::Entry(ShellMode::Instant | ShellMode::Aggressive));
            let visible = !(compression && selection::text_menu(items.as_ref()))
                && selection::applies_to(items.as_ref(), ok_to_be_slow.as_bool())?;
            let state = if visible { ECS_ENABLED } else { ECS_HIDDEN };
            Ok(state.0 as u32)
        })
    }

    fn Invoke(&self, items: Ref<IShellItemArray>, _bind: Ref<IBindCtx>) -> windows_core::Result<()> {
        guard(|| {
            let Some(items) = items.as_ref() else { return Ok(()) };
            let (paths, text_only, group) = selection::collect(items)?;
            if paths.is_empty() {
                return Ok(());
            }
            let (mode, action) = if text_only {
                (ShellMode::Slab, None)
            } else {
                match self.kind {
                    Kind::Root => settings_file::load(self.profile).resolve_action(group),
                    Kind::Entry(ShellMode::Instant) => {
                        let action = settings_file::load(self.profile).action_for(group);
                        if matches!(action, ShellAction::Default | ShellAction::Aggressive | ShellAction::Open) {
                            (ShellMode::Instant, None)
                        } else {
                            (ShellMode::Instant, Some(action.as_str()))
                        }
                    }
                    Kind::Entry(mode) => (mode, None),
                }
            };
            dispatch::send(self.profile, mode, action, paths)
        })
    }

    fn GetFlags(&self) -> windows_core::Result<u32> {
        guard(|| Ok(if self.submenu() { ECF_HASSUBCOMMANDS.0 as u32 } else { ECF_DEFAULT.0 as u32 }))
    }

    fn EnumSubCommands(&self) -> windows_core::Result<IEnumExplorerCommand> {
        guard(|| {
            if !self.submenu() {
                return Err(E_NOTIMPL.into());
            }
            Ok(Entries::create(self.profile, 0).into())
        })
    }
}

impl IObjectWithSite_Impl for Command_Impl {
    fn SetSite(&self, site: Ref<IUnknown>) -> windows_core::Result<()> {
        *self.site.borrow_mut() = site.cloned();
        Ok(())
    }

    fn GetSite(&self, iid: *const GUID, out: *mut *mut c_void) -> windows_core::Result<()> {
        if out.is_null() || iid.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: `out` is a non-null out pointer supplied by the caller.
        unsafe { *out = std::ptr::null_mut() };
        match self.site.borrow().as_ref() {
            // SAFETY: `iid` and `out` are valid per the checks above.
            Some(site) => unsafe { site.query(iid, out) }.ok(),
            None => Err(E_FAIL.into()),
        }
    }
}

/// `IEnumExplorerCommand` over the three submenu entries.
#[implement(IEnumExplorerCommand)]
struct Entries {
    profile: Profile,
    position: Cell<usize>,
    _live: Live,
}

impl Entries {
    fn create(profile: Profile, position: usize) -> Self {
        Entries { profile, position: Cell::new(position), _live: Live::new() }
    }
}

impl IEnumExplorerCommand_Impl for Entries_Impl {
    fn Next(&self, count: u32, commands: *mut Option<IExplorerCommand>, fetched: *mut u32) -> HRESULT {
        if commands.is_null() || (fetched.is_null() && count != 1) {
            return if commands.is_null() { E_POINTER } else { E_INVALIDARG };
        }
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let mut produced = 0u32;
            while produced < count && self.position.get() < ENTRIES.len() {
                let command: IExplorerCommand =
                    Command::create(Kind::Entry(ENTRIES[self.position.get()]), self.profile).into();
                // SAFETY: the caller provides room for `count` elements; slots are uninitialized,
                // so they are written without dropping previous contents.
                unsafe { commands.add(produced as usize).write(Some(command)) };
                produced += 1;
                self.position.set(self.position.get() + 1);
            }
            produced
        }));
        let Ok(produced) = outcome else { return E_UNEXPECTED };
        if !fetched.is_null() {
            // SAFETY: non-null out pointer from the caller.
            unsafe { *fetched = produced };
        }
        if produced == count { S_OK } else { S_FALSE }
    }

    fn Skip(&self, count: u32) -> windows_core::Result<()> {
        let target = self.position.get().saturating_add(count as usize);
        self.position.set(target.min(ENTRIES.len()));
        if target <= ENTRIES.len() { Ok(()) } else { Err(S_FALSE.into()) }
    }

    fn Reset(&self) -> windows_core::Result<()> {
        self.position.set(0);
        Ok(())
    }

    fn Clone(&self) -> windows_core::Result<IEnumExplorerCommand> {
        Ok(Entries::create(self.profile, self.position.get()).into())
    }
}

#[implement(IClassFactory)]
pub(crate) struct Factory {
    profile: Profile,
    _live: Live,
}

impl Factory {
    pub(crate) fn create(profile: Profile) -> Self {
        Factory { profile, _live: Live::new() }
    }
}

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> windows_core::Result<()> {
        if out.is_null() || iid.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: `out` is a non-null out pointer supplied by the caller.
        unsafe { *out = std::ptr::null_mut() };
        if !outer.is_null() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        guard(|| {
            let command: IUnknown = Command::create(Kind::Root, self.profile).into();
            // SAFETY: `iid` and `out` are valid per the checks above.
            unsafe { command.query(iid, out) }.ok()
        })
    }

    fn LockServer(&self, lock: BOOL) -> windows_core::Result<()> {
        module::lock_server(lock.as_bool());
        Ok(())
    }
}

/// Class object for `clsid`, if this DLL serves it.
pub(crate) fn class_object(clsid: &GUID) -> Option<IClassFactory> {
    Profile::for_clsid(clsid).map(|profile| Factory::create(profile).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles() {
        assert_eq!(Kind::Root.title(false), "Make Lighter");
        assert_eq!(Kind::Root.title(true), "Lighter");
        let titles: Vec<&str> = ENTRIES.iter().map(|m| Kind::Entry(*m).title(true)).collect();
        assert_eq!(titles, ["Make Lighter", "Make Lighter (Aggressive)", "Open in Lighter\u{2026}"]);
    }

    #[test]
    fn clsid_constants_agree() {
        assert_eq!(format!("{{{:?}}}", CLSID), crate::CLSID_BRACED);
        assert_eq!(format!("{{{:?}}}", TEST_CLSID), crate::TEST_CLSID_BRACED);
        assert_eq!(format!("{:?}", CLSID), crate::CLSID);
        assert_eq!(Profile::for_clsid(&CLSID), Some(Profile::Installed));
        assert_eq!(Profile::for_clsid(&GUID::zeroed()), None);
    }

    #[test]
    fn canonical_names_are_distinct() {
        let mut names: Vec<GUID> =
            std::iter::once(Kind::Root).chain(ENTRIES.map(Kind::Entry)).map(Kind::canonical_name).collect();
        names.sort_by_key(|g| g.to_u128());
        names.dedup();
        assert_eq!(names.len(), 4);
    }
}
