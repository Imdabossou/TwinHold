//! One side of a profile: a local folder, or anything rclone can reach.

use crate::filter::{Filter, OWN_DIR, TMP_PREFIX};
use crate::rclone::Rclone;
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub enum Kind {
    File,
    Dir,
    Link(String),
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct Entry {
    pub kind: Kind,
    pub size: u64,
    /// Nanoseconds since 1970.
    pub mtime: i64,
    #[serde(skip)]
    pub mode: u32,
}

impl Entry {
    pub fn is_dir(&self) -> bool {
        self.kind == Kind::Dir
    }

    fn from_meta(path: &Path, m: &fs::Metadata) -> Result<Option<Entry>> {
        let t = m.file_type();
        let kind = if t.is_file() {
            Kind::File
        } else if t.is_dir() {
            Kind::Dir
        } else if t.is_symlink() {
            match fs::read_link(path)?.to_str() {
                Some(s) => Kind::Link(s.to_owned()),
                None => return Ok(None),
            }
        } else {
            return Ok(None);
        };
        let size = if kind == Kind::File { m.len() } else { 0 };
        Ok(Some(Entry { kind, size, mtime: m.mtime().saturating_mul(1_000_000_000).saturating_add(m.mtime_nsec()), mode: m.mode() & 0o7777 }))
    }
}

/// Same date, allowing for storage that rounds it (FAT to 2 s, many remotes to 1 s or 1 ms).
pub fn same_time(a: i64, b: i64) -> bool {
    let diff = a.abs_diff(b);
    diff < 1_000 || diff <= 2_000_000_000 && (a % 1_000_000 == 0 || b % 1_000_000 == 0)
}

#[derive(Serialize, Deserialize, Default, Debug, Clone)]
pub struct Scan {
    pub entries: BTreeMap<String, Entry>,
    /// Paths that exist but couldn't be read or can't be handled. Nothing at or below them is
    /// touched on either side, because their real state is unknown.
    pub blocked: BTreeSet<String>,
    pub warnings: Vec<String>,
    pub missing: bool,
    pub no_mtime: bool,
    /// Bucket storage can't hold empty folders, so a missing one means nothing.
    pub no_folders: bool,
    /// Temporary files from runs that were killed.
    pub stale: Vec<String>,
}

impl Scan {
    pub fn block(&mut self, path: &str, why: impl std::fmt::Display) {
        self.blocked.insert(path.to_owned());
        self.warnings.push(format!("{path}: {why}"));
    }
}

#[derive(Clone)]
pub enum Store {
    Local(PathBuf),
    Remote {
        rc: Arc<Rclone>,
        fs: Value,
    },
    /// Only ever the source.
    Mail(Arc<crate::mailbox::Mail>),
}

const READ_ONLY: &str = "A mailbox can't be changed";

/// Counters shared with whoever is watching a run.
#[derive(Default)]
pub struct Meter {
    pub cancel: AtomicBool,
    pub bytes: AtomicU64,
    pub seen: AtomicU64,
    /// Bytes per second for local copies, 0 for no limit.
    pub limit: AtomicU64,
    began: std::sync::OnceLock<std::time::Instant>,
}

impl Meter {
    /// Counts copied bytes, waiting if they went faster than the limit.
    pub fn copied(&self, n: u64) -> Result<()> {
        let began = self.began.get_or_init(std::time::Instant::now);
        let total = self.bytes.fetch_add(n, Ordering::Relaxed) + n;
        let limit = self.limit.load(Ordering::Relaxed);
        if limit == 0 {
            return Ok(());
        }
        loop {
            let ahead = total as f64 / limit as f64 - began.elapsed().as_secs_f64();
            if ahead <= 0.0 {
                return Ok(());
            }
            self.check()?;
            std::thread::sleep(Duration::from_secs_f64(ahead.min(0.25)));
        }
    }

    pub fn check(&self) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) { Err(anyhow!("Stopped")) } else { Ok(()) }
    }
}

