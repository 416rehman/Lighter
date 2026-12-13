//! The registry-based menu used by Windows 10 and by Windows 11's "Show more options" when the
//! sparse package is not registered. The verbs delegate to the same `IExplorerCommand` through
//! `ExplorerCommandHandler`, and `MultiSelectModel=Player` makes Explorer pass any number of
//! selected items to one invocation (the default model hides verbs past 15 items).
//!
//! Per user the verbs live in `HKCU\Software\Classes`; an all-users install writes the same
//! keys to `HKLM\Software\Classes`.

use std::path::{Path, PathBuf};

use windows::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER};

use super::error::{Context, ShellError};
use super::registry::{self, Key, root_name};
use super::system;

/// Shell item classes the verb is registered for: every file type and folders.
const ITEM_CLASSES: [&str; 2] = ["*", "Directory"];

/// One registration of the legacy menu.
#[derive(Clone, Copy, Debug)]
pub struct LegacyMenu<'a> {
    /// Verb key name under `shell\`, e.g. `Lighter`.
    pub verb: &'a str,
    /// Braced CLSID of the command handler.
    pub clsid: &'a str,
    /// Absolute path of `lighter_shell_ext.dll`.
    pub dll: &'a Path,
    /// Menu text.
    pub title: &'a str,
}

impl<'a> LegacyMenu<'a> {
    /// Lighter's own registration for the DLL at `dll`.
    pub fn lighter(dll: &'a Path) -> Self {
        LegacyMenu { verb: crate::LEGACY_VERB, clsid: crate::CLSID_BRACED, dll, title: crate::TITLE }
    }
}

fn verb_key(class: &str, verb: &str) -> String {
    format!(r"Software\Classes\{class}\shell\{verb}")
}

fn clsid_key(clsid: &str) -> String {
    format!(r"Software\Classes\CLSID\{clsid}")
}

/// Writes the COM class (`InprocServer32`, apartment-threaded) and the verbs under
/// `HKCU\Software\Classes`. Per-user, so no elevation. On failure nothing is left behind.
pub fn register_legacy_menu(menu: &LegacyMenu<'_>) -> Result<(), ShellError> {
    register_in(HKEY_CURRENT_USER, menu)
}

/// [`register_legacy_menu`] under `root` (`HKCU`, or `HKLM` for every account).
pub(crate) fn register_in(root: HKEY, menu: &LegacyMenu<'_>) -> Result<(), ShellError> {
    let written = write(root, menu);
    if written.is_err() {
        let _ = unregister_in(root, menu.verb, menu.clsid);
    }
    written
}

fn write(root: HKEY, menu: &LegacyMenu<'_>) -> Result<(), ShellError> {
    let hive = root_name(root);
    if !menu.dll.is_absolute() {
        return Err(ShellError::Unavailable(format!("the shell DLL path {} must be absolute", menu.dll.display())));
    }
    let dll = menu.dll.to_str().ok_or_else(|| {
        ShellError::Unavailable(format!("the shell DLL path {} is not valid Unicode", menu.dll.display()))
    })?;
    let class_path = clsid_key(menu.clsid);
    let class = Key::create(root, &class_path).context(|| format!(r"creating {hive}\{class_path}"))?;
    class.set_string(None, "Lighter Explorer command").context(|| format!(r"writing {hive}\{class_path}"))?;
    let server_path = format!(r"{class_path}\InprocServer32");
    let server = Key::create(root, &server_path).context(|| format!(r"creating {hive}\{server_path}"))?;
    server.set_string(None, dll).context(|| format!(r"writing {hive}\{server_path}"))?;
    server.set_string(Some("ThreadingModel"), "Apartment").context(|| format!(r"writing {hive}\{server_path}"))?;

    // Explorer shows the handler's GetTitle instead of MUIVerb (the classic-menu test checks
    // this). MUIVerb and the dark-ink Icon (classic menus are light by default) describe the
    // verb to anything that reads the registry without loading the handler.
    let icon = format!("{dll},-{}", crate::ICON_DARK_INK);
    for class in ITEM_CLASSES {
        let path = verb_key(class, menu.verb);
        let verb = Key::create(root, &path).context(|| format!(r"creating {hive}\{path}"))?;
        let values = [
            ("MUIVerb", menu.title),
            ("Icon", icon.as_str()),
            ("MultiSelectModel", "Player"),
            ("ExplorerCommandHandler", menu.clsid),
            // Never the double-click action, even for types without a default verb.
            ("NeverDefault", ""),
        ];
        for (name, value) in values {
            verb.set_string(Some(name), value).context(|| format!(r"writing {hive}\{path}\{name}"))?;
        }
    }
    Ok(())
}

/// Removes the per-user verbs and COM class. Returns whether anything was registered.
pub fn unregister_legacy_menu(verb: &str, clsid: &str) -> Result<bool, ShellError> {
    unregister_in(HKEY_CURRENT_USER, verb, clsid)
}

/// [`unregister_legacy_menu`] under `root`.
pub(crate) fn unregister_in(root: HKEY, verb: &str, clsid: &str) -> Result<bool, ShellError> {
    let hive = root_name(root);
    let mut removed = false;
    for class in ITEM_CLASSES {
        let path = verb_key(class, verb);
        removed |= registry::delete_tree(root, &path).context(|| format!(r"deleting {hive}\{path}"))?;
    }
    let path = clsid_key(clsid);
    removed |= registry::delete_tree(root, &path).context(|| format!(r"deleting {hive}\{path}"))?;
    Ok(removed)
}

/// What the registry currently holds for a legacy menu registration.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LegacyMenuStatus {
    /// `*\shell\<verb>` exists and delegates to the CLSID.
    pub files: bool,
    /// `Directory\shell\<verb>` exists and delegates to the CLSID.
    pub directories: bool,
    /// `InprocServer32` of the CLSID in the same hive.
    pub com_server: Option<PathBuf>,
}

impl LegacyMenuStatus {
    /// The per-user registration.
    pub fn read(verb: &str, clsid: &str) -> Self {
        Self::read_in(HKEY_CURRENT_USER, verb, clsid)
    }

    pub(crate) fn read_in(root: HKEY, verb: &str, clsid: &str) -> Self {
        let delegates = |class: &str| {
            Key::open(root, &verb_key(class, verb))
                .ok()
                .flatten()
                .and_then(|key| key.get_string(Some("ExplorerCommandHandler")))
                .is_some_and(|handler| handler.eq_ignore_ascii_case(clsid))
        };
        LegacyMenuStatus {
            files: delegates("*"),
            directories: delegates("Directory"),
            com_server: registry::read_string(root, &format!(r"{}\InprocServer32", clsid_key(clsid)), None)
                .map(PathBuf::from),
        }
    }

    /// Both verbs present and the class registered.
    pub fn is_complete(&self) -> bool {
        self.files && self.directories && self.com_server.is_some()
    }

    pub fn is_empty(&self) -> bool {
        !self.files && !self.directories && self.com_server.is_none()
    }
}

/// Registers Lighter's legacy menu under `root` and refreshes Explorer.
pub(crate) fn install(root: HKEY, dll: &Path) -> Result<(), ShellError> {
    register_in(root, &LegacyMenu::lighter(dll))?;
    system::notify_shell();
    Ok(())
}
