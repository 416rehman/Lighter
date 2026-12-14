//! Windows: the Explorer command (sparse package on Windows 11, classic registry verbs
//! otherwise, both from `lighter_shell_ext`), plus what the batch notification needs: the
//! `lighter:` link scheme for its buttons and the `Lighter.Lighter` AppUserModelID it is shown
//! under (registry entry, and a Start Menu shortcut carrying the ID when the installer did not
//! create one).
//!
//! Per user everything goes to HKCU and needs no administrator rights. `--all-users` (the
//! per-machine MSI, as SYSTEM or an elevated administrator) registers for every account: the
//! package is provisioned, and the verbs, links and notification identity go to HKLM. A
//! per-user `shell install` run from that all-users installation only registers the provisioned
//! package for the current account.

use std::fs;
use std::path::{Path, PathBuf};

use lighter_shell_ext::{InstallOptions, MenuSurface, Scope, UninstallOptions};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, PROPERTYKEY, WIN32_ERROR};
use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    IPersistFile, STGM_READ,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ,
    RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegDeleteKeyW, RegDeleteTreeW, RegGetValueW,
    RegSetValueExW,
};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::{
    FOLDERID_Programs, IShellLinkW, KF_FLAG_DEFAULT, SHGetKnownFolderPath, SHStrDupW, ShellLink,
};
use windows_core::{HSTRING, Interface, PCWSTR};

use super::{ShellOptions, exe_path};

const SCHEME_KEY: &str = r"Software\Classes\lighter";
const AUMID: &str = "Lighter.Lighter";
const AUMID_KEY: &str = r"Software\Classes\AppUserModelId\Lighter.Lighter";
/// The `lighter:` link scheme and notification identity as Explorer and the notification
/// platform see them: HKCU over HKLM.
const MERGED_SCHEME_COMMAND: &str = r"lighter\shell\open\command";
const MERGED_AUMID_KEY: &str = r"AppUserModelId\Lighter.Lighter";
/// Where `shell install` notes the shortcut it created, so uninstall never removes the
/// installer's own.
const STATE_KEY: &str = r"Software\Lighter\Shell";
const SHORTCUT_VALUE: &str = "CreatedShortcut";
const SHORTCUT_NAME: &str = "Lighter.lnk";
const ICON_FILE: &str = "lighter.ico";
/// The all-users notification icon: a logo the installer ships in `Assets\`.
const MACHINE_ICON: &str = r"Assets\Square44x44Logo.png";
const DISPLAY_NAME: &str = "Lighter";
const ICON: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lighter.ico"));

fn wide(s: &str) -> HSTRING {
    HSTRING::from(s)
}

fn hive(root: HKEY) -> &'static str {
    if root == HKEY_LOCAL_MACHINE { "HKLM" } else { "HKCU" }
}

fn check(rc: WIN32_ERROR, what: &str) -> Result<(), String> {
    if rc == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(format!("{what}: {}", windows_core::Error::from(rc.to_hresult()).message()))
    }
}

/// Writes a string value (`None` = the key's default value), creating the key.
fn set_string(root: HKEY, subkey: &str, name: Option<&str>, value: &str) -> Result<(), String> {
    let mut key = HKEY::default();
    let hive = hive(root);
    // SAFETY: valid out-pointer; the key is closed below. The data is the UTF-16 bytes of the
    // value including its terminator, as REG_SZ requires.
    unsafe {
        check(
            RegCreateKeyExW(
                root,
                &wide(subkey),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut key,
                None,
            ),
            &format!(r"cannot create {hive}\{subkey}"),
        )?;
        let data: Vec<u8> = value.encode_utf16().chain(std::iter::once(0)).flat_map(u16::to_le_bytes).collect();
        let name = name.map(wide);
        let rc = RegSetValueExW(
            key,
            name.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr())),
            None,
            REG_SZ,
            Some(&data),
        );
        let _ = RegCloseKey(key);
        check(rc, &format!(r"cannot write {hive}\{subkey}"))
    }
}

fn read_string(root: HKEY, subkey: &str, name: Option<&str>) -> Option<String> {
    let name = name.map(wide);
    let name_ptr = name.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr()));
    let mut len = 0u32;
    // SAFETY: a size query, then a read into a buffer of that size.
    unsafe {
        if RegGetValueW(root, &wide(subkey), name_ptr, RRF_RT_REG_SZ, None, None, Some(&mut len)) != ERROR_SUCCESS {
            return None;
        }
        let mut buf = vec![0u16; (len as usize).div_ceil(2)];
        if RegGetValueW(
            root,
            &wide(subkey),
            name_ptr,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut len),
        ) != ERROR_SUCCESS
        {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..end]))
    }
}

