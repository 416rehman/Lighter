//! The four functions a COM in-process server exports.

use std::ffi::c_void;

use windows::Win32::Foundation::{CLASS_E_CLASSNOTAVAILABLE, E_FAIL, E_POINTER, S_FALSE, S_OK};
use windows::Win32::System::Ole::SELFREG_E_CLASS;
use windows_core::{GUID, HRESULT, Interface};

use super::legacy::{self, LegacyMenu};
use super::{command, module, system};

/// # Safety
/// Called by COM with valid `rclsid`/`riid` pointers and a writable `ppv`.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if rclsid.is_null() || riid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    // SAFETY: `ppv` is non-null and writable per the COM contract.
    unsafe { *ppv = std::ptr::null_mut() };
    // SAFETY: `rclsid` is non-null and points at a GUID per the COM contract.
    let clsid = unsafe { &*rclsid };
    match std::panic::catch_unwind(|| command::class_object(clsid)) {
        // SAFETY: `riid` and `ppv` are valid per the checks above.
        Ok(Some(factory)) => unsafe { factory.query(riid, ppv) },
        Ok(None) => CLASS_E_CLASSNOTAVAILABLE,
        Err(_) => E_FAIL,
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    if module::can_unload() { S_OK } else { S_FALSE }
}

/// `regsvr32 lighter_shell_ext.dll`: the legacy menu (HKCU verbs + COM class) for this DLL, for
/// development and Windows 10. Installers use `lighter shell install`, which also handles the
/// Windows 11 sparse package.
#[unsafe(no_mangle)]
pub extern "system" fn DllRegisterServer() -> HRESULT {
    let registered = std::panic::catch_unwind(|| {
        let dll = module::path().ok_or(())?;
        legacy::register_legacy_menu(&LegacyMenu::lighter(&dll)).map_err(|_| ())
    });
    match registered {
        Ok(Ok(())) => {
            system::notify_shell();
            S_OK
        }
        _ => SELFREG_E_CLASS,
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn DllUnregisterServer() -> HRESULT {
    let removed = std::panic::catch_unwind(|| legacy::unregister_legacy_menu(crate::LEGACY_VERB, crate::CLSID_BRACED));
    match removed {
        Ok(Ok(_)) => {
            system::notify_shell();
            S_OK
        }
        _ => SELFREG_E_CLASS,
    }
}
