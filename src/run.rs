//! Scans, plans and carries out runs, and restores old versions.

use crate::filter::{Filter, OWN_DIR};
use crate::model::{Dirs, Location, Mode, Profile, mount_of, write_private};
use crate::plan::{self, Action, Item, Side, State, same_meta, within};
use crate::rclone::Rclone;
use crate::store::{self, Entry, Kind, Meter, Scan, Store};
use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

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
        if !p.remote_engine() {
            let local = |l: &Location| Store::Local(l.local().unwrap());
            return Ok(Stores { left: local(&p.left), right: local(&p.right) });
        }
        let rc = Arc::new(Rclone::start()?);
        let open = |l: &Location| match l.local() {
            Some(path) => Store::Local(path),
            None => Store::Remote { rc: rc.clone(), fs: json!(l.path.trim()) },
        };
        let right = if p.encrypt {
            let password = dirs
                .password(&p.id)
                .context("This profile is encrypted, but its password isn't saved on this computer. Enter it in the profile's settings.")?;
            let under = p.right.local().map_or_else(|| p.right.path.trim().to_owned(), |l| l.display().to_string());
            let fs = json!({ "type": "crypt", "remote": under, "password": rc.obscure(&password)?, "_root": "" });
            // rclone leaves out names it can't decrypt, so with a wrong password a full backup
            // would look empty and get a second copy mixed in.
            if !store::is_empty(&rc, &json!(under))? && store::is_empty(&rc, &fs)? {
                bail!("{} has files in it, but none can be read with this password. Check the password, or choose an empty folder.", p.right.path);
            }
            Store::Remote { fs, rc: rc.clone() }
        } else {
            open(&p.right)
        };
        Ok(Stores { left: open(&p.left), right })
    }

    pub fn side(&self, s: Side) -> &Store {
        match s {
            Side::Left => &self.left,
            Side::Right => &self.right,
        }
    }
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

/// The encrypted and plain views of one folder are different places.
fn right_key(p: &Profile) -> String {
    if p.encrypt { format!("encrypted {}", p.right.path) } else { p.right.path.clone() }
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
    pr.stage("Connecting");
    let stores = Stores::open(dirs, p)?;
    let filter = Filter::new(p)?;
    pr.stage("Looking through both folders");
    let links = !p.remote_engine();
    let (left, right) = std::thread::scope(|s| {
        let l = s.spawn(|| stores.left.scan(&filter, links, &pr.meter).with_context(|| p.left.path.clone()));
        let r = stores.right.scan(&filter, links, &pr.meter).with_context(|| p.right.path.clone());
        (l.join().unwrap_or_else(|_| Err(anyhow!("The scan failed"))), r)
    });
    let (left, right) = (left?, right?);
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
    let made = plan::make(&plan::Input { profile: p, left: &left, right: &right, state: &state, content: &content, restore }, &filter);
    let mut warnings: Vec<String> =
        left.warnings.iter().map(|w| format!("Left: {w}")).chain(right.warnings.iter().map(|w| format!("Right: {w}"))).collect();
    warnings.extend(made.notes);
    if left.no_mtime || right.no_mtime {
        warnings.push("This remote doesn't store file dates, so a change that keeps a file's size won't be noticed.".into());
    }
    Ok(Prepared { profile: p.clone(), stores, left, right, items: made.items, same: made.same, warnings, restore, state })
}

/// Compares what's in the files where the date isn't enough: always if the profile says so, and for
/// syncs to avoid calling two identical files a conflict.
fn compare_contents(p: &Profile, stores: &Stores, left: &Scan, right: &Scan, pr: &Progress) -> Result<BTreeMap<String, bool>> {
    let (Store::Local(a), Store::Local(b)) = (&stores.left, &stores.right) else { return Ok(BTreeMap::new()) };
    if !p.compare_content && p.mode != Mode::Sync {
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
                let same = || -> Result<bool> { Ok(store::hash_file(&a.join(path), &pr.meter)? == store::hash_file(&b.join(path), &pr.meter)?) };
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
        let mut s = match (self.copied, self.deleted) {
            (0, 0) => "Nothing needed changing".to_owned(),
            (c, 0) => format!("{c} copied ({})", size(self.bytes)),
            (0, d) => format!("{d} deleted"),
            (c, d) => format!("{c} copied ({}), {d} deleted", size(self.bytes)),
        };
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
    bail!("This profile is already running.")
}

pub fn is_running(dirs: &Dirs, id: &str) -> bool {
    std::fs::File::open(dirs.lock(id)).is_ok_and(|f| matches!(f.try_lock_shared(), Err(std::fs::TryLockError::WouldBlock)))
}

/// A complete run: command before, scan, changes, command after, log.
pub fn run(dirs: &Dirs, p: &Profile, opt: Options, pr: &Progress) -> Report {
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
    if let Err(e) = save_report(dirs, &p.id, &report) {
        report.errors.push(format!("The log couldn't be saved: {e:#}"));
    }
    report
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
    let out = c.stdin(std::process::Stdio::null()).output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("{} {}", out.status, err.trim().chars().take(500).collect::<String>());
    }
    Ok(())
}