impl Store {
    pub fn scan(&self, filter: &Filter, links: bool, meter: &Meter) -> Result<Scan> {
        let mut out = Scan::default();
        match self {
            Store::Local(root) => {
                match fs::metadata(root) {
                    Ok(m) if m.is_dir() => {}
                    Ok(_) => bail!("{} isn't a folder", root.display()),
                    Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Scan { missing: true, ..out }),
                    Err(e) => return Err(e).with_context(|| format!("Can't open {}", root.display())),
                }
                // The top folder must be readable, or everything would look deleted.
                fs::read_dir(root).with_context(|| format!("Can't read {}", root.display()))?;
                walk(root, "", filter, links, meter, &mut out)?;
            }
            Store::Remote { rc, fs } => {
                let info = rc.call("operations/fsinfo", json!({ "fs": fs }))?;
                // rclone reports a precision of about 100 years when there are no dates at all.
                out.no_mtime = info["Precision"].as_i64().is_none_or(|p| p > 60_000_000_000);
                out.no_folders = info["Features"]["CanHaveEmptyDirectories"].as_bool() == Some(false);
                for (path, entry) in match list_remote(rc, fs, "")? {
                    Some(l) => l,
                    None => return Ok(Scan { missing: true, ..out }),
                } {
                    meter.check()?;
                    meter.seen.fetch_add(1, Ordering::Relaxed);
                    let dir = entry.as_ref().is_some_and(Entry::is_dir);
                    if filter.excluded_deep(&path, dir) {
                        continue;
                    }
                    match entry {
                        Some(e) => {
                            if out.entries.insert(path.clone(), e).is_some() {
                                out.block(&path, "there are two items with this name");
                            }
                        }
                        None => out.block(&path, "can't be copied because the remote doesn't give its size"),
                    }
                }
            }
            Store::Mail(m) => m.scan(filter, meter, &mut out)?,
        }
        Ok(out)
    }

    /// None if there's nothing at `path`.
    pub fn stat(&self, path: &str) -> Result<Option<Entry>> {
        match self {
            Store::Local(root) => {
                let p = root.join(path);
                match fs::symlink_metadata(&p) {
                    Ok(m) => Entry::from_meta(&p, &m)?.map(Some).context("has an unexpected file type"),
                    Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(None),
                    Err(e) => Err(e.into()),
                }
            }
            Store::Remote { rc, fs } => {
                let item = &rc.call("operations/stat", json!({ "fs": fs, "remote": path }))?["item"];
                if item.is_null() { Ok(None) } else { parse_item(item).map(Some).context("has no known size") }
            }
            Store::Mail(m) => Ok(m.stat(path)),
        }
    }

    pub fn create_root(&self) -> Result<()> {
        match self {
            Store::Local(root) => fs::create_dir_all(root).with_context(|| format!("Couldn't create {}", root.display())),
            Store::Remote { rc, fs } => rc.call("operations/mkdir", json!({ "fs": fs, "remote": "" })).map(drop),
            Store::Mail(_) => bail!(READ_ONLY),
        }
    }

    /// A folder with permissions to copy starts private, and gets them once it's filled.
    pub fn mkdir(&self, path: &str, private: bool) -> Result<()> {
        match self {
            Store::Local(root) => match fs::DirBuilder::new().mode(if private { 0o700 } else { 0o777 }).create(root.join(path)) {
                Err(e) if e.kind() == ErrorKind::AlreadyExists && root.join(path).is_dir() => Ok(()),
                r => Ok(r?),
            },
            Store::Remote { rc, fs } => rc.call("operations/mkdir", json!({ "fs": fs, "remote": path })).map(drop),
            Store::Mail(_) => bail!(READ_ONLY),
        }
    }

    pub fn remove_file(&self, path: &str) -> Result<()> {
        match self {
            Store::Local(root) => Ok(fs::remove_file(root.join(path))?),
            Store::Remote { rc, fs } => rc.call("operations/deletefile", json!({ "fs": fs, "remote": path })).map(drop),
            Store::Mail(_) => bail!(READ_ONLY),
        }
    }

    /// Removes a folder only if it's empty. False if something is still in it.
    pub fn remove_dir(&self, path: &str) -> Result<bool> {
        match self {
            Store::Local(root) => match fs::remove_dir(root.join(path)) {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => Ok(false),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(true),
                Err(e) => Err(e.into()),
            },
            Store::Remote { rc, fs } => match rc.call("operations/rmdir", json!({ "fs": fs, "remote": path })) {
                Ok(_) => Ok(true),
                // Bucket storage has no real folders: they vanish with their last file.
                Err(e) if e.to_string().contains("directory not found") => Ok(true),
                Err(e) if e.to_string().contains("not empty") => Ok(false),
                Err(e) => Err(e),
            },
            Store::Mail(_) => bail!(READ_ONLY),
        }
    }

    /// Moves a file within this side, creating the folders above the new place.
    pub fn rename(&self, from: &str, to: &str) -> Result<()> {
        match self {
            Store::Local(root) => {
                let (a, b) = (root.join(from), root.join(to));
                if let Some(parent) = b.parent() {
                    let mode = if to.starts_with(OWN_DIR) { 0o700 } else { 0o777 };
                    fs::DirBuilder::new().recursive(true).mode(mode).create(parent)?;
                }
                match fs::rename(&a, &b) {
                    // A different drive mounted inside the folder.
                    Err(e) if e.kind() == ErrorKind::CrossesDevices => {
                        let entry = self.stat(from)?.context("is gone")?;
                        copy_local(&a, &b, &entry, How { verify: true, delta: false }, &Meter::default(), None)?;
                        Ok(fs::remove_file(&a)?)
                    }
                    r => Ok(r?),
                }
            }
            Store::Remote { rc, fs } => {
                rc.call("operations/movefile", json!({ "srcFs": fs, "srcRemote": from, "dstFs": fs, "dstRemote": to })).map(drop)
            }
            Store::Mail(_) => bail!(READ_ONLY),
        }
    }

    /// Everything under `dir`, unfiltered, with paths relative to it.
    pub fn list(&self, dir: &str) -> Result<Vec<(String, Entry)>> {
        match self {
            Store::Local(root) => {
                let mut scan = Scan::default();
                let base = root.join(dir);
                if base.is_dir() {
                    walk(
                        &base,
                        "",
                        &Filter::new(&crate::model::Profile { exclude: String::new(), ..Default::default() })?,
                        true,
                        &Meter::default(),
                        &mut scan,
                    )?;
                }
                Ok(scan.entries.into_iter().collect())
            }
            Store::Remote { rc, fs } => {
                let prefix = format!("{dir}/");
                let all = list_remote(rc, fs, dir)?.unwrap_or_default();
                Ok(all.into_iter().filter_map(|(p, e)| Some((p.strip_prefix(&prefix)?.to_owned(), e?))).collect())
            }
            Store::Mail(_) => Ok(vec![]),
        }
    }

    /// The names of the files at the top. None if this side doesn't exist.
    pub fn top(&self) -> Result<Option<Vec<String>>> {
        match self {
            Store::Local(root) => match fs::read_dir(root) {
                Ok(list) => {
                    let mut names = vec![];
                    for e in list {
                        let e = e?;
                        if e.file_type()?.is_file() {
                            names.extend(e.file_name().into_string().ok());
                        }
                    }
                    Ok(Some(names))
                }
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e).with_context(|| format!("Can't read {}", root.display())),
            },
            Store::Remote { rc, fs } => {
                match rc
                    .call("operations/list", json!({ "fs": fs, "remote": "", "opt": { "noMimeType": true, "noModTime": true, "filesOnly": true } }))
                {
                    Ok(v) => Ok(Some(v["list"].as_array().into_iter().flatten().filter_map(|i| i["Path"].as_str().map(str::to_owned)).collect())),
                    Err(e) if e.to_string().contains("directory not found") => Ok(None),
                    Err(e) => Err(e),
                }
            }
            Store::Mail(_) => bail!(READ_ONLY),
        }
    }

    fn rclone_fs(&self) -> Value {
        match self {
            Store::Local(root) => json!(root.display().to_string()),
            Store::Remote { fs, .. } => fs.clone(),
            Store::Mail(_) => Value::Null,
        }
    }
}

