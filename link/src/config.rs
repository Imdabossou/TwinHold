//! What this device shares, and with whom.

use crate::files::write_private;
use crate::secure;
use crate::wire::{PORT, Share};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Folder {
    pub name: String,
    pub path: PathBuf,
    #[serde(default)]
    pub read_only: bool,
    /// The drive it was on when it was added. Without it, the folder underneath would look empty.
    #[serde(default)]
    pub mount: Option<PathBuf>,
}

impl Folder {
    pub fn share(&self) -> Share {
        Share { name: self.name.clone(), read_only: self.read_only }
    }
}

/// A computer that may connect.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Computer {
    pub name: String,
    /// The checksum of its key. The key itself is only kept there.
    pub key: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(default)]
pub struct Config {
    pub name: String,
    pub port: u16,
    pub folders: Vec<Folder>,
    pub computers: Vec<Computer>,
    /// Keep running without the window, from signing in on.
    pub background: bool,
}

impl Default for Config {
    fn default() -> Config {
        Config { name: computer_name(), port: PORT, folders: vec![], computers: vec![], background: false }
    }
}

#[derive(Serialize, Deserialize)]
struct Pairing {
    code: String,
    /// Seconds since 1970.
    until: u64,
}

const PAIR_FOR: Duration = Duration::from_secs(600);

fn now() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

#[derive(Clone, Debug)]
pub struct Home(pub PathBuf);

impl Home {
    pub fn user() -> Home {
        let var = |v: &str| std::env::var_os(v).map(PathBuf::from).filter(|p| p.is_absolute());
        if let Some(p) = var("TWINHOLD_LINK_HOME") {
            return Home(p);
        }
        let home = || var("HOME").unwrap_or_default();
        Home(if cfg!(windows) {
            var("APPDATA").unwrap_or_default().join("TwinHold Link")
        } else if cfg!(target_os = "macos") {
            home().join("Library/Application Support/TwinHold Link")
        } else {
            var("XDG_CONFIG_HOME").unwrap_or_else(|| home().join(".config")).join("twinhold-link")
        })
    }

    fn file(&self) -> PathBuf {
        self.0.join("config.json")
    }