/// Deletes a key and everything below it. True if it existed.
fn delete_tree(root: HKEY, subkey: &str) -> Result<bool, String> {
    // SAFETY: plain registry call on a constant root.
    let rc = unsafe { RegDeleteTreeW(root, &wide(subkey)) };
    match rc {
        ERROR_SUCCESS => {
            // RegDeleteTreeW empties the key; remove the key itself too.
            // SAFETY: as above.
            let _ = unsafe { RegDeleteKeyW(root, &wide(subkey)) };
            Ok(true)
        }
        ERROR_FILE_NOT_FOUND => Ok(false),
        rc => check(rc, &format!(r"cannot remove {}\{subkey}", hive(root))).map(|()| false),
    }
}

fn scheme_command(exe: &Path) -> String {
    format!("\"{}\" --uri \"%1\"", exe.display())
}

/// Recognize both the GUI handler and the console handler written by older installs.
fn is_our_scheme_command(command: &str) -> bool {
    let Some(rest) = command.strip_prefix('"') else { return false };
    let Some((exe, args)) = rest.split_once('"') else { return false };
    Path::new(exe)
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("lighter-app.exe") || n.eq_ignore_ascii_case("lighter.exe"))
        && args == r#" --uri "%1""#
}

fn register_scheme(root: HKEY, exe: &Path) -> Result<(), String> {
    let app = exe.with_file_name("lighter-app.exe");
    // An installation without the desktop component can still handle notification links.
    let handler = if app.is_file() { &app } else { exe };
    set_string(root, SCHEME_KEY, None, "URL:Lighter")?;
    set_string(root, SCHEME_KEY, Some("URL Protocol"), "")?;
    set_string(root, &format!(r"{SCHEME_KEY}\DefaultIcon"), None, &format!("\"{}\",0", exe.display()))?;
    set_string(root, &format!(r"{SCHEME_KEY}\shell\open\command"), None, &scheme_command(handler))
}

/// Removes the `lighter:` scheme under `root` when it is Lighter's; another program's is left.
fn remove_scheme(root: HKEY) -> Result<bool, String> {
    match read_string(root, &format!(r"{SCHEME_KEY}\shell\open\command"), None) {
        Some(command) if is_our_scheme_command(&command) => delete_tree(root, SCHEME_KEY),
        Some(_) => Ok(false),
        // A half-written key from an interrupted install.
        None if read_string(root, SCHEME_KEY, None).as_deref() == Some("URL:Lighter") => delete_tree(root, SCHEME_KEY),
        None => Ok(false),
    }
}

/// The icon file notifications show for unpackaged Lighter, in Lighter's data folder.
fn icon_path() -> Result<PathBuf, String> {
    let paths = lighter_core::paths::Paths::system().map_err(|e| e.to_string())?;
    Ok(paths.data_dir.join(ICON_FILE))
}

fn register_aumid(root: HKEY, dir: &Path) -> Result<(), String> {
    let icon = if root == HKEY_LOCAL_MACHINE {
        Some(dir.join(MACHINE_ICON)).filter(|p| p.is_file())
    } else {
        let icon = icon_path()?;
        if let Some(dir) = icon.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        fs::write(&icon, ICON).map_err(|e| format!("cannot write {}: {e}", icon.display()))?;
        Some(icon)
    };
    set_string(root, AUMID_KEY, Some("DisplayName"), DISPLAY_NAME)?;
    match icon {
        Some(icon) => set_string(root, AUMID_KEY, Some("IconUri"), &icon.display().to_string()),
        None => Ok(()),
    }
}

/// Removes the notification identity under `root` when it is Lighter's.
fn remove_aumid(root: HKEY) -> Result<bool, String> {
    match read_string(root, AUMID_KEY, Some("DisplayName")) {
        Some(name) if name == DISPLAY_NAME => delete_tree(root, AUMID_KEY),
        Some(_) => Ok(false),
        None => delete_tree(root, AUMID_KEY),
    }
}

/// RAII for COM on the calling thread.
struct Com(bool);

