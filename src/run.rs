//! Scans, plans and carries out runs, and restores old versions.

use crate::devices;
use crate::mailbox::Mail;
use crate::model::{Dirs, Email, Location, Mode, Profile, mount_of, write_private};
use crate::plan::{self, Action, Item, Side, State, same_meta, within};
use crate::rclone::Rclone;
use crate::snapshot::{self, Snapshot};
use crate::store::{self, Entry, How, Kind, Meter, Scan, Store};
use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use twinhold_link::client::Lost;
use twinhold_link::files::{Filter, OWN_DIR, TMP_PREFIX};

pub const BUSY: &str = "This profile is already running.";
const WORKERS: usize = 4;
const KEEP_LOGS: usize = 100;
const STAMP: &str = "%Y%m%d-%H%M%S-%3f";

/// What a run is doing right now, for the window and the command line to show.
#[derive(Default)]
pub struct Progress {
    pub meter: Meter,
    stage: Mutex<String>,
    pub done: AtomicUsize,
    pub total: AtomicUsize,
    pub total_bytes: std::sync::atomic::AtomicU64,
}

impl Progress {
    fn stage(&self, s: &str) {
        *self.stage.lock().unwrap() = s.to_owned();
    }
    pub fn stage_name(&self) -> String {
        self.stage.lock().unwrap().clone()
    }
}

pub struct Stores {
    pub left: Store,
    pub right: Store,
}

impl Stores {
    pub fn open(dirs: &Dirs, p: &Profile) -> Result<Stores> {
        p.validate()?;
        for loc in [&p.left, &p.right] {
            check_mounted(loc)?;
        }
        let rc = if p.remote_engine() { Some(Arc::new(Rclone::start()?)) } else { None };
        let open = |l: &Location| -> Result<Store> {
            if l.is_mailbox() {
                return Ok(Store::Mail(Arc::new(Mail::open(dirs, &l.path)?)));
            }
            if l.is_device() {
                return Ok(Store::Device(devices::open(dirs, &l.path)?));
            }
            match (l.local(), &rc) {
                (Some(path), _) => Ok(Store::Local(path)),
                (None, Some(rc)) => Ok(Store::Remote { rc: rc.clone(), fs: json!(l.path.trim()) }),
                (None, None) => bail!("This kind of folder can't be used here"),
            }
        };
        let Some(rc) = &rc else { return Ok(Stores { left: open(&p.left)?, right: open(&p.right)? }) };
        if p.speed_limit > 0 {
            rc.call("core/bwlimit", json!({ "rate": format!("{}B", u64::from(p.speed_limit) * 1000) }))?;
        }
        if p.mode == Mode::Archive {
            return Ok(Stores { left: open(&p.left)?, right: open(&p.right)? });
        }
        let right = if p.encrypt {
            let password = dirs.encryption_password(p)?;
            let under = p.right.local().map_or_else(|| p.right.path.trim().to_owned(), |l| l.display().to_string());
            let fs = json!({ "type": "crypt", "remote": under, "password": rc.obscure(&password)?, "_root": "" });
            // rclone leaves out names it can't decrypt, so with a wrong password a full backup
            // would look empty and get a second copy mixed in.
            if !store::is_empty(rc, &json!(under))? && store::is_empty(rc, &fs)? {
                bail!("{} has files in it, but none can be read with this password. Check the password, or choose an empty folder.", p.right.path);
            }
            Store::Remote { fs, rc: rc.clone() }
        } else {
            open(&p.right)?
        };
        // Compression goes on the outside, because encrypted data doesn't compress.
        let right = match right {
            Store::Remote { fs, rc } if p.compress => Store::Remote { fs: compressed(&fs), rc },
            Store::Local(path) if p.compress => Store::Remote { fs: compressed(&json!(path.display().to_string())), rc: rc.clone() },
            other => other,
        };
        Ok(Stores { left: open(&p.left)?, right })
    }

    pub fn side(&self, s: Side) -> &Store {
        match s {
            Side::Left => &self.left,
            Side::Right => &self.right,
        }
    }
}

/// rclone's compressing layer around another remote.
fn compressed(under: &serde_json::Value) -> serde_json::Value {
    let quote = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let remote = match under {
        serde_json::Value::Object(o) => {
            let get = |k: &str| o[k].as_str().unwrap_or_default();
            format!(":crypt,remote={},password={}:", quote(get("remote")), quote(get("password")))
        }
        v => v.as_str().unwrap_or_default().to_owned(),
    };
    json!({ "type": "compress", "remote": remote, "mode": "zstd", "_root": "" })
}

fn check_mounted(loc: &Location) -> Result<()> {
    if let (Some(path), Some(mount)) = (loc.local(), &loc.mount) {
        // An automounted drive only appears once something looks at it.
        let _ = std::fs::metadata(&path);
        if mount_of(&path).is_none_or(|m| !m.starts_with(mount)) {
            bail!("The drive for {} isn't mounted at {}.", path.display(), mount.display());
        }
    }
    Ok(())
}

/// The result of a preview, ready to be carried out.
pub struct Prepared {
    pub profile: Profile,
    pub stores: Stores,
    pub left: Scan,
    pub right: Scan,
    pub items: Vec<Item>,
    pub same: Vec<String>,
    pub warnings: Vec<String>,
    pub restore: bool,
    state: State,
    /// When the destination was last really looked through, if this plan relies on that.
    fast: Option<i64>,
    /// The left side is in here. Kept until the run is over.
    _snapshot: Option<Snapshot>,
}

impl Prepared {
    pub fn alarm(&self) -> Option<String> {
        plan::alarm(&self.items, &self.left, &self.right, self.profile.max_change_percent)
    }
}

#[derive(Serialize, Deserialize, Default, PartialEq)]
struct Saved {
    left: String,
    right: String,
    files: State,
}

/// The encrypted, compressed and plain views of one folder are different places.
fn right_key(p: &Profile) -> String {
    format!("{}{}{}", if p.compress { "compressed " } else { "" }, if p.encrypt { "encrypted " } else { "" }, p.right.path)
}

/// The destination as the last run left it.
#[derive(Serialize, Deserialize)]
struct Fast {
    key: String,
    scanned: i64,
    right: Scan,
}

/// Fast backups still look through the destination once a week, to notice changes made there.
const RESCAN_DAYS: i64 = 7;

fn fast_key(p: &Profile) -> String {
    format!("{}\n{}\n{:?}", ran_key(p), p.exclude, p.mode)
}

