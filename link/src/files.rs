//! What files look like to TwinHold, and the careful ways of reading and replacing them. Shared by
//! the app and the devices it talks to.

use anyhow::{Context, Result, anyhow, bail};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// TwinHold's own folder on each side, holding old versions.
pub const OWN_DIR: &str = ".twinhold";
pub const TMP_PREFIX: &str = ".twinhold-tmp-";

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
    /// Unix permissions, or 0 where there are none.
    #[serde(skip)]
    pub mode: u32,
}

impl Entry {
    pub fn is_dir(&self) -> bool {
        self.kind == Kind::Dir
    }

    /// None for sockets and the like.
    pub fn from_meta(path: &Path, m: &fs::Metadata) -> Result<Option<Entry>> {
        let t = m.file_type();
        // On Windows this includes junctions, which also say they're folders.
        let kind = if t.is_symlink() {
            match fs::read_link(path)?.to_str() {
                Some(s) => Kind::Link(s.to_owned()),
                None => return Ok(None),
            }
        } else if t.is_file() {
            Kind::File
        } else if t.is_dir() {
            Kind::Dir
        } else {
            return Ok(None);
        };
        let size = if kind == Kind::File { m.len() } else { 0 };
        let (mtime, mode) = date_and_mode(m);
        Ok(Some(Entry { kind, size, mtime, mode }))
    }
}

#[cfg(unix)]
fn date_and_mode(m: &fs::Metadata) -> (i64, u32) {
    use std::os::unix::fs::MetadataExt;
    (m.mtime().saturating_mul(1_000_000_000).saturating_add(m.mtime_nsec()), m.mode() & 0o7777)
}

#[cfg(not(unix))]
fn date_and_mode(m: &fs::Metadata) -> (i64, u32) {
    let nanos = |d: Duration| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX);
    let mtime = m.modified().map_or(0, |t| t.duration_since(SystemTime::UNIX_EPOCH).map_or_else(|e| -nanos(e.duration()), nanos));
    (mtime, 0)
}