/// Whether the top of a remote has nothing in it, or doesn't exist.
pub fn is_empty(rc: &Rclone, fs: &Value) -> Result<bool> {
    match rc.call("operations/list", json!({ "fs": fs, "remote": "", "opt": { "noMimeType": true, "noModTime": true } })) {
        Ok(v) => Ok(v["list"].as_array().is_none_or(Vec::is_empty)),
        Err(e) if e.to_string().contains("directory not found") => Ok(true),
        Err(e) => Err(e),
    }
}

/// Paths with what's there; no entry means the size isn't known.
type Listing = Vec<(String, Option<Entry>)>;

/// None if the folder doesn't exist.
fn list_remote(rc: &Rclone, fs: &Value, dir: &str) -> Result<Option<Listing>> {
    match rc.call("operations/list", json!({ "fs": fs, "remote": dir, "opt": { "recurse": true, "noMimeType": true } })) {
        Ok(v) => {
            let items = v["list"].as_array().cloned().unwrap_or_default();
            Ok(Some(items.iter().filter_map(|i| Some((i["Path"].as_str()?.to_owned(), parse_item(i)))).collect()))
        }
        Err(e) if e.to_string().contains("directory not found") => Ok(None),
        Err(e) => Err(e),
    }
}

fn parse_item(i: &Value) -> Option<Entry> {
    let dir = i["IsDir"].as_bool().unwrap_or(false);
    let size = i["Size"].as_i64().unwrap_or(-1);
    if !dir && size < 0 {
        return None;
    }
    let mtime = i["ModTime"].as_str().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).and_then(|t| t.timestamp_nanos_opt()).unwrap_or(0);
    Some(Entry { kind: if dir { Kind::Dir } else { Kind::File }, size: if dir { 0 } else { size as u64 }, mtime, mode: 0 })
}