    /// A config that can't be read is an error, never an empty one that would then be saved over it.
    pub fn load(&self) -> Result<Config> {
        match std::fs::read(self.file()) {
            Ok(b) => serde_json::from_slice(&b).with_context(|| format!("{} is damaged", self.file().display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e).with_context(|| format!("Can't read {}", self.file().display())),
        }
    }

    /// Changes the settings. The window, the command line and the running service can all do so.
    pub fn update<T>(&self, change: impl FnOnce(&mut Config) -> Result<T>) -> Result<T> {
        crate::files::make_dir(&self.0, true, true)?;
        let held = std::fs::File::create(self.0.join("lock"))?;
        held.lock()?;
        let mut c = self.load()?;
        let out = change(&mut c)?;
        write_private(&self.file(), &serde_json::to_vec_pretty(&c)?)?;
        Ok(out)
    }

    pub fn add_folder(&self, path: &Path, read_only: bool) -> Result<String> {
        let path = path.canonicalize().with_context(|| format!("Can't open {}", path.display()))?;
        ensure!(path.is_dir(), "{} isn't a folder.", shown(&path));
        self.update(|c| {
            ensure!(!c.folders.iter().any(|f| f.path == path), "{} is already shared.", shown(&path));
            // The name becomes part of paths, so a whole drive is called "C", not "C:\".
            let base = path.file_name().map_or_else(|| shown(&path), |n| n.to_string_lossy().into_owned());
            let base: String = base.chars().filter(|c| !c.is_control() && !"/\\:".contains(*c)).collect();
            let base = if base.trim().is_empty() { "Everything".to_owned() } else { base.trim().to_owned() };
            let taken = |n: &str| c.folders.iter().any(|f| f.name.eq_ignore_ascii_case(n));
            let name = std::iter::once(base.clone()).chain((2..).map(|n| format!("{base} {n}"))).find(|n| !taken(n)).unwrap_or(base);
            let mount = crate::files::mount_of(&path);
            c.folders.push(Folder { name: name.clone(), path, read_only, mount });
            Ok(name)
        })
    }

    pub fn remove_folder(&self, name: &str) -> Result<()> {
        self.update(|c| {
            let n = c.folders.iter().position(|f| f.name == name).with_context(|| format!("No shared folder is called {name}."))?;
            c.folders.remove(n);
            Ok(())
        })
    }

    pub fn remove_computer(&self, name: &str) -> Result<()> {
        self.update(|c| {
            let before = c.computers.len();
            c.computers.retain(|x| x.name != name);
            ensure!(c.computers.len() < before, "No computer is called {name}.");
            Ok(())
        })
    }

    /// A code that lets one computer connect, within the next ten minutes.
    pub fn start_pairing(&self) -> Result<String> {
        let code = secure::new_code();
        write_private(&self.0.join("pairing.json"), &serde_json::to_vec(&Pairing { code: code.clone(), until: now() + PAIR_FOR.as_secs() })?)?;
        Ok(code)
    }

    /// The code that's being waited for, and for how many more seconds.
    pub fn pairing(&self) -> Option<(String, u64)> {
        let p: Pairing = serde_json::from_slice(&std::fs::read(self.0.join("pairing.json")).ok()?).ok()?;
        // A clock that was set back mustn't keep a code alive.
        let left = p.until.checked_sub(now()).filter(|l| (1..=PAIR_FOR.as_secs()).contains(l))?;
        Some((p.code, left))
    }

    pub fn stop_pairing(&self) {
        let _ = std::fs::remove_file(self.0.join("pairing.json"));
    }

    /// Lets a computer in once it has proved that it knows the code. Returns its key.
    pub fn accept(&self, name: &str, code: &str) -> Result<String> {
        let key = data_encoding::HEXLOWER.encode(&secure::random::<32>());
        self.update(|c| {
            // Checked again with the settings locked, so one code never lets two computers in.
            ensure!(self.pairing().is_some_and(|p| p.0 == code), "The code was already used");
            self.stop_pairing();
            let name: String = name.chars().filter(|c| !c.is_control()).take(60).collect();
            let base = if name.trim().is_empty() { "Computer" } else { name.trim() };
            let taken = |n: &str| c.computers.iter().any(|x| x.name == n);
            let name = std::iter::once(base.to_owned()).chain((2..).map(|n| format!("{base} {n}"))).find(|n| !taken(n)).unwrap_or_default();
            c.computers.push(Computer { name, key: key_sum(&key) });
            Ok(())
        })?;
        Ok(key)
    }
}

pub fn key_sum(key: &str) -> String {
    blake3::hash(key.as_bytes()).to_hex().to_string()
}

/// Without the prefix Windows puts before full paths.
pub fn shown(path: &Path) -> String {
    let s = path.display().to_string();
    match s.strip_prefix(r"\\?\UNC\") {
        Some(rest) => format!(r"\\{rest}"),
        None => s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned(),
    }
}

pub fn computer_name() -> String {
    let read = || -> Option<String> {
        if cfg!(windows) {
            return std::env::var("COMPUTERNAME").ok();
        }
        if cfg!(target_os = "linux") {
            return std::fs::read_to_string("/proc/sys/kernel/hostname").ok();
        }
        let out = std::process::Command::new("hostname").arg("-s").output().ok()?;
        String::from_utf8(out.stdout).ok()
    };
    read().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).unwrap_or_else(|| "Computer".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_get_their_own_names() {
        let t = tempfile::tempdir().unwrap();
        let h = Home(t.path().join("home"));
        for p in ["a/Docs", "b/Docs"] {
            std::fs::create_dir_all(t.path().join(p)).unwrap();
        }
        assert_eq!(h.add_folder(&t.path().join("a/Docs"), true).unwrap(), "Docs");
        assert_eq!(h.add_folder(&t.path().join("b/Docs"), false).unwrap(), "Docs 2");
        assert!(h.add_folder(&t.path().join("a/Docs"), false).is_err());
        assert!(h.add_folder(&t.path().join("nothing"), false).is_err());
        h.remove_folder("Docs").unwrap();
        assert_eq!(h.load().unwrap().folders.len(), 1);
    }

    #[test]
    fn a_code_works_once() {
        let t = tempfile::tempdir().unwrap();
        let h = Home(t.path().into());
        let code = h.start_pairing().unwrap();
        let key = h.accept("pc\n", &code).unwrap();
        assert!(h.accept("pc", &code).is_err());
        let c = h.load().unwrap();
        assert_eq!(c.computers, [Computer { name: "pc".into(), key: key_sum(&key) }]);
        assert!(!std::fs::read_to_string(h.file()).unwrap().contains(&key));
    }

    #[test]
    fn a_damaged_config_is_never_overwritten() {
        let t = tempfile::tempdir().unwrap();
        let h = Home(t.path().into());
        std::fs::write(h.file(), "{oops").unwrap();
        assert!(h.update(|_| Ok(())).is_err());
        assert_eq!(std::fs::read_to_string(h.file()).unwrap(), "{oops");
    }
}