fn load_fast(dirs: &Dirs, p: &Profile, stores: &Stores) -> Option<Fast> {
    if !p.remembers() {
        return None;
    }
    let f: Fast = serde_json::from_slice(&std::fs::read(dirs.fast(&p.id)).ok()?).ok()?;
    let age = Local::now().timestamp() - f.scanned;
    let there = match &stores.right {
        Store::Local(root) => root.is_dir(),
        Store::Remote { rc, fs } => !store::is_empty(rc, fs).ok()?,
        Store::Device(d) => d.stat("").ok()?.is_some(),
        Store::Mail(_) => false,
    };
    (there && f.key == fast_key(p) && (0..RESCAN_DAYS * 86_400).contains(&age)).then_some(f)
}

fn ran_key(p: &Profile) -> String {
    format!("{}\n{}", p.left.path, right_key(p))
}

fn load_state(dirs: &Dirs, p: &Profile) -> Result<State> {
    let path = dirs.sync_state(&p.id);
    let saved: Saved = match std::fs::read(&path) {
        Ok(b) => serde_json::from_slice(&b).with_context(|| format!("{} is damaged. Delete it to start this sync afresh", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(State::new()),
        Err(e) => return Err(e).with_context(|| format!("Can't read {}", path.display())),
    };
    // Pointing a profile at another folder starts afresh, or its files would all look deleted.
    Ok(if saved.left == p.left.path && saved.right == right_key(p) { saved.files } else { State::new() })
}

pub fn prepare(dirs: &Dirs, p: &Profile, restore: bool, pr: &Progress) -> Result<Prepared> {
    let p = &p.expanded();
    if restore && p.mode == Mode::Archive {
        bail!("Open the archive with any program for zip files to get things back from it.");
    }
    if restore && p.left.is_mailbox() {
        bail!("Messages can't be put back into the mailbox. Any mail program can open the .eml files.");
    }
    pr.stage("Connecting");
    let mut stores = Stores::open(dirs, p)?;
    let filter = Filter::new(&p.exclude)?;
    let mut held = None;
    if let (Store::Local(source), true, false) = (&stores.left, p.snapshot && p.mode != Mode::Sync, restore) {
        pr.stage("Making a snapshot");
        let (s, inside) = Snapshot::take(source)?;
        (held, stores.left) = (Some(s), Store::Local(inside));
    }
    pr.stage("Looking through both folders");
    let links = p.mode == Mode::Archive || !p.remote_engine() && !p.left.is_device() && !p.right.is_device();
    let remembered = if restore { None } else { load_fast(dirs, p, &stores) };
    let fast = remembered.as_ref().map(|f| f.scanned);
    let (left, right) = std::thread::scope(|s| {
        let l = s.spawn(|| stores.left.scan(&filter, links, &pr.meter).with_context(|| p.left.path.clone()));
        let r = match remembered {
            Some(f) => Ok(f.right),
            // Only the files in the newest archive matter, not what else is in that folder.
            None if p.mode == Mode::Archive => stores.right.top().map(|t| Scan { missing: t.is_none(), ..Scan::default() }),
            None => stores.right.scan(&filter, links, &pr.meter).with_context(|| p.right.path.clone()),
        };
        (l.join().unwrap_or_else(|_| Err(anyhow!("The scan failed"))), r)
    });
    let (mut left, right) = (left?, right?);
    if held.is_some()
        && let Store::Local(root) = &stores.left
    {
        use std::os::unix::fs::MetadataExt;
        let hole = |path: &&String| std::fs::symlink_metadata(root.join(path)).is_ok_and(|m| m.ino() == snapshot::HOLE);
        let holes: Vec<String> = left.entries.iter().filter(|(_, e)| e.is_dir()).map(|(path, _)| path).filter(hole).cloned().collect();
        holes.iter().for_each(|h| left.block(h, "is a separate subvolume, which the snapshot leaves out"));
    }
    if p.left.is_mailbox() {
        // Messages never change, and servers round their sizes, so one that's there is the same.
        for (path, e) in left.entries.iter_mut().filter(|(_, e)| !e.is_dir()) {
            if let Some(r) = right.entries.get(path).filter(|r| !r.is_dir()) {
                e.clone_from(r);
            }
        }
    }
    let state = if p.mode == Mode::Sync && !restore { load_state(dirs, p)? } else { State::new() };

    let (from, to, dest) = if restore { (&right, &left, &p.left) } else { (&left, &right, &p.right) };
    if from.missing {
        bail!("{} doesn't exist.", if restore { &p.right.path } else { &p.left.path });
    }
    let ran_before = std::fs::read_to_string(dirs.ran(&p.id)).is_ok_and(|s| s == ran_key(p));
    if to.missing && ran_before && !restore {
        bail!("{} has gone since the last run. If that was on purpose, create the folder again and then run this.", dest.path);
    }
    if p.mode == Mode::Sync && !restore && (left.no_mtime || right.no_mtime) {
        bail!("This remote doesn't store file dates, so a two-way sync can't tell which file changed. Use Backup or Mirror with it.");
    }

    let content = compare_contents(p, &stores, &left, &right, pr)?;
    pr.stage("Comparing");
    let mut made = plan::make(&plan::Input { profile: p, left: &left, right: &right, state: &state, content: &content, restore });
    if stores.left.can_hash() && stores.right.can_hash() && p.detect_moves && !restore {
        plan::find_moves(&mut made.items, &|side, old, new| {
            let hash = |s: Side, path: &str| stores.side(s).hash(path, &pr.meter).ok();
            hash(side.other(), new).is_some_and(|h| hash(side, old) == Some(h))
        });
        pr.meter.check()?;
    }
    if p.mode == Mode::Archive && unchanged(dirs, p, &stores.right, &left)? {
        made.same = std::mem::take(&mut made.items).into_iter().map(|i| i.path).collect();
    }
    let printed = if restore { vec![] } else { crate::script::apply(&p.script, &mut made.items)? };
    let mut warnings: Vec<String> =
        left.warnings.iter().map(|w| format!("Left: {w}")).chain(right.warnings.iter().map(|w| format!("Right: {w}"))).collect();
    warnings.extend(made.notes);
    warnings.extend(printed);
    if left.no_mtime || right.no_mtime {
        warnings.push("This remote doesn't store file dates, so a change that keeps a file's size won't be noticed.".into());
    }
    Ok(Prepared { profile: p.clone(), stores, left, right, items: made.items, same: made.same, warnings, restore, state, fast, _snapshot: held })
}

/// Whether this was already asked in the last day.
fn told_today(dirs: &Dirs) -> bool {
    let path = dirs.state.join("drive-warning");
    let recent = std::fs::metadata(&path).and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|e| e.as_secs() < 86_400));
    if !recent {
        let _ = write_private(&path, b"");
    }
    recent
}

