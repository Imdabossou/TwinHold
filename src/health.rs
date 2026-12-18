//! Asks the system whether any drive reports that it's failing (S.M.A.R.T.), through UDisks.

use std::collections::HashMap;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

type Props = HashMap<String, OwnedValue>;
type Objects = HashMap<OwnedObjectPath, HashMap<String, Props>>;

/// One message for each failing drive. Empty if all is well or the system can't tell.
pub fn failing() -> Vec<String> {
    let ask = || -> zbus::Result<Objects> {
        let conn = Connection::system()?;
        let udisks = Proxy::new(&conn, "org.freedesktop.UDisks2", "/org/freedesktop/UDisks2", "org.freedesktop.DBus.ObjectManager")?;
        udisks.call("GetManagedObjects", &())
    };
    judge(&ask().unwrap_or_default())
}

fn judge(objects: &Objects) -> Vec<String> {
    let mut out = vec![];
    for parts in objects.values() {
        let text = |k: &str| {
            parts.get("org.freedesktop.UDisks2.Drive").and_then(|d| d.get(k)).and_then(|v| v.downcast_ref::<String>().ok()).unwrap_or_default()
        };
        let ata = parts
            .get("org.freedesktop.UDisks2.Drive.Ata")
            .and_then(|a| a.get("SmartFailing"))
            .is_some_and(|v| v.downcast_ref::<bool>().unwrap_or(false));
        let nvme = parts.get("org.freedesktop.UDisks2.NVMe.Controller").and_then(|n| n.get("SmartCriticalWarning")).is_some_and(serious);
        if ata || nvme {
            out.push(format!(
                "The drive {} {} reports that it's failing. Replace it soon, and keep another copy until then.",
                text("Model"),
                text("Serial")
            ));
        }
    }
    out.sort();
    out
}

/// A hot drive isn't a failing one.
fn serious(v: &OwnedValue) -> bool {
    match &**v {
        Value::Array(a) => a.iter().any(|w| !matches!(w, Value::Str(s) if s.as_str() == "temperature")),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_failing_drives_are_reported() {
        let own = |v: Value<'_>| OwnedValue::try_from(v).unwrap();
        let drive = |n: &str, iface: &str, key: &str, v: Value<'_>| {
            let d = HashMap::from([("Model".to_owned(), own(Value::from(n)))]);
            let h = HashMap::from([(key.to_owned(), own(v))]);
            let path = OwnedObjectPath::try_from(format!("/d/{n}")).unwrap();
            (path, HashMap::from([("org.freedesktop.UDisks2.Drive".to_owned(), d), (iface.to_owned(), h)]))
        };
        let (ata, nvme) = ("org.freedesktop.UDisks2.Drive.Ata", "org.freedesktop.UDisks2.NVMe.Controller");
        let got = judge(&Objects::from([
            drive("good", ata, "SmartFailing", Value::from(false)),
            drive("bad", ata, "SmartFailing", Value::from(true)),
            drive("fine", nvme, "SmartCriticalWarning", Value::from(Vec::<String>::new())),
            drive("hot", nvme, "SmartCriticalWarning", Value::from(vec!["temperature"])),
            drive("worn", nvme, "SmartCriticalWarning", Value::from(vec!["spare"])),
        ]));
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(got[0].contains("bad") && got[1].contains("worn"));
    }
}
