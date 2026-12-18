//! What an automatic run waits for: the time of day, a network, mains power, or nobody using the
//! computer. Also what the computer does once such a run has finished.

use crate::model::{Power, Profile};
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Command;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::OwnedObjectPath;

/// Why the profile can't start by itself yet, or None if it can.
pub fn waiting_for(p: &Profile) -> Option<String> {
    if !p.allowed_now() {
        return Some("its allowed hours".into());
    }
    let network = p.network.trim();
    if !network.is_empty() && !networks().iter().any(|n| n == network) {
        return Some(format!("the network {network}"));
    }
    if p.on_mains && on_battery(Path::new("/sys/class/power_supply")) {
        return Some("mains power".into());
    }
    // If the desktop can't say, running is better than never running.
    if p.idle_minutes > 0 && away(p.idle_minutes).is_ok_and(|a| !a) {
        return Some("the computer to be free".into());
    }
    None
}

/// The connected networks, as NetworkManager names them. Wi-Fi ones usually go by their own name.
pub fn networks() -> Vec<String> {
    let out = Command::new("nmcli").args(["-e", "no", "-t", "-f", "NAME", "connection", "show", "--active"]).output();
    let Ok(out) = out else { return vec![] };
    String::from_utf8_lossy(&out.stdout).lines().filter(|l| !l.is_empty() && *l != "lo").map(str::to_owned).collect()
}

fn on_battery(supplies: &Path) -> bool {
    let read = |p: &Path, f: &str| std::fs::read_to_string(p.join(f)).unwrap_or_default().trim().to_owned();
    std::fs::read_dir(supplies)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        // Wireless mice and the like have batteries too.
        .any(|p| read(&p, "type") == "Battery" && read(&p, "scope") != "Device" && read(&p, "status") == "Discharging")
}

/// Whether nobody has used the computer for this many minutes. A locked screen counts as away.
fn away(minutes: u32) -> Result<bool> {
    let wanted = u64::from(minutes) * 60_000;
    if let Ok(ms) = gnome_idle() {
        return Ok(ms >= wanted);
    }
    const LOGIN: &str = "org.freedesktop.login1";
    let conn = Connection::system()?;
    let manager = Proxy::new(&conn, LOGIN, "/org/freedesktop/login1", "org.freedesktop.login1.Manager")?;
    let sessions: Vec<(String, u32, String, String, OwnedObjectPath)> = manager.call("ListSessions", &())?;
    for (.., path) in sessions {
        let s = Proxy::new(&conn, LOGIN, path, "org.freedesktop.login1.Session")?;
        if !matches!(s.get_property::<String>("Type")?.as_str(), "x11" | "wayland") || s.get_property::<String>("Class")? != "user" {
            continue;
        }
        let since = s.get_property::<u64>("IdleSinceHint")? / 1000;
        let idle = s.get_property::<bool>("IdleHint")? && (chrono::Utc::now().timestamp_millis() as u64).saturating_sub(since) >= wanted;
        if !idle && !s.get_property::<bool>("LockedHint")? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// GNOME measures this itself, in milliseconds.
fn gnome_idle() -> zbus::Result<u64> {
    let conn = Connection::session()?;
    Proxy::new(&conn, "org.gnome.Mutter.IdleMonitor", "/org/gnome/Mutter/IdleMonitor/Core", "org.gnome.Mutter.IdleMonitor")?.call("GetIdletime", &())
}

/// Puts the computer to sleep or turns it off. Programs that asked not to be interrupted are respected.
pub fn power(what: Power) -> Result<()> {
    let verb = match what {
        Power::Nothing => return Ok(()),
        Power::Sleep => "suspend",
        Power::Hibernate => "hibernate",
        Power::ShutDown => "poweroff",
    };
    let out = Command::new("systemctl").args([verb, "--check-inhibitors=yes"]).output().context("Couldn't start systemctl")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Names of the running programs, each as the system shortens it and as it was started.
pub fn programs() -> std::collections::HashSet<String> {
    let mut all = std::collections::HashSet::new();
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        if !e.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Ok(name) = std::fs::read_to_string(e.path().join("comm")) {
            all.insert(name.trim_end().to_owned());
        }
        if let Ok(line) = std::fs::read(e.path().join("cmdline")) {
            let first = line.split(|b| *b == 0).next().unwrap_or_default();
            all.insert(String::from_utf8_lossy(first).rsplit('/').next().unwrap_or_default().to_owned());
        }
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_computers_own_battery_counts() {
        let t = tempfile::tempdir().unwrap();
        let put = |name: &str, files: &[(&str, &str)]| {
            std::fs::create_dir_all(t.path().join(name)).unwrap();
            files.iter().for_each(|(f, v)| std::fs::write(t.path().join(name).join(f), format!("{v}\n")).unwrap());
        };
        assert!(!on_battery(&t.path().join("none")));
        put("mouse", &[("type", "Battery"), ("scope", "Device"), ("status", "Discharging")]);
        put("BAT0", &[("type", "Battery"), ("status", "Charging")]);
        assert!(!on_battery(t.path()));
        put("BAT0", &[("status", "Discharging")]);
        assert!(on_battery(t.path()));
    }

    #[test]
    fn finds_running_programs() {
        let mut c = Command::new("sleep").arg("20").spawn().unwrap();
        let start = std::time::Instant::now();
        while !programs().contains("sleep") && start.elapsed().as_secs() < 5 {}
        assert!(programs().contains("sleep"));
        let _ = c.kill();
        let _ = c.wait();
    }
}