fn walk(root: &Path, rel: &str, filter: &Filter, links: bool, meter: &Meter, out: &mut Scan) -> Result<()> {
    meter.check()?;
    let dir = root.join(rel);
    let list = match fs::read_dir(&dir) {
        Ok(l) => l,
        Err(e) => {
            out.block(rel, format!("can't be read ({e})"));
            return Ok(());
        }
    };
    for item in list {
        let item = match item {
            Ok(i) => i,
            Err(e) => {
                out.block(rel, format!("can't be read completely ({e})"));
                return Ok(());
            }
        };
        let name = item.file_name();
        let Some(name) = name.to_str() else {
            let shown = name.to_string_lossy();
            out.warnings.push(format!("{}: left out because its name isn't valid UTF-8", join(rel, &shown)));
            continue;
        };
        let path = join(rel, name);
        meter.seen.fetch_add(1, Ordering::Relaxed);
        let full = item.path();
        let entry = fs::symlink_metadata(&full).map_err(anyhow::Error::from).and_then(|m| Ok((m.is_dir(), Entry::from_meta(&full, &m)?)));
        match entry {
            Ok((false, Some(e))) if name.starts_with(TMP_PREFIX) => {
                // The change time, because a finished copy already has the original's date.
                let age = fs::symlink_metadata(&full).map_or(0, |m| chrono::Utc::now().timestamp() - m.ctime());
                if !e.is_dir() && age > 86_400 {
                    out.stale.push(path);
                }
            }
            Ok((dir, _)) if filter.excluded(&path, dir) => {}
            Ok((_, Some(e))) if matches!(e.kind, Kind::Link(_)) && !links => {
                out.block(&path, "links can't be copied to a remote or encrypted folder")
            }
            Ok((_, Some(e))) => {
                let dir = e.is_dir();
                out.entries.insert(path.clone(), e);
                if dir {
                    walk(root, &path, filter, links, meter, out)?;
                }
            }
            Ok((_, None)) => out.block(&path, "isn't a normal file, so it's left out"),
            Err(e) => out.block(&path, format!("can't be read ({e})")),
        }
    }
    Ok(())
}

fn join(a: &str, b: &str) -> String {
    if a.is_empty() { b.to_owned() } else { format!("{a}/{b}") }
}