/// Identifies what an archive would hold.
fn fingerprint(p: &Profile, left: &Scan) -> Result<String> {
    let all = serde_json::to_vec(&(ran_key(p), &p.exclude, p.max_size_mb, &p.script, p.encrypt, &left.entries))?;
    Ok(blake3::hash(&all).to_hex().to_string())
}

/// The archives this profile made, oldest first.
fn archives(p: &Profile, right: &Store) -> Result<Vec<(String, DateTime<Local>)>> {
    let when = |name: &str| {
        let stamp = name.strip_prefix(&p.id)?.strip_prefix('-')?.strip_suffix(".zip")?;
        Local.from_local_datetime(&NaiveDateTime::parse_from_str(stamp, STAMP).ok()?).earliest()
    };
    let mut all: Vec<_> = right.top()?.unwrap_or_default().into_iter().filter_map(|n| Some((n.clone(), when(&n)?))).collect();
    all.sort();
    Ok(all)
}

/// Whether the newest archive already holds all of this.
fn unchanged(dirs: &Dirs, p: &Profile, right: &Store, left: &Scan) -> Result<bool> {
    let saved = std::fs::read_to_string(dirs.archived(&p.id)).unwrap_or_default();
    let Some((print, name)) = saved.split_once('\n') else { return Ok(false) };
    Ok(print == fingerprint(p, left)? && archives(p, right)?.iter().any(|(n, _)| n == name))
}

