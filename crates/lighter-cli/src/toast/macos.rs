//! macOS notifications. `UNUserNotificationCenter` works only for a process inside an app
//! bundle (`Lighter.app/Contents/MacOS/lighter`, where the installer puts it); there the batch
//! waits up to a minute for Undo or Open like on Linux. A bare `lighter` (Homebrew, cargo)
//! has no bundle, so it posts a plain notification through `osascript` and Undo stays
//! available as `lighter undo`.

use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_foundation::{NSArray, NSBundle, NSError, NSSet, NSString};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotificationAction, UNNotificationActionOptions,
    UNNotificationCategory, UNNotificationCategoryOptions, UNNotificationRequest, UNNotificationResponse,
    UNUserNotificationCenter, UNUserNotificationCenterDelegate,
};

use super::Notification;

const CATEGORY: &str = "io.github.lighter_app.batch";
const ACTION_WAIT: Duration = Duration::from_secs(60);

struct Ivars {
    responses: Mutex<Option<Sender<String>>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and the class does not implement Drop.
    #[unsafe(super(NSObject))]
    #[ivars = Ivars]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl UNUserNotificationCenterDelegate for Delegate {
        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive(
            &self,
            _center: &UNUserNotificationCenter,
            response: &UNNotificationResponse,
            completion: &block2::DynBlock<dyn Fn()>,
        ) {
            let action = response.actionIdentifier().to_string();
            if let Ok(guard) = self.ivars().responses.lock()
                && let Some(tx) = guard.as_ref()
            {
                let _ = tx.send(action);
            }
            completion.call(());
        }
    }
);

impl Delegate {
    fn new(tx: Sender<String>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(Ivars { responses: Mutex::new(Some(tx)) });
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

fn in_bundle() -> bool {
    NSBundle::mainBundle().bundleIdentifier().is_some()
}

/// Posts the notification; returns the button the user chose within the wait, if any.
fn post(n: &Notification, buttons: bool) -> Result<Option<String>, String> {
    let center = UNUserNotificationCenter::currentNotificationCenter();
    let (tx, rx) = channel::<String>();
    let delegate = Delegate::new(tx);
    center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));

    let (auth_tx, auth_rx) = channel::<bool>();
    let auth_tx = Mutex::new(Some(auth_tx));
    let block = RcBlock::new(move |granted: Bool, _error: *mut NSError| {
        if let Some(tx) = auth_tx.lock().ok().and_then(|mut g| g.take()) {
            let _ = tx.send(granted.as_bool());
        }
    });
    let options = UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound;
    center.requestAuthorizationWithOptions_completionHandler(options, &block);
    if !auth_rx.recv_timeout(Duration::from_secs(30)).unwrap_or(false) {
        return Err("notifications are turned off for Lighter in System Settings".to_owned());
    }

    let mut actions = Vec::new();
    if buttons && n.undo.is_some() {
        actions.push(UNNotificationAction::actionWithIdentifier_title_options(
            &NSString::from_str("undo"),
            &NSString::from_str("Undo"),
            UNNotificationActionOptions::empty(),
        ));
    }
    if buttons && n.open.is_some() {
        actions.push(UNNotificationAction::actionWithIdentifier_title_options(
            &NSString::from_str("open"),
            &NSString::from_str("Open"),
            UNNotificationActionOptions::Foreground,
        ));
    }
    let category = UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(
        &NSString::from_str(CATEGORY),
        &NSArray::from_retained_slice(&actions),
        &NSArray::new(),
        UNNotificationCategoryOptions::empty(),
    );
    center.setNotificationCategories(&NSSet::from_retained_slice(&[category]));

    let content = UNMutableNotificationContent::new();
    content.setTitle(&NSString::from_str(&n.title));
    if let Some(body) = &n.body {
        content.setBody(&NSString::from_str(body));
    }
    if !actions.is_empty() {
        content.setCategoryIdentifier(&NSString::from_str(CATEGORY));
    }
    let id = NSString::from_str(&format!("lighter-{}", std::process::id()));
    let request = UNNotificationRequest::requestWithIdentifier_content_trigger(&id, &content, None);
    let (done_tx, done_rx) = channel::<Option<String>>();
    let done_tx = Mutex::new(Some(done_tx));
    let added = RcBlock::new(move |error: *mut NSError| {
        // SAFETY: the framework passes either null or a valid NSError.
        let message = unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string());
        if let Some(tx) = done_tx.lock().ok().and_then(|mut g| g.take()) {
            let _ = tx.send(message);
        }
    });
    center.addNotificationRequest_withCompletionHandler(&request, Some(&added));
    if let Ok(Some(message)) = done_rx.recv_timeout(Duration::from_secs(10)) {
        return Err(message);
    }
    if actions.is_empty() {
        return Ok(None);
    }
    let chosen = rx.recv_timeout(ACTION_WAIT).ok();
    if chosen.is_none() {
        center.removeDeliveredNotificationsWithIdentifiers(&NSArray::from_retained_slice(&[id]));
    }
    center.setDelegate(None);
    Ok(chosen)
}

/// Shows `n`; with `buttons`, waits for Undo or Open and returns the one chosen.
pub fn show(n: &Notification, buttons: bool) -> Result<Option<String>, String> {
    if in_bundle() {
        return post(n, buttons);
    }
    let script = format!(
        "display notification {} with title \"Lighter\" subtitle {}",
        applescript_string(n.body.as_deref().unwrap_or("")),
        applescript_string(&n.title)
    );
    let status = Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("cannot run osascript: {e}"))?;
    if !status.success() {
        return Err("osascript could not post the notification".to_owned());
    }
    Ok(None)
}

fn applescript_string(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}