pub fn set_date(f: &fs::File, mtime: i64) -> std::io::Result<()> {
    let offset = Duration::from_nanos(mtime.unsigned_abs());
    f.set_modified(if mtime >= 0 { SystemTime::UNIX_EPOCH + offset } else { SystemTime::UNIX_EPOCH - offset })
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

/// Counters shared with whoever is watching a run.
#[derive(Default)]
pub struct Meter {
    pub cancel: AtomicBool,
    pub bytes: AtomicU64,
    pub seen: AtomicU64,
    /// Bytes per second for copies, 0 for no limit.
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

/// Which files a profile leaves alone.
pub struct Filter {
    rules: Gitignore,
    /// The patterns, one per line, in .gitignore syntax.
    pub exclude: String,
}

impl Filter {
    pub fn new(exclude: &str) -> Result<Filter> {
        let mut b = GitignoreBuilder::new("");
        for line in exclude.lines() {
            b.add_line(None, line).with_context(|| format!("\"{line}\" isn't a valid pattern"))?;
        }
        Ok(Filter { rules: b.build()?, exclude: exclude.to_owned() })
    }

    /// For a walk that skips excluded folders entirely.
    pub fn excluded(&self, path: &str, dir: bool) -> bool {
        let name = path.rsplit('/').next().unwrap_or(path);
        name == OWN_DIR || name.starts_with(TMP_PREFIX) || is_rclone_partial(name) || self.rules.matched(path, dir).is_ignore()
    }

    /// For a single path, such as one the watcher reports.
    pub fn ignores(&self, path: &str) -> bool {
        self.excluded_deep(path, false)
    }

    /// For a flat listing, where an excluded parent may not have been seen.
    pub fn excluded_deep(&self, path: &str, dir: bool) -> bool {
        self.excluded(path, dir) || path.match_indices('/').any(|(i, _)| self.excluded(&path[..i], true))
    }
}

/// Left behind when rclone is killed in the middle of a copy: `name.1a2b3c4d.partial`.
fn is_rclone_partial(name: &str) -> bool {
    name.strip_suffix(".partial")
        .and_then(|n| n.rsplit_once('.'))
        .is_some_and(|(_, hex)| hex.len() == 8 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Looks through a folder. Without `links`, links are left alone instead of listed.
pub fn scan(root: &Path, filter: &Filter, links: bool, meter: &Meter) -> Result<Scan> {
    let mut out = Scan::default();
    match fs::metadata(root) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => bail!("{} isn't a folder", root.display()),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Scan { missing: true, ..out }),
        Err(e) => return Err(e).with_context(|| format!("Can't open {}", root.display())),
    }
    // The top folder must be readable, or everything would look deleted.
    fs::read_dir(root).with_context(|| format!("Can't read {}", root.display()))?;
    walk(root, "", filter, links, meter, &mut out)?;
    Ok(out)
}

fn walk(root: &Path, rel: &str, filter: &Filter, links: bool, meter: &Meter, out: &mut Scan) -> Result<()> {
    meter.check()?;
    let list = match fs::read_dir(root.join(rel)) {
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
            Ok((false, Some(_))) if name.starts_with(TMP_PREFIX) => {
                if age(&full).is_some_and(|a| a.as_secs() > 86_400) {
                    out.stale.push(path);
                }
            }
            Ok((dir, _)) if filter.excluded(&path, dir) => {}
            Ok((_, Some(e))) if matches!(e.kind, Kind::Link(_)) && !links => {
                out.block(&path, "is a link, and links can only be copied between two plain folders on this computer")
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

/// How long ago a temporary file was made. Its change time on Unix, because a finished copy already
/// has the original's date.
fn age(path: &Path) -> Option<Duration> {
    let m = fs::symlink_metadata(path).ok()?;
    #[cfg(unix)]
    let then = SystemTime::UNIX_EPOCH + Duration::from_secs(std::os::unix::fs::MetadataExt::ctime(&m).try_into().ok()?);
    #[cfg(not(unix))]
    let then = m.created().ok()?;
    then.elapsed().ok()
}

pub fn join(a: &str, b: &str) -> String {
    if a.is_empty() { b.to_owned() } else { format!("{a}/{b}") }
}

/// The names of the files at the top of a folder. None if it doesn't exist.
pub fn top(root: &Path) -> Result<Option<Vec<String>>> {
    let list = match fs::read_dir(root) {
        Ok(l) => l,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("Can't read {}", root.display())),
    };
    let mut names = vec![];
    for e in list {
        let e = e?;
        if e.file_type()?.is_file() {
            names.extend(e.file_name().into_string().ok());
        }
    }
    Ok(Some(names))
}

/// None if there's nothing there.
pub fn stat(path: &Path) -> Result<Option<Entry>> {
    match fs::symlink_metadata(path) {
        Ok(m) => Entry::from_meta(path, &m)?.map(Some).context("has an unexpected file type"),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Removes a folder only if it's empty. False if something is still in it.
pub fn remove_dir(path: &Path) -> Result<bool> {
    match fs::remove_dir(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => Ok(false),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e.into()),
    }
}

/// `private` folders can only be opened by their owner.
pub fn make_dir(path: &Path, private: bool, parents: bool) -> std::io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(parents);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, if private { 0o700 } else { 0o777 });
    #[cfg(not(unix))]
    let _ = private;
    match b.create(path) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        r => r,
    }
}

/// Opens a file to read, but never through a link.
pub fn open(path: &Path) -> std::io::Result<fs::File> {
    // Windows has no safe way to say so while opening.
    #[cfg(not(unix))]
    if fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(std::io::Error::other("it's a link"));
    }
    let mut o = fs::OpenOptions::new();
    o.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut o, rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    o.open(path)
}

/// Creates a temporary file that nobody else can read yet.
pub fn create(path: &Path) -> std::io::Result<fs::File> {
    let mut o = fs::OpenOptions::new();
    o.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path)
}

/// Finishes a copy. Set-user-ID and similar bits aren't carried over, because the copy may have
/// another owner. Files from systems without permissions get the usual ones.
pub fn set_mode(f: &fs::File, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if mode == 0 { 0o644 } else { mode & 0o777 };
        let _ = f.set_permissions(fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = (f, mode);
}

/// The owner can always write, or files added to a folder that was read-only for a while could
/// never be copied.
pub fn set_dir_mode(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o777 | 0o700));
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
}

/// Makes `new` share the old file's data on the drive, so only what's different takes up space.
/// False where the drive can't.
pub fn clone_from(new: &fs::File, old: &fs::File) -> bool {
    #[cfg(target_os = "linux")]
    return rustix::fs::ioctl_ficlone(new, old).is_ok();
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (new, old);
        false
    }
}

const TURNED_UP: &str = "turned up at the destination while it was being copied, so it was left alone";

/// Renames a file without ever replacing one that has turned up in the meantime.
pub fn rename_new(from: &Path, to: &Path) -> Result<()> {
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    {
        use rustix::{fs::CWD, io::Errno};
        match rustix::fs::renameat_with(CWD, from, CWD, to, rustix::fs::RenameFlags::NOREPLACE) {
            Ok(()) => return Ok(()),
            Err(Errno::EXIST) => bail!(TURNED_UP),
            // Some filesystems, such as NFS, can't do this in one step.
            #[allow(unreachable_patterns, reason = "macOS has both, Linux only one")]
            Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP | Errno::NOTSUP) => {}
            Err(e) => return Err(e.into()),
        }
    }
    // A second name for the file can't take the place of another one either.
    #[cfg(windows)]
    match fs::hard_link(from, to) {
        Ok(()) => return Ok(fs::remove_file(from)?),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => bail!(TURNED_UP),
        // FAT drives don't have them.
        Err(_) => {}
    }
    if fs::symlink_metadata(to).is_ok() {
        bail!(TURNED_UP);
    }
    Ok(fs::rename(from, to)?)
}