impl Com {
    fn init() -> Com {
        // SAFETY: balanced in Drop when it succeeded.
        Com(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok())
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: matches the successful CoInitializeEx.
            unsafe { CoUninitialize() };
        }
    }
}

fn programs_dir() -> Result<PathBuf, String> {
    // SAFETY: the returned buffer is freed with CoTaskMemFree after copying.
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_Programs, KF_FLAG_DEFAULT, None)
            .map_err(|e| format!("cannot find the Start Menu: {}", e.message()))?;
        let path = PathBuf::from(p.to_string().unwrap_or_default());
        CoTaskMemFree(Some(p.0 as *const _));
        Ok(path)
    }
}

/// A shortcut's target and AppUserModelID.
fn read_shortcut(lnk: &Path) -> Option<(PathBuf, Option<String>)> {
    let _com = Com::init();
    // SAFETY: COM objects are used on this thread only; the PROPVARIANT is cleared after use.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let file: IPersistFile = link.cast().ok()?;
        file.Load(&HSTRING::from(lnk.as_os_str()), STGM_READ).ok()?;
        let mut buf = vec![0u16; 1024];
        link.GetPath(&mut buf, std::ptr::null_mut(), 0).ok()?;
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let target = PathBuf::from(String::from_utf16_lossy(&buf[..end]));
        let store: IPropertyStore = link.cast().ok()?;
        let mut value = store.GetValue(&PKEY_AppUserModel_ID as *const PROPERTYKEY).ok()?;
        let inner = &value.Anonymous.Anonymous;
        let aumid = (inner.vt == VT_LPWSTR && !inner.Anonymous.pwszVal.is_null())
            .then(|| inner.Anonymous.pwszVal.to_string().unwrap_or_default());
        let _ = PropVariantClear(&mut value);
        Some((target, aumid))
    }
}

fn create_shortcut(lnk: &Path, target: &Path) -> Result<(), String> {
    let _com = Com::init();
    let err = |e: windows_core::Error| format!("cannot create {}: {}", lnk.display(), e.message());
    // SAFETY: COM objects are used on this thread only; the PROPVARIANT owns a CoTaskMem string
    // that PropVariantClear frees.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(err)?;
        link.SetPath(&HSTRING::from(target.as_os_str())).map_err(err)?;
        if let Some(dir) = target.parent() {
            link.SetWorkingDirectory(&HSTRING::from(dir.as_os_str())).map_err(err)?;
        }
        link.SetDescription(&wide("Make files lighter")).map_err(err)?;
        let store: IPropertyStore = link.cast().map_err(err)?;
        let mut value = PROPVARIANT::default();
        let text = SHStrDupW(&wide(AUMID)).map_err(err)?;
        (*value.Anonymous.Anonymous).vt = VT_LPWSTR;
        (*value.Anonymous.Anonymous).Anonymous.pwszVal = text;
        let set = store.SetValue(&PKEY_AppUserModel_ID as *const PROPERTYKEY, &value).and_then(|()| store.Commit());
        let _ = PropVariantClear(&mut value);
        set.map_err(err)?;
        let file: IPersistFile = link.cast().map_err(err)?;
        file.Save(&HSTRING::from(lnk.as_os_str()), true).map_err(err)
    }
}

/// Makes sure a Start Menu shortcut carries the AUMID. The installer's shortcut is kept; one
/// is created (and remembered for uninstall) only when there is none.
fn ensure_shortcut(dir: &Path) -> Result<Option<String>, String> {
    let lnk = programs_dir()?.join(SHORTCUT_NAME);
    if lnk.exists() {
        return Ok(match read_shortcut(&lnk) {
            Some((_, Some(id))) if id == AUMID => None,
            _ => Some(format!(
                "{} exists without Lighter's notification identity; notifications use the registry entry",
                lnk.display()
            )),
        });
    }
    let app = dir.join("lighter-app.exe");
    if !app.is_file() {
        return Ok(None);
    }
    create_shortcut(&lnk, &app)?;
    set_string(HKEY_CURRENT_USER, STATE_KEY, Some(SHORTCUT_VALUE), &lnk.display().to_string())?;
    Ok(None)
}

