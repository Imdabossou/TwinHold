//! One side of a profile: a local folder, a folder on another computer, or anything rclone can reach.

use crate::rclone::Rclone;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use twinhold_link::client::Folder;
use twinhold_link::files::{self, Filter, OWN_DIR};
pub use twinhold_link::files::{Entry, Kind, Meter, Scan, hash_file, rename_new, tmp_name};
use twinhold_link::wire::DELTA_FROM;

/// Same date, allowing for storage that rounds it (FAT to 2 s, many remotes to 1 s or 1 ms).
pub fn same_time(a: i64, b: i64) -> bool {
    let diff = a.abs_diff(b);
    diff < 1_000 || diff <= 2_000_000_000 && (a % 1_000_000 == 0 || b % 1_000_000 == 0)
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
    Device(Folder),
}

const READ_ONLY: &str = "A mailbox can't be changed";

impl Store {
    pub fn scan(&self, filter: &Filter, links: bool, meter: &Meter) -> Result<Scan> {
        let mut out = Scan::default();
        match self {
            Store::Local(root) => return files::scan(root, filter, links, meter),
            Store::Device(d) => return d.scan(filter, meter),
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
            Store::Local(root) => files::stat(&root.join(path)),
            Store::Device(d) => d.stat(path),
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
            Store::Device(d) => d.create_root(),
            Store::Remote { rc, fs } => rc.call("operations/mkdir", json!({ "fs": fs, "remote": "" })).map(drop),
            Store::Mail(_) => bail!(READ_ONLY),
        }
    }

    /// A folder with permissions to copy starts private, and gets them once it's filled.
    pub fn mkdir(&self, path: &str, private: bool) -> Result<()> {
        match self {
            Store::Local(root) => Ok(files::make_dir(&root.join(path), private, false)?),
            Store::Device(d) => d.mkdir(path, private),
            Store::Remote { rc, fs } => rc.call("operations/mkdir", json!({ "fs": fs, "remote": path })).map(drop),
            Store::Mail(_) => bail!(READ_ONLY),
        }
    }

    pub fn remove_file(&self, path: &str) -> Result<()> {
        match self {
            Store::Local(root) => Ok(fs::remove_file(root.join(path))?),
            Store::Device(d) => d.remove_file(path),
            Store::Remote { rc, fs } => rc.call("operations/deletefile", json!({ "fs": fs, "remote": path })).map(drop),
            Store::Mail(_) => bail!(READ_ONLY),
        }
    }

    /// Removes a folder only if it's empty. False if something is still in it.
    pub fn remove_dir(&self, path: &str) -> Result<bool> {
        match self {
            Store::Local(root) => files::remove_dir(&root.join(path)),
            Store::Device(d) => d.remove_dir(path),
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
                    files::make_dir(parent, to.starts_with(OWN_DIR), true)?;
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
            Store::Device(d) => d.rename(from, to, false),
            Store::Remote { rc, fs } => {
                rc.call("operations/movefile", json!({ "srcFs": fs, "srcRemote": from, "dstFs": fs, "dstRemote": to })).map(drop)
            }
            Store::Mail(_) => bail!(READ_ONLY),
        }
    }