/// Makes a new archive, then removes the ones beyond the profile's limits.
fn archive(dirs: &Dirs, pre: &Prepared, pr: &Progress, report: &mut Report) -> Result<()> {
    let (p, right) = (&pre.profile, &pre.stores.right);
    let Store::Local(source) = &pre.stores.left else { bail!("Only a folder on this computer can be archived.") };
    let items: Vec<&Item> = pre.items.iter().filter(|i| matches!(i.action, Action::Copy(_))).collect();
    if items.is_empty() {
        return Ok(());
    }
    let password = if p.encrypt { Some(dirs.encryption_password(p)?) } else { None };
    if pre.right.missing {
        right.create_root()?;
    }
    let files = items.iter().filter(|i| !i.is_dir()).count();
    pr.stage("Writing the archive");
    pr.meter.bytes.store(0, Ordering::Relaxed);
    pr.total.store(items.len(), Ordering::Relaxed);
    pr.total_bytes.store(items.iter().map(|i| i.bytes()).sum(), Ordering::Relaxed);
    let name = format!("{}-{}.zip", p.id, Local::now().format(STAMP));
    // Beside the finished one, or in TwinHold's own folder before being sent off.
    let folder = if let Store::Local(root) = right { root.clone() } else { dirs.state.join("archives") };
    std::fs::create_dir_all(&folder)?;
    // Left behind by runs that were killed.
    for e in std::fs::read_dir(&folder)?.flatten().filter(|e| e.file_name().to_string_lossy().starts_with(TMP_PREFIX)) {
        let old = e.metadata().ok().filter(|m| m.is_file()).and_then(|m| m.modified().ok()?.elapsed().ok()).is_some_and(|t| t.as_secs() > 86_400);
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
    let tmp = folder.join(store::tmp_name());
    let mut make = || -> Result<(u64, bool)> {
        let (inside, problems) = crate::archive::write(source, &items, &tmp, password.as_deref(), &pr.meter, &pr.done)?;
        if p.verify {
            pr.stage("Reading the archive back");
            crate::archive::check(&tmp, inside, password.as_deref(), &pr.meter)?;
        }
        let whole = problems.is_empty();
        report.errors.extend(problems);
        let size = std::fs::metadata(&tmp)?.len();
        match right {
            Store::Local(root) => store::rename_new(&tmp, &root.join(&name))?,
            _ => {
                pr.stage("Sending the archive");
                let (from, file) = (Store::Local(folder.clone()), tmp.file_name().unwrap_or_default().to_string_lossy().into_owned());
                let entry = from.stat(&file)?.context("The archive is gone")?;
                store::copy((&from, &file), (right, &name), &entry, How::default(), &Meter::default(), false, &mut || Ok(()))?;
            }
        }
        Ok((size, whole))
    };
    let made = make();
    let _ = std::fs::remove_file(&tmp);
    let (size, mut whole) = made?;
    (report.copied, report.bytes) = (files, size);
    report.actions.push(format!("→ {name}"));
    report.actions.extend(items.iter().map(|i| format!("+ {}", i.path)));
    write_private(&dirs.ran(&p.id), ran_key(p).as_bytes())?;
    if pre.items.iter().any(|i| i.action != i.planned) {
        whole = false;
        report.warnings.push("Some files were left out by hand, so the next run makes a complete archive.".into());
    }
    if pre.left.blocked.iter().any(|b| source.join(b).is_dir()) {
        whole = false;
        report.warnings.push("Older archives were kept, because some folders couldn't be read. If that's normal, leave those folders out.".into());
    }
    // Otherwise the next run tries again, and no older archive is removed for this one.
    if !whole {
        let _ = std::fs::remove_file(dirs.archived(&p.id));
        return Ok(());
    }
    write_private(&dirs.archived(&p.id), format!("{}\n{name}", fingerprint(p, &pre.left)?).as_bytes())?;
    if p.versions {
        let all = archives(p, right)?;
        // The new one may not be the last by name, after the clock went back an hour.
        let older = all.iter().rev().filter(|(old, _)| *old != name);
        for (n, (old, when)) in (1..).zip(older) {
            let many = p.keep_versions > 0 && n >= p.keep_versions as usize;
            let aged = p.keep_days > 0 && Local::now() - *when > chrono::Duration::days(p.keep_days.into());
            if many || aged {
                right.remove_file(old)?;
                report.actions.push(format!("× {old}"));
            }
        }
    }
    Ok(())
}

/// Compares what's in the files where the date isn't enough: always if the profile says so, and for
/// syncs to avoid calling two identical files a conflict.
fn compare_contents(p: &Profile, stores: &Stores, left: &Scan, right: &Scan, pr: &Progress) -> Result<BTreeMap<String, bool>> {
    let possible = stores.left.can_hash() && stores.right.can_hash();
    if !possible || !p.compare_content && p.mode != Mode::Sync {
        return Ok(BTreeMap::new());
    }
    let todo: Vec<&String> =
        left.entries
            .iter()
            .filter(|(path, l)| {
                right.entries.get(*path).is_some_and(|r| {
                    l.kind == Kind::File && r.kind == Kind::File && l.size == r.size && (p.compare_content || !same_meta(l, r, false))
                })
            })
            .map(|(path, _)| path)
            .collect();
    pr.stage("Comparing file contents");
    let pool = rayon::ThreadPoolBuilder::new().num_threads(WORKERS).build()?;
    let results: Vec<(String, Option<bool>)> = pool.install(|| {
        todo.par_iter()
            .map(|path| {
                let same = || -> Result<bool> { Ok(stores.left.hash(path, &pr.meter)? == stores.right.hash(path, &pr.meter)?) };
                ((*path).clone(), same().ok())
            })
            .collect()
    });
    pr.meter.check()?;
    // A file that can't be read isn't known to be the same. Copying it will report the problem.
    Ok(results.into_iter().map(|(path, same)| (path, same.unwrap_or(false))).collect())
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    /// Finished, but some files had problems or need a decision.
    Problems,
    Stopped,
    #[default]
    Failed,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Ok => "Finished",
            Status::Problems => "Needs attention",
            Status::Stopped => "Stopped",
            Status::Failed => "Failed",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Report {
    pub started: i64,
    pub seconds: u64,
    pub status: Status,
    pub scheduled: bool,
    pub restore: bool,
    pub copied: usize,
    pub bytes: u64,
    pub deleted: usize,
    pub moved: usize,
    pub conflicts: usize,
    pub message: String,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub actions: Vec<String>,
}

impl Report {
    pub fn summary(&self) -> String {
        if !self.message.is_empty() {
            return self.message.clone();
        }
        let mut parts = vec![];
        if self.copied > 0 {
            parts.push(format!("{} copied ({})", self.copied, size(self.bytes)));
        }
        if self.moved > 0 {
            parts.push(format!("{} moved", self.moved));
        }
        if self.deleted > 0 {
            parts.push(format!("{} deleted", self.deleted));
        }
        let mut s = if parts.is_empty() { "Nothing needed changing".to_owned() } else { parts.join(", ") };
        if self.conflicts > 0 {
            s += &format!(", {} to decide", self.conflicts);
        }
        if !self.errors.is_empty() {
            s += &format!(", {} with errors", self.errors.len());
        }
        s
    }
}

pub fn size(b: u64) -> String {
    let mut v = b as f64;
    for unit in ["B", "kB", "MB", "GB"] {
        if v < 1000.0 {
            return if unit == "B" { format!("{b} B") } else { format!("{v:.1} {unit}") };
        }
        v /= 1000.0;
    }
    format!("{v:.1} TB")
}

#[derive(Clone, Copy, Default)]
pub struct Options {
    pub scheduled: bool,
    /// Go ahead even if unusually many files would be replaced or deleted.
    pub force: bool,
    /// Started by the watcher, which may find there was nothing to do.
    pub watched: bool,
}

/// Held for the whole of a run, so a schedule and the window can't run one profile at once.
fn lock(dirs: &Dirs, id: &str) -> Result<std::fs::File> {
    let path = dirs.lock(id);
    std::fs::create_dir_all(path.parent().unwrap())?;
    let f = std::fs::File::create(path)?;
    // Asking whether a profile is running, or starting another program, can hold this for a moment.
    for _ in 0..40 {
        match f.try_lock() {
            Ok(()) => return Ok(f),
            Err(std::fs::TryLockError::WouldBlock) => std::thread::sleep(std::time::Duration::from_millis(25)),
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    bail!(BUSY)
}

pub fn is_running(dirs: &Dirs, id: &str) -> bool {
    std::fs::File::open(dirs.lock(id)).is_ok_and(|f| matches!(f.try_lock_shared(), Err(std::fs::TryLockError::WouldBlock)))
}

/// A complete run: command before, scan, changes, command after, log.
pub fn run(dirs: &Dirs, p: &Profile, opt: Options, pr: &Progress) -> Report {
    let p = &p.expanded();
    finish(dirs, p, opt, false, pr, |report| {
        let prepared = prepare(dirs, p, false, pr)?;
        execute(dirs, prepared, opt, pr, report)
    })
}

/// Carries out a preview the user has looked at.
pub fn run_prepared(dirs: &Dirs, prepared: Prepared, opt: Options, pr: &Progress) -> Report {
    let (p, restore) = (prepared.profile.clone(), prepared.restore);
    finish(dirs, &p, opt, restore, pr, |report| execute(dirs, prepared, opt, pr, report))
}

fn finish(dirs: &Dirs, p: &Profile, opt: Options, restore: bool, pr: &Progress, body: impl FnOnce(&mut Report) -> Result<()>) -> Report {
    let start = Local::now();
    let mut report = Report { started: start.timestamp_millis(), scheduled: opt.scheduled, restore, ..Default::default() };
    let held = lock(dirs, &p.id);
    let attempt = || -> Result<()> {
        if let Err(e) = &held {
            bail!("{e}");
        }
        if !restore {
            hook(p, &p.before, None, pr).context("The command before the run failed, so nothing was copied")?;
        }
        body(&mut report)
    };
    let result = attempt();
    report.status = match &result {
        Err(_) if pr.meter.cancel.load(Ordering::Relaxed) => Status::Stopped,
        Err(_) => Status::Failed,
        Ok(()) if pr.meter.cancel.load(Ordering::Relaxed) => Status::Stopped,
        Ok(()) if report.errors.is_empty() && report.conflicts == 0 => Status::Ok,
        Ok(()) => Status::Problems,
    };
    if let Err(e) = result {
        report.message = if report.status == Status::Stopped { "Stopped before it finished".into() } else { format!("{e:#}") };
    }
    if held.is_ok() && !restore {
        // The after command also runs when a run failed, so it can undo what the before command did.
        if let Err(e) = hook(p, &p.after, Some(&report), &Progress::default()) {
            report.errors.push(format!("The command after the run failed: {e:#}"));
            if report.status == Status::Ok {
                report.status = Status::Problems;
            }
        }
    }
    report.seconds = (Local::now() - start).num_seconds().max(0) as u64;
    let idle = opt.watched && (held.is_err() || report.status == Status::Ok && report.actions.is_empty());
    if !idle {
        mail(dirs, p, &mut report);
    }
    if !idle && let Err(e) = save_report(dirs, &p.id, &report) {
        report.errors.push(format!("The log couldn't be saved: {e:#}"));
    }
    report
}

fn mail(dirs: &Dirs, p: &Profile, r: &mut Report) {
    let wanted = match p.email {
        Email::Never => false,
        Email::Problems => r.status != Status::Ok,
        Email::Always => true,
    };
    if !wanted {
        return;
    }
    let mut body = format!("{}\n{} -> {}\n\n{}\n", p.name, p.left.path, p.right.path, r.summary());
    for (title, list) in [("Problems", &r.errors), ("Warnings", &r.warnings), ("Changes", &r.actions)] {
        if !list.is_empty() {
            body += &format!("\n{title}:\n");
            list.iter().take(500).for_each(|l| body += &format!("  {l}\n"));
            if list.len() > 500 {
                body += &format!("  and {} more\n", list.len() - 500);
            }
        }
    }
    if let Err(e) = crate::mail::send(dirs, &format!("{}: {}", p.name, r.status.label()), &body) {
        r.warnings.push(format!("The email couldn't be sent: {e:#}"));
    }
}

fn hook(p: &Profile, command: &str, after: Option<&Report>, pr: &Progress) -> Result<()> {
    if command.trim().is_empty() {
        return Ok(());
    }
    pr.stage(if after.is_some() { "Running the command after" } else { "Running the command before" });
    let mut c = std::process::Command::new("sh");
    c.args(["-c", command]).env("TWINHOLD_PROFILE", &p.name).env("TWINHOLD_LEFT", &p.left.path).env("TWINHOLD_RIGHT", &p.right.path);
    if let Some(r) = after {
        c.env("TWINHOLD_STATUS", format!("{:?}", r.status).to_lowercase()).env("TWINHOLD_SUMMARY", r.summary());
    }
    // Not a pipe, because something the command leaves running would keep that open.
    let said = crate::compare::Temp::new()?;
    let log = said.0.join("file");
    let quiet = std::process::Stdio::null;
    let mut child = c.stdin(quiet()).stdout(quiet()).stderr(std::fs::File::create(&log)?).spawn()?;
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if let Err(e) = pr.meter.check() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    if !status.success() {
        let err = std::fs::read(&log).unwrap_or_default();
        bail!("{status} {}", String::from_utf8_lossy(&err).trim().chars().take(500).collect::<String>());
    }
    Ok(())
}

struct Done {
    state: Vec<(String, Option<(Entry, Entry)>)>,
    copied: usize,
    bytes: u64,
    deleted: usize,
    moved: usize,
    errors: Vec<String>,
    actions: Vec<String>,
}

fn execute(dirs: &Dirs, pre: Prepared, opt: Options, pr: &Progress, report: &mut Report) -> Result<()> {
    let p = &pre.profile;
    pr.meter.check()?;
    for loc in [&p.left, &p.right] {
        check_mounted(loc)?;
    }
    report.warnings = pre.warnings.clone();
    // An error, so it reaches the user however the run was started.
    if !cfg!(test) {
        let failing = crate::health::failing();
        // The watcher can start many runs a day, which mustn't each raise the alarm.
        if opt.watched && !failing.is_empty() && told_today(dirs) {
            report.warnings.extend(failing);
        } else {
            report.errors.extend(failing);
        }
    }
    report.conflicts = pre.items.iter().filter(|i| i.action == Action::Conflict).count();
    let sync = p.mode == Mode::Sync && !pre.restore;
    if sync && load_state(dirs, p)? != pre.state {
        bail!("This profile has run since the preview was made. Preview it again.");
    }
    if !opt.force
        && let Some(why) = pre.alarm()
    {
        bail!("Nothing was changed. {why} Preview the profile, and run it from there if this is right.");
    }
    if p.mode == Mode::Archive {
        return archive(dirs, &pre, pr, report);
    }
    for (scan, store) in [(&pre.left, &pre.stores.left), (&pre.right, &pre.stores.right)] {
        for path in &scan.stale {
            let _ = store.remove_file(path);
        }
    }
    check_space(&pre)?;
    for (scan, side) in [(&pre.left, Side::Left), (&pre.right, Side::Right)] {
        if scan.missing {
            pre.stores.side(side).create_root()?;
        }
    }

    pr.stage("Copying");
    pr.meter.bytes.store(0, Ordering::Relaxed);
    pr.meter.limit.store(u64::from(p.speed_limit) * 1000, Ordering::Relaxed);
    let work = |i: &&Item| !matches!(i.action, Action::Skip | Action::Conflict);
    pr.total.store(pre.items.iter().filter(work).count(), Ordering::Relaxed);
    pr.total_bytes.store(pre.items.iter().map(Item::bytes).sum(), Ordering::Relaxed);

    let job = Job {
        pre: &pre,
        stamp: Local::now().format(STAMP).to_string(),
        pr,
        lost: AtomicBool::new(false),
        done: Mutex::new(Done { state: vec![], copied: 0, bytes: 0, deleted: 0, moved: 0, errors: vec![], actions: vec![] }),
    };
    let (dirs_in, files): (Vec<&Item>, Vec<&Item>) = pre.items.iter().filter(work).partition(|i| i.is_dir());
    let is_delete = |i: &&Item| matches!(i.action, Action::Delete(_));
    let (del_dirs, new_dirs): (Vec<&Item>, Vec<&Item>) = dirs_in.into_iter().partition(is_delete);
    let (del_files, copies): (Vec<&Item>, Vec<&Item>) = files.into_iter().partition(is_delete);
    // Folders first from the top down, then copies, and only then deletions, deepest folder last.
    new_dirs.iter().for_each(|i| job.item(i));
    job.parallel(&copies);
    pr.stage("Deleting");
    job.parallel(&del_files);
    del_dirs.iter().rev().for_each(|i| job.item(i));
    for i in new_dirs.iter().rev() {
        job.dir_mode(i);
    }
    let (lost, mut done) = (job.lost.into_inner(), job.done.into_inner().unwrap());
    if lost {
        done.errors.push("The device can't be reached any more, so the rest is left for the next run".into());
    }

    pr.stage("Finishing");
    for s in [&pre.stores.left, &pre.stores.right].into_iter().filter(|_| !lost) {
        if let Err(e) = s.flush() {
            report.errors.push(format!("The drive reported a problem while saving: {e}"));
        }
    }
    if !pre.restore && !sync {
        save_fast(dirs, &pre, &done, pr)?;
    }
    if sync {
        let mut state: State = pre.state.clone();
        let blocked: BTreeSet<String> = pre.left.blocked.union(&pre.right.blocked).cloned().collect();
        state.retain(|path, _| pre.left.entries.contains_key(path) || pre.right.entries.contains_key(path) || within(path, &blocked));
        for path in &pre.same {
            state.insert(path.clone(), (pre.left.entries[path].clone(), pre.right.entries[path].clone()));
        }
        for (path, now) in done.state {
            match now {
                Some(pair) => state.insert(path, pair),
                None => state.remove(&path),
            };
        }
        let saved = Saved { left: p.left.path.clone(), right: right_key(p), files: state };
        write_private(&dirs.sync_state(&p.id), &serde_json::to_vec(&saved)?)?;
    }
    // Not taken from the last report, or a run that failed for a missing folder would forget it.
    write_private(&dirs.ran(&p.id), ran_key(p).as_bytes())?;
    (report.copied, report.bytes, report.deleted, report.actions) = (done.copied, done.bytes, done.deleted, done.actions);
    report.moved = done.moved;
    report.errors.extend(done.errors);
    if p.versions && !lost && !pr.meter.cancel.load(Ordering::Relaxed) {
        pr.stage("Tidying old versions");
        let changed = |s: Side| pre.items.iter().any(|i| i.loses() == Some(s));
        for side in [Side::Left, Side::Right] {
            if (p.keep_days > 0 && (sync || side == Side::Right) || changed(side))
                && let Err(e) = prune(pre.stores.side(side), p, Local::now())
            {
                report.warnings.push(format!("Old versions couldn't be tidied: {e:#}"));
            }
        }
    }
    Ok(())
}

/// Anything short of a clean run forgets the destination, so the next run looks through it again.
fn save_fast(dirs: &Dirs, pre: &Prepared, done: &Done, pr: &Progress) -> Result<()> {
    let (p, path) = (&pre.profile, dirs.fast(&pre.profile.id));
    if !p.remembers() || !done.errors.is_empty() || pr.meter.cancel.load(Ordering::Relaxed) {
        let _ = std::fs::remove_file(path);
        return Ok(());
    }
    if pre.fast.is_some() && done.state.is_empty() {
        return Ok(());
    }
    let mut right = pre.right.clone();
    right.missing = false;
    for (path, now) in &done.state {
        match now {
            Some((_, r)) => right.entries.insert(path.clone(), r.clone()),
            None => right.entries.remove(path),
        };
    }
    let fast = Fast { key: fast_key(p), scanned: pre.fast.unwrap_or_else(|| Local::now().timestamp()), right };
    write_private(&path, &serde_json::to_vec(&fast)?)
}

fn check_space(pre: &Prepared) -> Result<()> {
    for side in [Side::Left, Side::Right] {
        let need: u64 = pre.items.iter().filter(|i| i.action == Action::Copy(side)).map(Item::bytes).sum();
        if need == 0 {
            continue;
        }
        if let Some(free) = pre.stores.side(side).free_space()
            && need > free
        {
            let path = if side == Side::Left { &pre.profile.left.path } else { &pre.profile.right.path };
            bail!("There isn't enough space on {path}: {} needed, {} free.", size(need), size(free));
        }
    }
    Ok(())
}

struct Job<'a> {
    pre: &'a Prepared,
    stamp: String,
    pr: &'a Progress,
    /// A device has gone, so trying the other files would only take long.
    lost: AtomicBool,
    done: Mutex<Done>,
}

impl Job<'_> {
    fn parallel(&self, items: &[&Item]) {
        let next = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..usize::from(self.pre.profile.workers).clamp(1, 64).min(items.len()) {
                s.spawn(|| {
                    while let Some(i) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
                        self.item(i);
                    }
                });
            }
        });
    }

    fn item(&self, i: &Item) {
        if self.pr.meter.cancel.load(Ordering::Relaxed) || self.lost.load(Ordering::Relaxed) {
            return;
        }
        let result = self.act(i);
        if result.as_ref().is_err_and(|e| e.downcast_ref::<Lost>().is_some()) {
            self.lost.store(true, Ordering::Relaxed);
        }
        self.pr.done.fetch_add(1, Ordering::Relaxed);
        if let Err(e) = result
            && !self.pr.meter.cancel.load(Ordering::Relaxed)
        {
            self.done.lock().unwrap().errors.push(format!("{}: {e:#}", i.path));
        }
    }

    fn act(&self, i: &Item) -> Result<()> {
        // The preview may be old, so make sure neither side has moved on.
        for side in [Side::Left, Side::Right] {
            let now = self.pre.stores.side(side).stat(&i.path)?;
            let same = match (&now, i.on(side)) {
                (None, None) => true,
                (Some(a), Some(b)) => same_meta(a, b, self.pre.left.no_mtime || self.pre.right.no_mtime),
                // A folder that turned up, or went, is what we wanted anyway.
                (Some(a), None) => i.is_dir() && a.is_dir(),
                (None, Some(_)) => false,
            };
            if !same {
                bail!("changed since it was compared, so it was left alone");
            }
        }
        match i.action {
            Action::Copy(to) => {
                let entry = i.on(to.other()).context("has nothing to copy")?;
                if entry.is_dir() {
                    self.pre.stores.side(to).mkdir(&i.path, entry.mode != 0)?;
                } else {
                    let replacing = i.on(to).is_some();
                    self.copy(to, &i.path, &i.path, entry, replacing)?;
                }
                let mut d = self.done.lock().unwrap();
                d.state.push((i.path.clone(), Some((entry.clone(), entry.clone()))));
                if !entry.is_dir() {
                    d.copied += 1;
                    d.bytes += entry.size;
                }
                d.actions.push(format!("{} {}", if to == Side::Right { "→" } else { "←" }, i.path));
            }
            Action::Delete(side) => {
                let store = self.pre.stores.side(side);
                if i.is_dir() {
                    if !store.remove_dir(&i.path)? {
                        bail!("was kept because it isn't empty");
                    }
                } else {
                    self.retire(store, &i.path)?;
                }
                let mut d = self.done.lock().unwrap();
                d.state.push((i.path.clone(), None));
                d.deleted += usize::from(!i.is_dir());
                d.actions.push(format!("× {} ({})", i.path, if side == Side::Left { "left" } else { "right" }));
            }
            Action::Move(side) => {
                let store = self.pre.stores.side(side);
                let (Some(entry), Some(from)) = (i.on(side.other()), &i.from) else { bail!("has nothing to move") };
                if !store.stat(from)?.is_some_and(|e| same_meta(&e, entry, false)) {
                    bail!("changed since it was compared, so it was left alone");
                }
                store.rename(from, &i.path)?;
                let mut d = self.done.lock().unwrap();
                d.state.push((from.clone(), None));
                d.state.push((i.path.clone(), Some((entry.clone(), entry.clone()))));
                d.moved += 1;
                d.actions.push(format!("{} {from} is now {}", if side == Side::Right { "→" } else { "←" }, i.path));
            }
            Action::KeepBoth => {
                let (Some(l), Some(r)) = (&i.left, &i.right) else { bail!("isn't on both sides") };
                // The newer file keeps the name; the other is renamed, and both end up on both sides.
                let (win, lose, loser_side) = if l.mtime >= r.mtime { (l, r, Side::Right) } else { (r, l, Side::Left) };
                let other = conflict_name(&i.path, &self.stamp);
                let store = self.pre.stores.side(loser_side);
                store.rename(&i.path, &other)?;
                if let Err(e) = self.copy(loser_side, &i.path, &i.path, win, false) {
                    let _ = store.rename(&other, &i.path);
                    return Err(e);
                }
                self.copy(loser_side.other(), &other, &other, lose, false)?;
                let mut d = self.done.lock().unwrap();
                d.state.push((i.path.clone(), Some((win.clone(), win.clone()))));
                d.state.push((other.clone(), Some((lose.clone(), lose.clone()))));
                d.copied += 2;
                d.bytes += win.size + lose.size;
                d.actions.push(format!("↔ {} (the other version is now {other})", i.path));
            }
            Action::Conflict | Action::Skip => {}
        }
        Ok(())
    }

    /// Copies onto side `to`. A file being replaced is moved to the old versions, and put back if
    /// the copy then fails.
    fn copy(&self, to: Side, path: &str, dest: &str, entry: &Entry, replacing: bool) -> Result<()> {
        let (from, store) = (self.pre.stores.side(to.other()), self.pre.stores.side(to));
        let keep = version_path(&self.stamp, dest);
        let mut moved = false;
        let how = How { verify: self.pre.profile.verify, delta: self.pre.profile.delta };
        let result = store::copy((from, path), (store, dest), entry, how, &self.pr.meter, replacing, &mut || {
            if replacing && self.pre.profile.versions {
                store.rename(dest, &keep).context("couldn't be moved to the old versions")?;
                moved = true;
            }
            Ok(())
        });
        if let Err(e) = result {
            if moved {
                store.rename(&keep, dest).with_context(|| format!("{e:#}. The old file is in {keep}"))?;
            }
            return Err(e);
        }
        Ok(())
    }

    fn retire(&self, store: &Store, path: &str) -> Result<()> {
        if self.pre.profile.versions { store.rename(path, &version_path(&self.stamp, path)) } else { store.remove_file(path) }
    }

    /// Folder permissions go on last. The owner can always write, or files added to a folder that
    /// was read-only for a while could never be copied.
    fn dir_mode(&self, i: &Item) {
        if let Action::Copy(to) = i.action
            && let Some(e) = i.on(to.other())
            && e.mode != 0
        {
            self.pre.stores.side(to).set_dir_mode(&i.path, e.mode);
        }
    }
}