/// Removes the shortcut `shell install` created (never the installer's) and its record; the
/// state key itself goes once nothing else is recorded in it.
fn remove_created_shortcut() -> Result<bool, String> {
    let Some(lnk) = read_string(HKEY_CURRENT_USER, STATE_KEY, Some(SHORTCUT_VALUE)) else { return Ok(false) };
    let lnk = PathBuf::from(lnk);
    let removed = match fs::remove_file(&lnk) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(format!("cannot remove {}: {e}", lnk.display())),
    };
    // SAFETY: plain registry calls on constant names. RegDeleteKeyW only removes a key without
    // subkeys; one that still holds values from lighter_shell_ext was emptied by its uninstall.
    unsafe {
        let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, &wide(STATE_KEY), &wide(SHORTCUT_VALUE));
    }
    if read_string(HKEY_CURRENT_USER, STATE_KEY, None).is_none() {
        // SAFETY: as above.
        let _ = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, &wide(STATE_KEY)) };
        // SAFETY: as above; fails (harmlessly) while the installer's `Install` key exists.
        let _ = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, &wide(r"Software\Lighter")) };
    }
    Ok(removed)
}

/// Links and the notification identity as Explorer sees them (HKCU over HKLM).
fn links_registered() -> bool {
    read_string(HKEY_CLASSES_ROOT, MERGED_SCHEME_COMMAND, None).is_some()
        && read_string(HKEY_CLASSES_ROOT, MERGED_AUMID_KEY, Some("DisplayName")).is_some()
}

/// Everything `install` registers for this user is in place.
fn installed() -> bool {
    let menu = lighter_shell_ext::status()
        .is_ok_and(|s| s.surface == MenuSurface::TopLevel || s.surface == MenuSurface::Legacy);
    menu && links_registered()
}

/// True when any Lighter context menu entry (top-level or classic) is present in Explorer.
pub fn menu_installed() -> Result<bool, String> {
    let status = lighter_shell_ext::status().map_err(|e| e.to_string())?;
    Ok(status.surface != MenuSurface::NotInstalled)
}

fn install_dir() -> Result<(PathBuf, PathBuf), String> {
    let exe = exe_path()?;
    let dir = exe.parent().ok_or("lighter has no parent folder")?.to_path_buf();
    if fs::read_to_string(dir.join("channel")).is_ok_and(|channel| channel.trim() == "zip") {
        return Err("The portable edition does not manage Explorer. Use the Windows installer to add or remove Lighter’s context menu.".into());
    }
    Ok((exe, dir))
}

fn is_machine_install(dir: &Path) -> bool {
    let normal = |p: &Path| p.to_string_lossy().trim_end_matches('\\').to_lowercase();
    lighter_shell_ext::machine_install_dir().is_some_and(|machine| normal(&machine) == normal(dir))
}

pub fn install(options: &ShellOptions) -> Result<String, String> {
    if options.if_missing && installed() {
        return Ok(String::new());
    }
    let (exe, dir) = install_dir()?;
    let scope = if options.all_users { Scope::Machine } else { Scope::User };
    let result = lighter_shell_ext::install(&InstallOptions::new(&dir).for_scope(scope));
    if options.all_users {
        log_machine("install --all-users", &result.as_ref().map(ToString::to_string).map_err(ToString::to_string));
    }
    let mut out = result.map_err(|e| e.to_string())?.to_string();
    match scope {
        Scope::Machine => {
            register_scheme(HKEY_LOCAL_MACHINE, &exe)?;
            register_aumid(HKEY_LOCAL_MACHINE, &dir)?;
        }
        Scope::User if is_machine_install(&dir) => {
            // The all-users installation provides both in HKLM; a per-user copy would shadow it.
            remove_scheme(HKEY_CURRENT_USER)?;
            remove_aumid(HKEY_CURRENT_USER)?;
        }
        Scope::User => {
            register_scheme(HKEY_CURRENT_USER, &exe)?;
            register_aumid(HKEY_CURRENT_USER, &dir)?;
            if let Some(note) = ensure_shortcut(&dir)? {
                out.push_str(&format!("  {note}\n"));
            }
        }
    }
    out.push_str("Notifications show Undo and Open\n");
    Ok(out)
}