#[derive(Clone, Copy, Default)]
pub struct How {
    /// Read the copy back and compare it.
    pub verify: bool,
    /// Start a large file's copy from the old one, where the drive can share data between files.
    pub delta: bool,
}

/// Smaller files aren't worth comparing piece by piece.
const DELTA_FROM: u64 = 4 << 20;
const PIECE: usize = 64 << 10;

/// Copies `path` between sides. `replacing` says whether a file is expected at the destination, and
/// `displace` moves it away, once the new copy is safely there if possible.
pub fn copy(
    (from, path): (&Store, &str),
    (to, dest): (&Store, &str),
    entry: &Entry,
    how: How,
    meter: &Meter,
    replacing: bool,
    displace: &mut dyn FnMut() -> Result<()>,
) -> Result<()> {
    if let Store::Mail(m) = from {
        let dir = crate::compare::Temp::new()?;
        m.save(path, &dir.0.join("file"))?;
        let local = Store::Local(dir.0.clone());
        let entry = local.stat("file")?.context("couldn't be saved")?;
        return copy((&local, "file"), (to, dest), &entry, how, meter, replacing, displace);
    }
    let rc = match (from, to) {
        (Store::Local(a), Store::Local(b)) => {
            let (src, dst) = (a.join(path), b.join(dest));
            let tmp = dst.with_file_name(tmp_name());
            let done = (|| {
                copy_local(&src, &tmp, entry, how, meter, replacing.then_some(&dst))?;
                displace()?;
                if replacing { Ok(fs::rename(&tmp, &dst)?) } else { rename_new(&tmp, &dst) }
            })();
            if done.is_err() {
                let _ = fs::remove_file(&tmp);
            }
            return done;
        }
        (Store::Remote { rc, .. }, _) | (_, Store::Remote { rc, .. }) => rc,
        _ => bail!(READ_ONLY),
    };
    meter.check()?;
    displace()?;
    // rclone uploads under a temporary name where it can, and checks size and checksum itself.
    rc.call("operations/copyfile", json!({ "srcFs": from.rclone_fs(), "srcRemote": path, "dstFs": to.rclone_fs(), "dstRemote": dest }))?;
    meter.bytes.fetch_add(entry.size, Ordering::Relaxed);
    let there = to.stat(dest)?.context("wasn't there after copying")?;
    if there.size != entry.size {
        bail!("has the wrong size after copying");
    }
    Ok(())
}

/// Renames without ever replacing a file that has turned up in the meantime.
pub fn rename_new(from: &Path, to: &Path) -> Result<()> {
    use rustix::{fs::CWD, io::Errno};
    match rustix::fs::renameat_with(CWD, from, CWD, to, rustix::fs::RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        Err(Errno::EXIST) => bail!("turned up at the destination while it was being copied, so it was left alone"),
        // Some filesystems, such as NFS, can't do this in one step.
        Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {
            if fs::symlink_metadata(to).is_ok() {
                bail!("turned up at the destination while it was being copied, so it was left alone");
            }
            Ok(fs::rename(from, to)?)
        }
        Err(e) => Err(e.into()),
    }
}

pub fn tmp_name() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    format!("{TMP_PREFIX}{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed))
}

