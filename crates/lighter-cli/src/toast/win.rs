//! Windows toasts through WinRT `ToastNotificationManager`.

use windows::Data::Xml::Dom::XmlDocument;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
use windows::Win32::Foundation::{APPMODEL_ERROR_NO_PACKAGE, ERROR_SUCCESS};
use windows::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Registry::{HKEY, HKEY_CLASSES_ROOT, KEY_READ, RegCloseKey, RegOpenKeyExW};
use windows_core::{HSTRING, w};

use super::Notification;

/// The AppUserModelID of unpackaged Lighter (Start Menu shortcut and
/// `HKCU\Software\Classes\AppUserModelId\Lighter.Lighter`).
pub const AUMID: &str = "Lighter.Lighter";

pub fn show(n: &Notification) -> Result<(), String> {
    // SAFETY: balanced with CoUninitialize below on this (blocking-pool) thread.
    let init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let result = show_inner(n).map_err(|e| e.message().to_string());
    if init.is_ok() {
        // SAFETY: matches the successful CoInitializeEx above.
        unsafe { CoUninitialize() };
    }
    result
}

fn show_inner(n: &Notification) -> windows_core::Result<()> {
    let buttons = scheme_registered();
    let doc = XmlDocument::new()?;
    doc.LoadXml(&HSTRING::from(toast_xml(n, buttons)))?;
    let toast = ToastNotification::CreateToastNotification(&doc)?;
    let notifier = if has_package_identity() {
        ToastNotificationManager::CreateToastNotifier()?
    } else {
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(AUMID))?
    };
    notifier.Show(&toast)
}

/// The toast XML: title, optional detail line, and the two protocol buttons when the
/// `lighter:` scheme is registered (otherwise clicking them would do nothing).
pub fn toast_xml(n: &Notification, buttons: bool) -> String {
    let mut xml = String::from("<toast");
    if buttons && let Some(open) = &n.open {
        xml.push_str(&format!(r#" activationType="protocol" launch="{}""#, escape(open)));
    }
    xml.push_str(r#"><visual><binding template="ToastGeneric">"#);
    xml.push_str(&format!("<text>{}</text>", escape(&n.title)));
    if let Some(body) = &n.body {
        xml.push_str(&format!("<text>{}</text>", escape(body)));
    }
    xml.push_str("</binding></visual>");
    if buttons && (n.undo.is_some() || n.open.is_some()) {
        xml.push_str("<actions>");
        if let Some(undo) = &n.undo {
            xml.push_str(&format!(
                r#"<action content="Undo" activationType="protocol" arguments="{}"/>"#,
                escape(undo)
            ));
        }
        if let Some(open) = &n.open {
            xml.push_str(&format!(
                r#"<action content="Open" activationType="protocol" arguments="{}"/>"#,
                escape(open)
            ));
        }
        xml.push_str("</actions>");
    }
    xml.push_str("</toast>");
    xml
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// Running with the sparse package's identity: toasts belong to the package.
pub fn has_package_identity() -> bool {
    let mut len = 0u32;
    // SAFETY: a length query with no buffer.
    let rc = unsafe { GetCurrentPackageFullName(&mut len, None) };
    rc != APPMODEL_ERROR_NO_PACKAGE && (rc == ERROR_SUCCESS || len > 0)
}

/// `lighter:` links open `lighter --uri` (registered by `lighter shell install`).
pub fn scheme_registered() -> bool {
    let mut key = HKEY::default();
    // SAFETY: `key` is a valid out-pointer and closed below.
    unsafe {
        if RegOpenKeyExW(HKEY_CLASSES_ROOT, w!("lighter"), None, KEY_READ, &mut key) == ERROR_SUCCESS {
            let _ = RegCloseKey(key);
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_escapes_and_adds_protocol_buttons() {
        let n = Notification {
            title: "3 files · 1.0 MB → 0.5 MB (−50%)".into(),
            body: Some("1 failed <a&b>".into()),
            undo: Some("lighter://undo/ab".into()),
            open: Some("lighter://open/ab".into()),
        };
        let xml = toast_xml(&n, true);
        assert!(xml.contains(r#"launch="lighter://open/ab""#));
        assert!(xml.contains(r#"<action content="Undo" activationType="protocol" arguments="lighter://undo/ab"/>"#));
        assert!(xml.contains("1 failed &lt;a&amp;b&gt;"));
        let plain = toast_xml(&n, false);
        assert!(!plain.contains("<actions>") && !plain.contains("launch="));
        let doc = XmlDocument::new().unwrap();
        doc.LoadXml(&HSTRING::from(xml)).expect("valid toast XML");
    }
}