pub fn uninstall(options: &ShellOptions) -> Result<String, String> {
    let (_, dir) = install_dir()?;
    let scope = if options.all_users { Scope::Machine } else { Scope::User };
    let report = lighter_shell_ext::uninstall(&UninstallOptions::new(&dir).for_scope(scope));
    let root = if options.all_users { HKEY_LOCAL_MACHINE } else { HKEY_CURRENT_USER };
    let scheme = remove_scheme(root);
    let aumid = remove_aumid(root);
    let shortcut = if options.all_users { Ok(false) } else { remove_created_shortcut() };
    if !options.all_users
        && let Ok(icon) = icon_path()
    {
        let _ = fs::remove_file(icon);
    }
    if options.all_users {
        log_machine("uninstall --all-users", &report.as_ref().map(ToString::to_string).map_err(ToString::to_string));
    }
    let report = report.map_err(|e| e.to_string())?;
    let (scheme, aumid, shortcut) = (scheme?, aumid?, shortcut?);
    let mut out = report.to_string();
    if scheme || aumid || shortcut {
        out.push_str("Removed the lighter: links and notification registration\n");
    }
    Ok(out)
}

/// One line in `%ProgramData%\Lighter\logs\shell.log` for an all-users run, which has no user
/// log; logging never fails the command.
fn log_machine(command: &str, result: &Result<String, String>) {
    if !lighter_shell_ext::is_administrator() {
        // The command was refused for that reason, and the log is administrators-only.
        return;
    }
    let outcome = match result {
        Ok(text) => text.lines().next().unwrap_or("done").trim().to_owned(),
        Err(e) => format!("failed: {e}"),
    };
    if let Err(e) = lighter_shell_ext::append_machine_log(&format!("lighter shell {command}: {outcome}")) {
        eprintln!("lighter: the shell log was not written: {e}");
    }
}

pub fn status() -> Result<String, String> {
    let shell = lighter_shell_ext::status().map_err(|e| e.to_string())?;
    let mut out = format!("{shell}\n");
    match read_string(HKEY_CLASSES_ROOT, MERGED_SCHEME_COMMAND, None) {
        Some(cmd) => out.push_str(&format!("Links     lighter: \u{2192} {cmd}\n")),
        None => out.push_str("Links     lighter: not registered (notification buttons are hidden)\n"),
    }
    let aumid = read_string(HKEY_CLASSES_ROOT, MERGED_AUMID_KEY, Some("DisplayName")).is_some();
    let shortcut = programs_dir().ok().map(|d| d.join(SHORTCUT_NAME)).filter(|p| p.exists());
    let shortcut_id = shortcut.as_deref().and_then(read_shortcut).and_then(|(_, id)| id);
    out.push_str(&format!(
        "Toasts    {AUMID} {}{}\n",
        if aumid { "registered" } else { "not registered" },
        match (&shortcut, shortcut_id.as_deref()) {
            (Some(p), Some(AUMID)) => format!(" \u{b7} shortcut {}", p.display()),
            (Some(p), _) => format!(" \u{b7} shortcut {} has no notification identity", p.display()),
            (None, _) => String::new(),
        }
    ));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheme_command_quotes_the_link() {
        assert_eq!(scheme_command(Path::new(r"C:\Lighter\lighter.exe")), r#""C:\Lighter\lighter.exe" --uri "%1""#);
    }

    #[test]
    fn only_lighters_own_scheme_command_is_recognised() {
        assert!(is_our_scheme_command(&scheme_command(Path::new(r"C:\Program Files\Lighter\lighter-app.exe"))));
        assert!(is_our_scheme_command(&scheme_command(Path::new(r"C:\Program Files\Lighter\lighter.exe"))));
        assert!(is_our_scheme_command(r#""D:\Tools\LIGHTER.EXE" --uri "%1""#));
        assert!(!is_our_scheme_command(r#""C:\Other\other.exe" --uri "%1""#));
        assert!(!is_our_scheme_command(r#""C:\Lighter\lighter.exe" "%1""#));
        assert!(!is_our_scheme_command(r#"C:\Lighter\lighter.exe --uri "%1""#));
    }

    #[test]
    fn embedded_icon_is_an_ico_file() {
        assert_eq!(&ICON[..4], &[0, 0, 1, 0]);
    }
}

#[test]
fn explorer_extensions_match_the_builtin_codecs() {
    codec_images::link();
    codec_video::link();
    codec_docs::link();
    codec_audio::link();
    codec_misc::link();
    let registry = lighter_registry::Registry::builtin();
    let mut extensions: Vec<_> = registry.codecs().iter().flat_map(|c| c.plugin.extensions().iter().copied()).collect();
    extensions.sort_unstable();
    extensions.dedup();
    assert_eq!(extensions, lighter_shell_ext::INPUT_EXTENSIONS);
}