    /// Everything under `dir`, unfiltered, with paths relative to it.
    pub fn list(&self, dir: &str) -> Result<Vec<(String, Entry)>> {
        match self {
            Store::Local(root) => Ok(files::scan(&root.join(dir), &Filter::new("")?, true, &Meter::default())?.entries.into_iter().collect()),
            Store::Device(d) => Ok(d.below(dir).scan(&Filter::new("")?, &Meter::default())?.entries.into_iter().collect()),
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
            Store::Local(root) => files::top(root),
            Store::Device(d) => d.top(),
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

    /// Whether checksums can be worked out without copying everything here.
    pub fn can_hash(&self) -> bool {
        matches!(self, Store::Local(_) | Store::Device(_))
    }

    pub fn hash(&self, path: &str, meter: &Meter) -> Result<blake3::Hash> {
        match self {
            Store::Local(root) => hash_file(&root.join(path), meter),
            Store::Device(d) => d.hash(path, meter),
            _ => bail!("can't be read without copying it"),
        }
    }

    pub fn free_space(&self) -> Option<u64> {
        match self {
            Store::Local(root) => files::free_space(root),
            Store::Device(d) => d.free_space().ok().flatten(),
            _ => None,
        }
    }

    /// Gives a finished folder its permissions, where there are any.
    pub fn set_dir_mode(&self, path: &str, mode: u32) {
        match self {
            Store::Local(root) => files::set_dir_mode(&root.join(path), mode),
            Store::Device(d) => drop(d.set_mode(path, mode)),
            _ => {}
        }
    }

    /// Waits until everything that was written is on the drive.
    pub fn flush(&self) -> Result<()> {
        match self {
            Store::Local(root) => match fs::File::open(root) {
                Ok(f) => Ok(rustix::fs::syncfs(&f)?),
                Err(_) => Ok(()),
            },
            Store::Device(d) => d.flush(),
            _ => Ok(()),
        }
    }

    fn rclone_fs(&self) -> Value {
        match self {
            Store::Local(root) => json!(root.display().to_string()),
            Store::Remote { fs, .. } => fs.clone(),
            Store::Mail(_) | Store::Device(_) => Value::Null,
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

#[derive(Clone, Copy, Default)]
pub struct How {
    /// Read the copy back and compare it.
    pub verify: bool,
    /// Start a large file's copy from the old one, where the drive can share data between files.
    pub delta: bool,
}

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
    // These can't be copied in one go, so the file is kept here for a moment.
    let relay = match (from, to) {
        (Store::Mail(_), _) => Some(crate::compare::Temp::new()?),
        // Files can be large, so not in memory.
        (Store::Remote { .. }, Store::Device(_)) | (Store::Device(_), Store::Remote { .. } | Store::Device(_)) => {
            Some(crate::compare::Temp::on_disk(entry.size)?)
        }
        _ => None,
    };
    if let Some(dir) = relay {
        let local = Store::Local(dir.0.clone());
        let quiet = Meter::default();
        if let Store::Mail(m) = from {
            m.save(path, &dir.0.join("file"))?;
        } else {
            let first = || copy((from, path), (&local, "file"), entry, How::default(), &quiet, false, &mut || Ok(()));
            stoppable(first, &quiet, meter)?;
        }
        let mut here = local.stat("file")?.context("couldn't be saved")?;
        if !matches!(from, Store::Mail(_)) {
            here.mode = entry.mode;
        }
        return copy((&local, "file"), (to, dest), &here, how, meter, replacing, displace);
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
        (Store::Device(d), Store::Local(b)) => {
            let dst = b.join(dest);
            let tmp = dst.with_file_name(tmp_name());
            let done = (|| {
                let hash = d.get(path, entry, &tmp, (replacing && how.delta).then_some(&dst), meter)?;
                if how.verify {
                    fs::File::open(&tmp)?.sync_all()?;
                    if hash_file(&tmp, meter)? != hash {
                        bail!("doesn't match the original after copying");
                    }
                }
                displace()?;
                if replacing { Ok(fs::rename(&tmp, &dst)?) } else { rename_new(&tmp, &dst) }
            })();
            if done.is_err() {
                let _ = fs::remove_file(&tmp);
            }
            return done;
        }
        (Store::Local(a), Store::Device(d)) => {
            let tmp = match dest.rsplit_once('/') {
                Some((dir, _)) => format!("{dir}/{}", tmp_name()),
                None => tmp_name(),
            };
            d.put(&a.join(path), entry, &tmp, (replacing && how.delta).then_some(dest), how.verify, meter)?;
            let done = displace().and_then(|()| d.rename(&tmp, dest, replacing));
            if done.is_err() {
                let _ = d.remove_file(&tmp);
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

/// Runs the first half of a copy that goes through here. Its bytes don't count as progress, so it
/// has a meter of its own, which still has to notice when the run is stopped.
fn stoppable(first: impl FnOnce() -> Result<()> + Send, own: &Meter, outer: &Meter) -> Result<()> {
    own.limit.store(outer.limit.load(Ordering::Relaxed), Ordering::Relaxed);
    std::thread::scope(|s| {
        let t = s.spawn(first);
        while !t.is_finished() {
            own.cancel.store(outer.cancel.load(Ordering::Relaxed), Ordering::Relaxed);
            std::thread::park_timeout(std::time::Duration::from_millis(5));
        }
        t.join().unwrap_or_else(|_| bail!("couldn't be copied"))
    })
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
    let mut input = files::open(src).context("can't be opened")?;
    let mut output = files::create(tmp).context("can't be created at the destination")?;
    let mut hash = blake3::Hasher::new();
    // The clone shares the old file's data on the drive, so the old version and the new file only
    // take up space for what's different.
    let cloned = how.delta && entry.size >= DELTA_FROM && old.and_then(|o| files::open(o).ok()).is_some_and(|o| files::clone_from(&output, &o));
    let mut there = vec![0u8; if cloned { PIECE } else { 0 }];
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0;
    loop {
        meter.check()?;
        let n = files::read_some(&mut input, &mut buf).context("can't be read")?;
        if n == 0 {
            break;
        }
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
    files::set_mode(&output, now.mode);
    files::set_date(&output, entry.mtime).context("can't have its date set")?;
    if how.verify {
        output.sync_all()?;
        drop(output);
        if hash_file(tmp, meter)? != hash.finalize() {
            bail!("doesn't match the original after copying");
        }
    }
    Ok(())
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