fn version_path(stamp: &str, path: &str) -> String {
    format!("{OWN_DIR}/versions/{stamp}/{path}")
}

fn conflict_name(path: &str, stamp: &str) -> String {
    let (dir, name) = path.rsplit_once('/').map_or(("", path), |(d, n)| (d, n));
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    let sep = if dir.is_empty() { "" } else { "/" };
    let mark = format!(" (conflict {stamp})");
    // Names can't be longer than 255 bytes.
    let room = 255usize.saturating_sub(mark.len() + ext.len());
    let end = (0..=stem.len().min(room)).rev().find(|n| stem.is_char_boundary(*n)).unwrap_or(0);
    format!("{dir}{sep}{}{mark}{ext}", &stem[..end])
}

#[derive(Clone, Debug)]
pub struct Version {
    /// Where the file was.
    pub path: String,
    pub stamp: String,
    pub when: DateTime<Local>,
    pub side: Side,
    pub entry: Entry,
}

fn versions_on(store: &Store, side: Side) -> Result<Vec<Version>> {
    let parse = |(full, entry): (String, Entry)| {
        let (stamp, path) = full.split_once('/')?;
        let when = NaiveDateTime::parse_from_str(stamp, STAMP).ok()?;
        let when = Local.from_local_datetime(&when).earliest()?;
        (!entry.is_dir()).then(|| Version { path: path.to_owned(), stamp: stamp.to_owned(), when, side, entry })
    };
    Ok(store.list(&format!("{OWN_DIR}/versions"))?.into_iter().filter_map(parse).collect())
}