struct Done {
    state: Vec<(String, Option<(Entry, Entry)>)>,
    copied: usize,
    bytes: u64,
    deleted: usize,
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
    let work = |i: &&Item| !matches!(i.action, Action::Skip | Action::Conflict);
    pr.total.store(pre.items.iter().filter(work).count(), Ordering::Relaxed);
    pr.total_bytes.store(pre.items.iter().map(Item::bytes).sum(), Ordering::Relaxed);

    let job = Job {
        pre: &pre,
        stamp: Local::now().format(STAMP).to_string(),
        pr,
        done: Mutex::new(Done { state: vec![], copied: 0, bytes: 0, deleted: 0, errors: vec![], actions: vec![] }),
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
    let done = job.done.into_inner().unwrap();

    pr.stage("Finishing");
    for s in [&pre.stores.left, &pre.stores.right] {
        if let Store::Local(root) = s
            && let Ok(f) = std::fs::File::open(root)
            && let Err(e) = rustix::fs::syncfs(&f)
        {
            report.errors.push(format!("The drive reported a problem while saving: {e}"));
        }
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
    report.errors.extend(done.errors);
    if p.versions && !pr.meter.cancel.load(Ordering::Relaxed) {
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

fn check_space(pre: &Prepared) -> Result<()> {
    for side in [Side::Left, Side::Right] {
        let Store::Local(root) = pre.stores.side(side) else { continue };
        let need: u64 = pre.items.iter().filter(|i| i.action == Action::Copy(side)).map(Item::bytes).sum();
        let mut at = root.as_path();
        while !at.exists() {
            let Some(up) = at.parent() else { break };
            at = up;
        }
        if let Ok(v) = rustix::fs::statvfs(at) {
            let free = v.f_bavail.saturating_mul(v.f_frsize);
            if need > free {
                bail!("There isn't enough space on {}: {} needed, {} free.", root.display(), size(need), size(free));
            }
        }
    }
    Ok(())
}

struct Job<'a> {
    pre: &'a Prepared,
    stamp: String,
    pr: &'a Progress,
    done: Mutex<Done>,
}

impl Job<'_> {
    fn parallel(&self, items: &[&Item]) {
        let next = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..WORKERS.min(items.len()) {
                s.spawn(|| {
                    while let Some(i) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
                        self.item(i);
                    }
                });
            }
        });
    }

    fn item(&self, i: &Item) {
        if self.pr.meter.cancel.load(Ordering::Relaxed) {
            return;
        }
        let result = self.act(i);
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
        let result = store::copy((from, path), (store, dest), entry, self.pre.profile.verify, &self.pr.meter, replacing, &mut || {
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
        use std::os::unix::fs::PermissionsExt;
        if let Action::Copy(to) = i.action
            && let Store::Local(root) = self.pre.stores.side(to)
            && let Some(e) = i.on(to.other())
            && e.mode != 0
        {
            let _ = std::fs::set_permissions(root.join(&i.path), std::fs::Permissions::from_mode(e.mode & 0o777 | 0o700));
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
    format!("{dir}{sep}{stem} (conflict {stamp}){ext}")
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
    let stores = Stores::open(dirs, p)?;
    let mut all = versions_on(&stores.right, Side::Right)?;
    if p.mode == Mode::Sync {
        all.extend(versions_on(&stores.left, Side::Left)?);
    }
    all.sort_by(|a, b| b.stamp.cmp(&a.stamp).then_with(|| a.path.cmp(&b.path)));
    Ok(all)
}

/// Puts an old version back where it belongs: into the source for a backup, or into the same folder
/// for a sync. A file that's there now becomes an old version itself.
pub fn restore_version(dirs: &Dirs, p: &Profile, v: &Version) -> Result<()> {
    let _held = lock(dirs, &p.id)?;
    let stores = Stores::open(dirs, p)?;
    let to = if p.mode == Mode::Sync { v.side } else { Side::Left };
    let (from, store) = (stores.side(v.side), stores.side(to));
    if let (Store::Local(root), Some((parent, _))) = (store, v.path.rsplit_once('/')) {
        std::fs::create_dir_all(root.join(parent))?;
    }
    let now = store.stat(&v.path)?;
    if now.as_ref().is_some_and(Entry::is_dir) {
        bail!("There's a folder with this name now.");
    }
    let keep = version_path(&Local::now().format(STAMP).to_string(), &v.path);
    let mut moved = false;
    let source = version_path(&v.stamp, &v.path);
    let result = store::copy((from, &source), (store, &v.path), &v.entry, true, &Meter::default(), now.is_some(), &mut || {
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
