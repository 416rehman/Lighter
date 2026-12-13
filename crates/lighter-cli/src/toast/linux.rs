//! Desktop notifications through `org.freedesktop.Notifications` (D-Bus).

use std::collections::HashMap;
use std::time::Duration;

use futures_util::StreamExt;
use lighter_core::session::Engine;
use zbus::zvariant::Value;
use zbus::{Connection, Proxy};

use super::Notification;

/// How long the batch process stays to answer Undo or Open. Afterwards the notification is
/// withdrawn so no button is left that nothing would answer.
const ACTION_WAIT: Duration = Duration::from_secs(60);

const DEST: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
/// The desktop file (`io.github.lighter_app.lighter.desktop`, without `.desktop`) and the icon:
/// GNOME and KDE group the notification under Lighter and show its icon.
const APP_ID: &str = "io.github.lighter_app.lighter";

fn err(e: zbus::Error) -> String {
    format!("notification service: {e}")
}

async fn notify(proxy: &Proxy<'_>, replaces: u32, n: &Notification, actions: &[&str]) -> Result<u32, String> {
    let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
    hints.insert("desktop-entry", Value::from(APP_ID));
    hints.insert("urgency", Value::from(1u8));
    let body = n.body.clone().unwrap_or_default();
    proxy
        .call("Notify", &("Lighter", replaces, APP_ID, n.title.as_str(), body.as_str(), actions, hints, -1i32))
        .await
        .map_err(err)
}

pub async fn show(n: &Notification, engine: Option<&Engine>) -> Result<(), String> {
    let conn = Connection::session().await.map_err(|e| format!("no desktop session bus: {e}"))?;
    let proxy = Proxy::new(&conn, DEST, PATH, DEST).await.map_err(err)?;
    let capabilities: Vec<String> = proxy.call("GetCapabilities", &()).await.unwrap_or_default();
    let mut actions: Vec<&str> = Vec::new();
    if engine.is_some() && capabilities.iter().any(|c| c == "actions") {
        if n.undo.is_some() {
            actions.extend(["undo", "Undo"]);
        }
        if n.open.is_some() {
            actions.extend(["open", "Open"]);
        }
    }
    // Subscribe first so a quick click is not missed.
    let mut invoked = proxy.receive_signal("ActionInvoked").await.map_err(err)?;
    let mut closed = proxy.receive_signal("NotificationClosed").await.map_err(err)?;
    let id = notify(&proxy, 0, n, &actions).await?;
    let Some(engine) = engine.filter(|_| !actions.is_empty()) else { return Ok(()) };

    let deadline = tokio::time::sleep(ACTION_WAIT);
    tokio::pin!(deadline);
    let chosen = loop {
        tokio::select! {
            msg = invoked.next() => {
                let Some(msg) = msg else { break None };
                if let Ok((nid, key)) = msg.body().deserialize::<(u32, String)>()
                    && nid == id
                {
                    break Some(key);
                }
            }
            msg = closed.next() => {
                let Some(msg) = msg else { break None };
                if let Ok((nid, _reason)) = msg.body().deserialize::<(u32, u32)>()
                    && nid == id
                {
                    return Ok(());
                }
            }
            () = &mut deadline => {
                let _: Result<(), _> = proxy.call("CloseNotification", &(id,)).await;
                return Ok(());
            }
        }
    };
    let Some(key) = chosen else { return Ok(()) };
    match super::act(n, &key, engine).await {
        Some(reply) => notify(&proxy, id, &reply, &[]).await.map(drop),
        None => Ok(()),
    }
}