/// Every old version this profile can restore, newest first.
pub fn versions(dirs: &Dirs, p: &Profile) -> Result<Vec<Version>> {
    let p = &p.expanded();
    let stores = Stores::open(dirs, p)?;
    let mut all = versions_on(&stores.right, Side::Right)?;
    // For anything but a sync, these are files that a restore replaced.
    if !p.left.is_mailbox() {
        all.extend(versions_on(&stores.left, Side::Left)?);
    }
    all.sort_by(|a, b| b.stamp.cmp(&a.stamp).then_with(|| a.path.cmp(&b.path)));
    Ok(all)
}

/// Puts an old version back where it belongs: into the source for a backup, or into the same folder
/// for a sync. A file that's there now becomes an old version itself.
pub fn restore_version(dirs: &Dirs, p: &Profile, v: &Version) -> Result<()> {
    let p = &p.expanded();
    if p.left.is_mailbox() {
        bail!("Messages can't be put back into the mailbox. Any mail program can open the .eml files.");
    }
    let _held = lock(dirs, &p.id)?;
    let stores = Stores::open(dirs, p)?;
    let to = if p.mode == Mode::Sync { v.side } else { Side::Left };
    let (from, store) = (stores.side(v.side), stores.side(to));
    if let Some((parent, _)) = v.path.rsplit_once('/') {
        match store {
            Store::Local(root) => std::fs::create_dir_all(root.join(parent))?,
            Store::Device(d) => d.below(parent).create_root()?,
            _ => {}
        }
    }
    let now = store.stat(&v.path)?;
    if now.as_ref().is_some_and(Entry::is_dir) {
        bail!("There's a folder with this name now.");
    }
    let keep = version_path(&Local::now().format(STAMP).to_string(), &v.path);
    let mut moved = false;
    let source = version_path(&v.stamp, &v.path);
    let result =
        store::copy((from, &source), (store, &v.path), &v.entry, How { verify: true, delta: false }, &Meter::default(), now.is_some(), &mut || {
            if now.is_some() {
                store.rename(&v.path, &keep)?;
                moved = true;
            }
            Ok(())
        });
    if result.is_err() && moved {
        store.rename(&keep, &v.path)?;
    }
    result
}