/// `old` is the file the copy will replace.
fn copy_local(src: &Path, tmp: &Path, entry: &Entry, how: How, meter: &Meter, old: Option<&Path>) -> Result<()> {
    if let Kind::Link(target) = &entry.kind {
        std::os::unix::fs::symlink(target, tmp)?;
        let time = rustix::fs::Timespec { tv_sec: entry.mtime.div_euclid(1_000_000_000), tv_nsec: entry.mtime.rem_euclid(1_000_000_000) as _ };
        let times = rustix::fs::Timestamps { last_access: time, last_modification: time };
        let _ = rustix::fs::utimensat(rustix::fs::CWD, tmp, &times, rustix::fs::AtFlags::SYMLINK_NOFOLLOW);
        return Ok(());
    }
    let nofollow = rustix::fs::OFlags::NOFOLLOW.bits() as i32;
    let mut input = fs::OpenOptions::new().read(true).custom_flags(nofollow).open(src).context("can't be opened")?;
    let mut output =
        fs::OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(tmp).context("can't be created at the destination")?;
    let mut hash = blake3::Hasher::new();
    // The clone shares the old file's data on the drive, so the old version and the new file only
    // take up space for what's different.
    let clone = |old: &Path| {
        let old = fs::OpenOptions::new().read(true).custom_flags(nofollow).open(old)?;
        Ok::<(), std::io::Error>(rustix::fs::ioctl_ficlone(&output, &old)?)
    };
    let cloned = how.delta && entry.size >= DELTA_FROM && old.is_some_and(|o| clone(o).is_ok());
    let mut there = vec![0u8; if cloned { PIECE } else { 0 }];
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0;
    loop {
        meter.check()?;
        let n = match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e).context("can't be read"),
        };
        if cloned {
            for (k, piece) in buf[..n].chunks(PIECE).enumerate() {
                let at = total + (k * PIECE) as u64;
                let same = output.read_exact_at(&mut there[..piece.len()], at).is_ok() && there[..piece.len()] == *piece;
                if !same {
                    output.write_all_at(piece, at).context("can't be written")?;
                }
            }
        } else {
            output.write_all(&buf[..n]).context("can't be written")?;
        }
        if how.verify {
            hash.update(&buf[..n]);
        }
        total += n as u64;
        meter.copied(n as u64)?;
    }
    if cloned {
        output.set_len(total)?;
    }
    let now = Entry::from_meta(src, &input.metadata()?)?.context("has an unexpected file type")?;
    if total != entry.size || now.size != entry.size || now.mtime != entry.mtime {
        bail!("changed while it was being copied. The next run will pick it up");
    }
    for name in xattr::list(src).into_iter().flatten().filter(|n| n.to_string_lossy().starts_with("user.")) {
        if let Ok(Some(value)) = xattr::get(src, &name) {
            let _ = xattr::set(tmp, &name, &value);
        }
    }
    // Set-user-ID and similar bits aren't carried over, because the copy may have another owner.
    let _ = output.set_permissions(fs::Permissions::from_mode(now.mode & 0o777));
    let time = SystemTime::UNIX_EPOCH;
    let offset = Duration::from_nanos(entry.mtime.unsigned_abs());
    output.set_modified(if entry.mtime >= 0 { time + offset } else { time - offset }).context("can't have its date set")?;
    if how.verify {
        output.sync_all()?;
        drop(output);
        if hash_file(tmp, meter)? != hash.finalize() {
            bail!("doesn't match the original after copying");
        }
    }
    Ok(())
}

pub fn hash_file(path: &Path, meter: &Meter) -> Result<blake3::Hash> {
    let mut f = fs::File::open(path)?;
    let mut hash = blake3::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        meter.check()?;
        match f.read(&mut buf) {
            Ok(0) => return Ok(hash.finalize()),
            Ok(n) => hash.update(&buf[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_that_turns_up_during_a_copy_survives() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (Store::Local(t.path().join("a")), Store::Local(t.path().join("b")));
        a.create_root().unwrap();
        b.create_root().unwrap();
        fs::write(t.path().join("a/x"), "copy").unwrap();
        let entry = a.stat("x").unwrap().unwrap();
        // `displace` runs after the data is copied, which is when the other file appears.
        let mut appear = || Ok(fs::write(t.path().join("b/x"), "precious")?);
        assert!(copy((&a, "x"), (&b, "x"), &entry, How::default(), &Meter::default(), false, &mut appear).is_err());
        assert_eq!(fs::read_to_string(t.path().join("b/x")).unwrap(), "precious");
        assert_eq!(fs::read_dir(t.path().join("b")).unwrap().count(), 1, "no temporary file left");
    }

    #[test]
    fn dates_allow_for_rounding_only() {
        let t = 1_700_000_000_123_456_789;
        assert!(same_time(t, t));
        assert!(same_time(t, 1_700_000_000_000_000_000), "whole seconds");
        assert!(same_time(t, 1_700_000_000_123_456_700), "NTFS");
        assert!(!same_time(t, t + 1_500_000_001), "both precise");
        assert!(!same_time(t, 1_700_000_003_000_000_000));
    }
}
