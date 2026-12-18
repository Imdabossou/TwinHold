//! The background watcher: starts runs when files change, a drive appears, or the user logs in.
//! Each run is its own process, so a crash or a long run never holds up the others.

use crate::filter::Filter;
use crate::model::{Dirs, Mode, Profile, mount_of};
use anyhow::{Context, Result};
use notify::{EventKind, RecursiveMode, Watcher};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_secs(2);

enum Event {
    Changed(String),
    /// Too much happened to report it all.
    Lost(String),
    Profiles,
}

struct Watched {
    profile: Profile,
    /// Dropping it stops the events.
    _watcher: Option<notify::RecommendedWatcher>,
    changed: Option<Instant>,
    mounted: bool,
    /// Watching failed, for example because the folder isn't there yet.
    retry: bool,
    run: Option<Child>,
}

pub fn run(dirs: &Dirs) -> Result<()> {
    let (tx, rx) = channel();
    let folder = dirs.config.join("profiles");
    std::fs::create_dir_all(&folder)?;
    let to = tx.clone();
    let mut config = notify::recommended_watcher(move |e: notify::Result<notify::Event>| {
        if e.is_ok_and(|e| !matches!(e.kind, EventKind::Access(_))) {
            let _ = to.send(Event::Profiles);
        }
    })?;
    config.watch(&folder, RecursiveMode::NonRecursive)?;
    let mut all = HashMap::new();
    reload(dirs, &mut all, &tx);
    if mark_login() {
        for w in all.values_mut().filter(|w| w.profile.on_login && w.profile.allowed_now()) {
            start(w);
        }
    }
    loop {
        step(dirs, &mut all, &tx, &rx);
    }
}

fn step(dirs: &Dirs, all: &mut HashMap<String, Watched>, tx: &Sender<Event>, rx: &Receiver<Event>) {
    let mut profiles = false;
    let first = rx.recv_timeout(TICK).ok();
    for e in first.into_iter().chain(rx.try_iter()) {
        match e {
            Event::Profiles => profiles = true,
            Event::Changed(id) | Event::Lost(id) => {
                if let Some(w) = all.get_mut(&id) {
                    w.changed = Some(Instant::now());
                }
            }
        }
    }
    if profiles {
        reload(dirs, all, tx);
    }
    for w in all.values_mut() {
        if w.run.as_mut().is_some_and(|c| !matches!(c.try_wait(), Ok(None))) {
            w.run = None;
        }
        let now = drives_there(&w.profile);
        let appeared = now && !w.mounted;
        w.mounted = now;
        if appeared || w.retry && now {
            *w = Watched { run: w.run.take(), changed: w.changed, ..watch(w.profile.clone(), tx) };
        }
        if appeared && w.profile.on_mount && w.profile.allowed_now() {
            start(w);
        }
        let quiet = Duration::from_secs(w.profile.change_delay.max(1).into());
        // Changes during a run wait for it to finish, then get a run of their own.
        // Outside the allowed hours, changes are remembered until they start again.
        if w.run.is_none() && w.mounted && w.profile.allowed_now() && w.changed.is_some_and(|t| t.elapsed() >= quiet) {
            w.changed = None;
            start(w);
        }
    }
}

fn reload(dirs: &Dirs, all: &mut HashMap<String, Watched>, tx: &Sender<Event>) {
    let (profiles, errors) = dirs.load();
    errors.iter().for_each(|e| eprintln!("Couldn't read {e}"));
    let profiles: Vec<Profile> = profiles.into_iter().filter(Profile::watched).collect();
    all.retain(|id, _| profiles.iter().any(|p| &p.id == id));
    for p in profiles {
        if all.get(&p.id).is_none_or(|w| w.profile != p) {
            let run = all.remove(&p.id).and_then(|w| w.run);
            all.insert(p.id.clone(), Watched { run, ..watch(p, tx) });
        }
    }
}

fn watch(p: Profile, tx: &Sender<Event>) -> Watched {
    let mut w = Watched { mounted: drives_there(&p), _watcher: None, changed: None, retry: false, run: None, profile: p };
    if w.profile.on_change && w.mounted {
        match watch_files(&w.profile, tx) {
            Ok(x) => w._watcher = Some(x),
            Err(e) => {
                eprintln!("{}: can't watch for changes: {e:#}", w.profile.name);
                w.retry = true;
            }
        }
    }
    w
}

fn watch_files(p: &Profile, tx: &Sender<Event>) -> Result<notify::RecommendedWatcher> {
    let mut roots: Vec<PathBuf> = p.left.local().into_iter().collect();
    if p.mode == Mode::Sync && !p.encrypt && !p.compress {
        roots.extend(p.right.local());
    }
    let roots: Vec<PathBuf> = roots.iter().map(|r| r.canonicalize().with_context(|| r.display().to_string())).collect::<Result<_>>()?;
    anyhow::ensure!(!roots.is_empty(), "only folders on this computer can be watched");
    let (filter, inside, tx, id) = (Filter::new(p)?, roots.clone(), tx.clone(), p.id.clone());
    let mut w = notify::recommended_watcher(move |e: notify::Result<notify::Event>| {
        let Ok(e) = e else {
            let _ = tx.send(Event::Lost(id.clone()));
            return;
        };
        if e.need_rescan() {
            let _ = tx.send(Event::Lost(id.clone()));
            return;
        }
        // Reading a file isn't a change, or every run would start another.
        if matches!(e.kind, EventKind::Access(_)) {
            return;
        }
        let counts = |path: &PathBuf| {
            let rel = inside.iter().find_map(|r| path.strip_prefix(r).ok());
            rel.is_some_and(|r| !r.as_os_str().is_empty() && !filter.ignores(&r.to_string_lossy()))
        };
        if e.paths.iter().any(counts) {
            let _ = tx.send(Event::Changed(id.clone()));
        }
    })?;
    for r in &roots {
        w.watch(r, RecursiveMode::Recursive).with_context(|| r.display().to_string())?;
    }
    Ok(w)
}

fn drives_there(p: &Profile) -> bool {
    [&p.left, &p.right].into_iter().all(|l| match (l.local(), &l.mount) {
        (Some(path), Some(mount)) => mount_of(&path).is_some_and(|m| m.starts_with(mount)),
        _ => true,
    })
}

fn start(w: &mut Watched) {
    if w.run.is_some() {
        return;
    }
    let spawn = || -> Result<Child> { Ok(Command::new(std::env::current_exe()?).args(["run", &w.profile.id, "--watched"]).spawn()?) };
    match spawn() {
        Ok(c) => w.run = Some(c),
        Err(e) => eprintln!("{}: couldn't start: {e:#}", w.profile.name),
    }
}

/// Notes that this login has been dealt with. True the first time.
pub fn mark_login() -> bool {
    let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") else { return false };
    std::fs::File::create_new(PathBuf::from(dir).join("twinhold-login")).is_ok()
}