/// Reads every file at the destination and compares it with the checksum from last time. A file
/// whose contents changed while its size and date didn't has been damaged.
pub fn check(dirs: &Dirs, p: &Profile, pr: &Progress) -> Report {
    let p = &p.expanded();
    let start = Local::now();
    let mut report = Report { started: start.timestamp_millis(), ..Default::default() };
    let mut work = || -> Result<()> {
        let _held = lock(dirs, &p.id)?;
        let stores = Stores::open(dirs, p)?;
        if !stores.right.can_hash() {
            bail!("Only unencrypted, uncompressed folders on a computer can be checked.");
        }
        pr.stage("Reading every file");
        let scan = stores.right.scan(&Filter::new(&p.exclude)?, true, &pr.meter)?;
        if scan.missing {
            bail!("{} doesn't exist.", p.right.path);
        }
        let path = dirs.hashes(&p.id);
        let old: BTreeMap<String, (u64, i64, String)> = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b).with_context(|| format!("{} is damaged. Delete it to start afresh", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e).with_context(|| format!("Can't read {}", path.display())),
        };
        let files: Vec<(&String, &Entry)> = scan.entries.iter().filter(|(_, e)| e.kind == Kind::File).collect();
        pr.total.store(files.len(), Ordering::Relaxed);
        let pool = rayon::ThreadPoolBuilder::new().num_threads(WORKERS).build()?;
        let hashed: Vec<_> = pool.install(|| {
            files
                .par_iter()
                .map(|(path, e)| {
                    let h = stores.right.hash(path, &pr.meter);
                    pr.done.fetch_add(1, Ordering::Relaxed);
                    ((*path).clone(), *e, h)
                })
                .collect()
        });
        pr.meter.check()?;
        let mut fresh = 0;
        let mut now: BTreeMap<_, _> = old.iter().filter(|(p, _)| within(p, &scan.blocked)).map(|(p, o)| (p.clone(), o.clone())).collect();
        report.warnings = scan.warnings;
        for (path, e, h) in hashed {
            let h = match h {
                Ok(h) => h.to_hex().to_string(),
                Err(err) => {
                    report.errors.push(format!("{path}: can't be read ({err:#})"));
                    // Its checksum still counts once it can be read again.
                    now.extend(old.get(&path).map(|o| (path, o.clone())));
                    continue;
                }
            };
            match old.get(&path) {
                Some(o) if (o.0, o.1) == (e.size, e.mtime) && o.2 != h => {
                    report.errors.push(format!("{path}: is damaged. Its contents changed, but its size and date didn't"));
                    // Keep the good checksum, so it's reported until the file is replaced.
                    now.insert(path, o.clone());
                    continue;
                }
                Some(o) if (o.0, o.1) == (e.size, e.mtime) => {}
                _ => fresh += 1,
            }
            now.insert(path, (e.size, e.mtime, h));
        }
        write_private(&path, &serde_json::to_vec(&now)?)?;
        let problems = report.errors.len();
        report.message = format!("Checked {} files: {problems} with problems, {fresh} new or changed since the last check", files.len());
        Ok(())
    };
    let result = work();
    report.status = match result {
        _ if pr.meter.cancel.load(Ordering::Relaxed) => Status::Stopped,
        Ok(()) if report.errors.is_empty() => Status::Ok,
        Ok(()) => Status::Problems,
        Err(e) => {
            report.message = format!("{e:#}");
            Status::Failed
        }
    };
    if report.status == Status::Stopped {
        report.message = "Stopped before it finished".into();
    }
    report.seconds = (Local::now() - start).num_seconds().max(0) as u64;
    let _ = save_report(dirs, &p.id, &report);
    report
}