pub fn tmp_name() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    // Two computers can be copying to the same folder.
    let id = ID.get_or_init(|| data_encoding::HEXLOWER.encode(&crate::secure::random::<6>()));
    format!("{TMP_PREFIX}{id}-{}", N.fetch_add(1, Ordering::Relaxed))
}

pub fn hash_file(path: &Path, meter: &Meter) -> Result<blake3::Hash> {
    let mut f = open(path)?;
    let mut hash = blake3::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        meter.check()?;
        match read_some(&mut f, &mut buf)? {
            0 => return Ok(hash.finalize()),
            n => hash.update(&buf[..n]),
        };
    }
}

pub fn read_some(f: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        match f.read(buf) {
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            r => return r,
        }
    }
}

/// Fills `buf` unless the file ends first.
pub fn read_full(f: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match read_some(f, &mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

/// Free space on the drive holding `path`, which doesn't have to exist yet.
pub fn free_space(path: &Path) -> Option<u64> {
    fs4::available_space(path.ancestors().find(|p| p.exists())?).ok()
}

/// The mount point holding `path`, unless it's the root filesystem. Only known on Linux.
pub fn mount_of(path: &Path) -> Option<PathBuf> {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_owned());
    let best = mounts().into_iter().map(|(m, _)| m).filter(|m| path.starts_with(m)).max_by_key(|m| m.as_os_str().len())?;
    (best != Path::new("/")).then_some(best)
}

/// Mount points and their options.
pub fn mounts() -> Vec<(PathBuf, String)> {
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let options = |l: &str| l.rsplit(' ').next().unwrap_or_default().to_owned();
    table.lines().filter_map(|l| Some((unescape(l.split(' ').nth(4)?), options(l)))).collect()
}

/// mountinfo writes spaces and other odd characters as octal, like `\040`.
fn unescape(s: &str) -> PathBuf {
    let b = s.as_bytes();
    let (mut out, mut i) = (vec![], 0);
    while i < b.len() {
        let code = (b[i] == b'\\').then(|| s.get(i + 1..i + 4)).flatten().and_then(|o| u8::from_str_radix(o, 8).ok());
        match code {
            Some(c) => {
                out.push(c);
                i += 4;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    #[cfg(unix)]
    return PathBuf::from(<std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(out));
    #[cfg(not(unix))]
    PathBuf::from(String::from_utf8_lossy(&out).into_owned())
}

/// Writes a file only its owner can read, replacing the old one in one step.
pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let dir = path.parent().context("There's no folder for this")?;
    make_dir(dir, true, true).with_context(|| format!("Couldn't create {}", dir.display()))?;
    let tmp = dir.join(tmp_name());
    let write = || -> Result<()> {
        let mut f = create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        Ok(fs::rename(&tmp, path)?)
    };
    write().with_context(|| format!("Couldn't save {}", path.display())).inspect_err(|_| drop(fs::remove_file(&tmp)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_gitignore_rules() {
        let f = Filter::new("*.tmp\n/build/\ncache/\n!keep.tmp").unwrap();
        assert!(f.excluded("a/b.tmp", false));
        assert!(!f.excluded("a/keep.tmp", false));
        assert!(f.excluded("build", true));
        assert!(!f.excluded("a/build", true));
        assert!(f.excluded_deep("x/cache/deep/file", false));
        assert!(f.excluded("sub/.twinhold", true));
        assert!(f.excluded("a.txt.0badcafe.partial", false));
        assert!(!f.excluded("my.partial", false));
    }

    #[test]
    fn renaming_never_replaces() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        fs::write(&a, "new").unwrap();
        fs::write(&b, "old").unwrap();
        assert!(rename_new(&a, &b).is_err());
        assert_eq!(fs::read(&b).unwrap(), b"old");
        fs::remove_file(&b).unwrap();
        rename_new(&a, &b).unwrap();
        assert_eq!((fs::read(&b).unwrap(), a.exists()), (b"new".to_vec(), false));
    }

    #[test]
    fn dates_survive_both_ways() {
        let t = tempfile::tempdir().unwrap();
        for want in [1_700_000_000_123_456_700, 0, -86_400_000_000_000] {
            let p = t.path().join("f");
            set_date(&fs::File::create(&p).unwrap(), want).unwrap();
            assert_eq!(stat(&p).unwrap().unwrap().mtime, want);
        }
    }

    #[test]
    fn unescapes_mount_points() {
        assert_eq!(unescape("/run/media/My\\040Disk"), PathBuf::from("/run/media/My Disk"));
    }
}
