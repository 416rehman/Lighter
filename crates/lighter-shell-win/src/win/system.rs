//! OS facts the shell integration depends on.

use windows::Wdk::System::SystemServices::RtlGetVersion;
use windows::Win32::Graphics::Gdi::{COLOR_MENUTEXT, GetSysColor};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
use windows::Win32::UI::WindowsAndMessaging::{
    SPI_GETHIGHCONTRAST, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};

use super::registry;
use crate::resource_ids::{ICON_DARK_INK, ICON_LIGHT_INK};

/// First Windows 11 build: the modern context menu and its "Show more options" fallback.
pub(crate) const WINDOWS_11_BUILD: u32 = 22000;
/// First build with `uap10:AllowExternalContent` (sparse packages).
pub(crate) const SPARSE_PACKAGE_BUILD: u32 = 19041;

/// The OS build number (e.g. 26100), unaffected by compatibility shims.
pub fn os_build() -> u32 {
    let mut info = OSVERSIONINFOW { dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32, ..Default::default() };
    // SAFETY: `info` is a properly sized OSVERSIONINFOW with its size field set.
    let status = unsafe { RtlGetVersion(&mut info) };
    if status.is_ok() { info.dwBuildNumber } else { 0 }
}

/// Whether Settings → For developers → Developer Mode is on, which allows registering an
/// unsigned loose `AppxManifest.xml`.
pub fn developer_mode_enabled() -> bool {
    registry::read_dword(
        HKEY_LOCAL_MACHINE,
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock",
        "AllowDevelopmentWithoutDevLicense",
    ) == Some(1)
}

/// Tells Explorer that verb and COM registrations changed, so menus update without a restart.
pub fn notify_shell() {
    // SAFETY: SHCNE_ASSOCCHANGED takes no items.
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
}

/// Icon resource matching the menu Explorer is about to draw. Context menus follow the apps
/// colour mode (`AppsUseLightTheme`); in a contrast theme the menu text colour decides.
pub(crate) fn menu_icon_resource() -> u16 {
    let mut contrast = HIGHCONTRASTW { cbSize: size_of::<HIGHCONTRASTW>() as u32, ..Default::default() };
    // SAFETY: `contrast` is a correctly sized HIGHCONTRASTW.
    let queried = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            contrast.cbSize,
            Some(&mut contrast as *mut HIGHCONTRASTW as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    if queried.is_ok() && contrast.dwFlags.contains(HCF_HIGHCONTRASTON) {
        // SAFETY: plain query of a system colour.
        let text = unsafe { GetSysColor(COLOR_MENUTEXT) };
        let (r, g, b) = (text & 0xFF, (text >> 8) & 0xFF, (text >> 16) & 0xFF);
        let light_text = 2126 * r + 7152 * g + 722 * b > 128 * 10_000;
        return if light_text { ICON_LIGHT_INK } else { ICON_DARK_INK };
    }
    let light_menus = registry::read_dword(
        HKEY_CURRENT_USER,
        r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
        "AppsUseLightTheme",
    )
    .is_none_or(|v| v != 0);
    if light_menus { ICON_DARK_INK } else { ICON_LIGHT_INK }
}