/// Removes versions beyond the profile's limits. Only touches folders with TwinHold's own names.
fn prune(store: &Store, p: &Profile, now: DateTime<Local>) -> Result<()> {
    if p.keep_versions == 0 && p.keep_days == 0 {
        return Ok(());
    }
    let mut by_path: BTreeMap<String, Vec<Version>> = BTreeMap::new();
    for v in versions_on(store, Side::Right)? {
        by_path.entry(v.path.clone()).or_default().push(v);
    }
    let mut folders = BTreeSet::new();
    for list in by_path.values_mut() {
        list.sort_by(|a, b| b.stamp.cmp(&a.stamp));
        for (n, v) in list.iter().enumerate() {
            let many = p.keep_versions > 0 && n >= p.keep_versions as usize;
            let old = p.keep_days > 0 && now - v.when > chrono::Duration::days(p.keep_days.into());
            if many || old {
                let full = version_path(&v.stamp, &v.path);
                store.remove_file(&full)?;
                let top = OWN_DIR.len() + "/versions".len();
                folders.extend(full.match_indices('/').map(|(i, _)| full[..i].to_owned()).filter(|f| f.len() > top));
            }
        }
    }
    for f in folders.iter().rev() {
        store.remove_dir(f)?;
    }
    Ok(())
}

fn save_report(dirs: &Dirs, id: &str, r: &Report) -> Result<()> {
    let dir = dirs.logs(id);
    write_private(&dir.join(format!("{:015}.json", r.started)), &serde_json::to_vec(r)?)?;
    let files = log_files(dirs, id);
    for old in files.iter().rev().skip(KEEP_LOGS) {
        let _ = std::fs::remove_file(old);
    }
    Ok(())
}

fn log_files(dirs: &Dirs, id: &str) -> Vec<std::path::PathBuf> {
    let mut f: Vec<_> = std::fs::read_dir(dirs.logs(id))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    f.sort();
    f
}

/// Changes whenever a profile has a new report, without reading any.
pub fn newest_log(dirs: &Dirs, id: &str) -> Option<std::path::PathBuf> {
    log_files(dirs, id).pop()
}

/// Past runs, newest first.
pub fn reports(dirs: &Dirs, id: &str) -> Vec<Report> {
    log_files(dirs, id).iter().rev().filter_map(|p| serde_json::from_slice(&std::fs::read(p).ok()?).ok()).collect()
}

pub fn last_report(dirs: &Dirs, id: &str) -> Option<Report> {
    log_files(dirs, id).iter().rev().find_map(|p| serde_json::from_slice(&std::fs::read(p).ok()?).ok())
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;
