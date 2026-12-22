//! Other computers that run TwinHold Link, so their folders can be used without sharing a drive.

use crate::model::{Dirs, read_settings, write_private};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use twinhold_link::client::{self, Client, Folder, Paired};
use twinhold_link::config::computer_name;
use twinhold_link::wire::{PORT, Share};

/// A folder like `device:laptop/Documents/work`, where the device shares `Documents`.
pub const PREFIX: &str = "device:";

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Device {
    pub address: String,
    /// The fingerprint of its certificate.
    print: String,
    /// What it shared when it was last reached, for choosing from.
    #[serde(default)]
    pub shares: Vec<Share>,
}

fn secret(name: &str) -> String {
    format!("_device-{name}")
}

pub fn load(dirs: &Dirs) -> Result<BTreeMap<String, Device>> {
    read_settings(&dirs.config.join("devices.json"))
}

/// Changes the list. Scheduled runs do so too, when a device has a new address.
fn update(dirs: &Dirs, change: impl FnOnce(&mut BTreeMap<String, Device>) -> Result<()>) -> Result<()> {
    twinhold_link::files::make_dir(&dirs.config, true, true)?;
    let held = std::fs::File::create(dirs.config.join("devices.lock"))?;
    held.lock()?;
    let mut all = load(dirs)?;
    change(&mut all)?;
    write_private(&dirs.config.join("devices.json"), &serde_json::to_vec_pretty(&all)?)
}

/// The device's name, and the shared folder with what's below it.
pub fn split(path: &str) -> Result<(&str, &str)> {
    let rest = path.trim().strip_prefix(PREFIX).unwrap_or_default().trim_end_matches('/');
    let (name, root) = rest.split_once('/').unwrap_or((rest, ""));
    ensure!(!name.is_empty() && !root.is_empty(), "Add one of the folders the device shares, like device:laptop/Documents.");
    twinhold_link::wire::parts(root)?;
    Ok((name, root))
}

/// Pairs with a device. `values` are its address and the code it shows.
pub fn add(dirs: &Dirs, name: &str, values: &[String]) -> Result<()> {
    crate::remotes::valid_name(name)?;
    if load(dirs)?.contains_key(name) {
        bail!("There's already a device called {name}.");
    }
    let get = |n: usize| values.get(n).map_or("", |v| v.trim());
    ensure!(!get(0).is_empty() && !get(1).is_empty(), "Fill in the address and the code.");
    let paired = client::pair(get(0), get(1), &computer_name())?;
    dirs.set_password(&secret(name), &paired.key)?;
    let device = Device { address: get(0).into(), print: hex(&paired.print), shares: vec![] };
    update(dirs, |all| {
        all.insert(name.to_owned(), device);
        Ok(())
    })?;
    // Only to see what it shares. The code works once, so the device is paired even if this fails.
    let _ = connect(dirs, name);
    Ok(())
}

fn hex(b: &[u8; 32]) -> String {
    blake3::Hash::from_bytes(*b).to_hex().to_string()
}

/// Forgets a device. Its files stay.
pub fn remove(dirs: &Dirs, name: &str) -> Result<()> {
    update(dirs, |all| all.remove(name).map(drop).with_context(|| format!("There's no device called {name}.")))?;
    dirs.forget_password(&secret(name))
}

/// Connects, looking around the network if the device has a new address.
fn connect(dirs: &Dirs, name: &str) -> Result<Client> {
    let known = load(dirs)?;
    let d = known.get(name).with_context(|| format!("There's no device called \"{name}\". Add it under Remotes."))?;
    let key = dirs.password(&secret(name)).context("The device's key isn't saved. Remove the device and add it again.")?;
    let paired = Paired { print: *blake3::Hash::from_hex(&d.print)?.as_bytes(), key };
    let mut now = d.clone();
    let client = match Client::connect(&d.address, paired.clone()) {
        Ok(c) => c,
        Err(e) if e.downcast_ref::<std::io::Error>().is_some() => {
            let port = d.address.rsplit_once(':').and_then(|(_, p)| p.parse().ok()).unwrap_or(PORT);
            let found = client::search(port, Duration::from_secs(2));
            let Some((at, _)) = found.into_iter().find(|(_, f)| f.print == d.print) else {
                return Err(e).context("The device can't be reached. Is it on, with TwinHold Link running?");
            };
            now.address = at.to_string();
            Client::connect(&now.address, paired)?
        }
        Err(e) => return Err(e),
    };
    now.shares.clone_from(&client.shares);
    if now != *d {
        update(dirs, |all| {
            // Unless it was removed in the meantime, or added anew.
            if let Some(saved) = all.get_mut(name).filter(|s| s.print == now.print) {
                *saved = now;
            }
            Ok(())
        })?;
    }
    Ok(client)
}

pub fn open(dirs: &Dirs, path: &str) -> Result<Folder> {
    let (name, root) = split(path)?;
    Ok(Folder { device: Arc::new(connect(dirs, name).with_context(|| name.to_owned())?), root: root.to_owned() })
}

/// Asks every device what it shares now. Ones that can't be reached keep what's known.
pub fn refresh(dirs: &Dirs) {
    for name in load(dirs).unwrap_or_default().keys() {
        let _ = connect(dirs, name);
    }
}

/// Everything that can be picked in a profile.
pub fn places(dirs: &Dirs) -> Vec<String> {
    let all = load(dirs).unwrap_or_default();
    all.iter().flat_map(|(name, d)| d.shares.iter().map(move |s| format!("{PREFIX}{name}/{}", s.name))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_damaged_list_is_never_overwritten() {
        let t = tempfile::tempdir().unwrap();
        let dirs = Dirs { config: t.path().into(), state: t.path().into() };
        std::fs::write(t.path().join("devices.json"), "{oops").unwrap();
        assert!(add(&dirs, "x", &["127.0.0.1:9".into(), "code".into()]).unwrap_err().to_string().contains("damaged"));
        assert!(remove(&dirs, "x").is_err());
        assert!(update(&dirs, |_| Ok(())).is_err());
        assert_eq!(std::fs::read_to_string(t.path().join("devices.json")).unwrap(), "{oops");
    }

    #[test]
    fn paths_name_a_device_and_a_shared_folder() {
        assert_eq!(split("device:laptop/Documents/a b/").unwrap(), ("laptop", "Documents/a b"));
        for bad in ["device:", "device:laptop", "device:laptop/", "device:/x", "device:laptop/../etc", "device:laptop/a//b"] {
            assert!(split(bad).is_err(), "{bad}");
        }
    }
}
