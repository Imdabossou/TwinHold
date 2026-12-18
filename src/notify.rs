//! Desktop notifications after scheduled runs.

use std::collections::HashMap;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::Value;

/// Best effort: there may be no desktop to show it on.
pub fn send(title: &str, body: &str, urgent: bool) {
    let show = || -> zbus::Result<()> {
        let conn = Connection::session()?;
        let proxy = Proxy::new(&conn, "org.freedesktop.Notifications", "/org/freedesktop/Notifications", "org.freedesktop.Notifications")?;
        let hints = HashMap::from([("urgency", Value::U8(if urgent { 2 } else { 1 })), ("desktop-entry", Value::from("twinhold"))]);
        // Some desktops read the body as markup.
        let body = body.replace('&', "&amp;").replace('<', "&lt;");
        proxy.call_method("Notify", &("TwinHold", 0u32, "twinhold", title, body, Vec::<&str>::new(), hints, -1i32))?;
        Ok(())
    };
    let _ = show();
}
