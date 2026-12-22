//! The background watcher: starts runs when files change, a drive appears, or the user logs in.
//! Each run is its own process, so a crash or a long run never holds up the others.

use crate::conditions::programs;
use crate::model::{Dirs, Mode, Profile, mount_of};
use anyhow::{Context, Result};
use notify::event::ModifyKind;
use notify::{EventKind, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};
use twinhold_link::files::Filter;

const TICK: Duration = Duration::from_secs(2);
/// Going through a large folder again and again would keep the computer busy.
const RETRY: Duration = Duration::from_secs(300);

enum Event {
    Changed(String),
    /// Too much happened to report it all.
    Lost(String),
    /// A watched folder itself was moved or deleted.
    Gone(String),
    Profiles,
}

struct Watched {
    profile: Profile,
    /// Dropping it stops the events.
    _watcher: Option<notify::RecommendedWatcher>,
    changed: Option<Instant>,
    mounted: bool,
    /// The program the profile waits for is running.
    program: bool,
    /// Watching failed, for example because the system has a limit. When to try again.
    retry: Option<Instant>,
    /// A watched folder was moved or deleted, or wasn't there yet. Another may take its name.
    gone: bool,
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
        for w in all.values_mut().filter(|w| w.profile.on_login) {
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
            Event::Gone(id) => {
                if let Some(w) = all.get_mut(&id) {
                    w.gone = true;
                }
            }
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
    let programs = if all.values().any(|w| w.profile.waits_for_program()) { programs() } else { HashSet::new() };
    for w in all.values_mut() {
        if w.run.as_mut().is_some_and(|c| !matches!(c.try_wait(), Ok(None))) {
            w.run = None;
        }
        let now = drives_there(&w.profile);
        let appeared = now && !w.mounted;
        w.mounted = now;
        let back = now && w.gone && w.profile.on_change && !missing(&w.profile);
        if back {
            w.changed = Some(Instant::now());
        }
        if appeared || back || now && w.retry.is_some_and(|t| t <= Instant::now()) {
            *w = Watched { run: w.run.take(), changed: w.changed, ..watch(w.profile.clone(), tx) };
        }
        let program = is_running(&w.profile, &programs);
        let (began, ended) = (program && !w.program, !program && w.program);
        w.program = program;
        // Runs wait by themselves for the allowed hours and other conditions.
        if appeared && w.profile.on_mount || w.mounted && (began && w.profile.on_start || ended && w.profile.on_exit) {
            start(w);
        }
        let quiet = Duration::from_secs(w.profile.change_delay.max(1).into());
        // Changes during a run wait for it to finish, then get a run of their own.
        if w.run.is_none() && w.mounted && w.changed.is_some_and(|t| t.elapsed() >= quiet) {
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
            let (run, changed) = all.remove(&p.id).map_or((None, None), |w| (w.run, w.changed.filter(|_| p.on_change)));
            all.insert(p.id.clone(), Watched { run, changed, ..watch(p, tx) });
        }
    }
}

fn watch(p: Profile, tx: &Sender<Event>) -> Watched {
    let program = p.waits_for_program() && is_running(&p, &programs());
    let mut w = Watched { mounted: drives_there(&p), program, _watcher: None, changed: None, retry: None, gone: missing(&p), run: None, profile: p };
    if w.profile.on_change && w.mounted {
        match watch_files(&w.profile, tx) {
            Ok(x) => w._watcher = Some(x),
            Err(e) => {
                eprintln!("{}: can't watch for changes: {e:#}", w.profile.name);
                w.retry = Some(Instant::now() + RETRY);
            }
        }
    }
    w
}

/// The folders on this computer whose changes count.
fn roots(p: &Profile) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = p.left.local().into_iter().collect();
    if p.mode == Mode::Sync && !p.encrypt && !p.compress {
        roots.extend(p.right.local());
    }
    roots
}

fn missing(p: &Profile) -> bool {
    roots(p).iter().any(|r| !r.is_dir())
}

fn watch_files(p: &Profile, tx: &Sender<Event>) -> Result<notify::RecommendedWatcher> {
    let roots: Vec<PathBuf> = roots(p).iter().map(|r| r.canonicalize().with_context(|| r.display().to_string())).collect::<Result<_>>()?;
    anyhow::ensure!(!roots.is_empty(), "only folders on this computer can be watched");
    let (filter, inside, tx, id) = (Filter::new(&p.exclude)?, roots.clone(), tx.clone(), p.id.clone());
    let tell = move |e: notify::Result<notify::Event>| {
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
        if matches!(e.kind, EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))) && e.paths.iter().any(|p| inside.contains(p)) {
            let _ = tx.send(Event::Gone(id.clone()));
            return;
        }
        let counts = |path: &PathBuf| {
            let rel = inside.iter().find_map(|r| path.strip_prefix(r).ok());
            rel.is_some_and(|r| !r.as_os_str().is_empty() && !filter.ignores(&r.to_string_lossy()))
        };
        if e.paths.iter().any(counts) {
            let _ = tx.send(Event::Changed(id.clone()));
        }
    };
    // Links aren't followed when copying either, and one may lead to the whole computer.
    let mut w = notify::RecommendedWatcher::new(tell, notify::Config::default().with_follow_symlinks(false))?;
    for r in &roots {
        w.watch(r, RecursiveMode::Recursive).with_context(|| r.display().to_string())?;
    }
    Ok(w)
}

/// The system cuts off program names after 15 letters.
fn is_running(p: &Profile, programs: &HashSet<String>) -> bool {
    let name = p.program.trim();
    p.waits_for_program() && (programs.contains(name) || programs.contains(&name.chars().take(15).collect::<String>()))
}

pub fn drives_there(p: &Profile) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Location;
    use std::fs;

    #[test]
    fn links_are_not_followed_and_a_new_folder_is_noticed() {
        let t = tempfile::tempdir().unwrap();
        let at = |p: &str| t.path().join(p);
        for d in ["src", "outside"] {
            fs::create_dir(at(d)).unwrap();
        }
        std::os::unix::fs::symlink(at("outside"), at("src/link")).unwrap();
        let loc = |p: &str| Location { path: at(p).display().to_string(), mount: None };
        let p = Profile { id: "x".into(), on_change: true, left: loc("src"), right: loc("dst"), ..Default::default() };
        let (tx, rx) = channel();
        let w = watch(p.clone(), &tx);
        assert!(w._watcher.is_some() && !w.gone);
        fs::write(at("outside/f"), "1").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        fs::write(at("src/f"), "1").unwrap();
        assert!(matches!(rx.recv_timeout(Duration::from_secs(5)), Ok(Event::Changed(id)) if id == "x"));
        fs::rename(at("src"), at("before")).unwrap();
        assert!(missing(&p));
        let start = Instant::now();
        while !matches!(rx.recv_timeout(Duration::from_secs(5)), Ok(Event::Gone(_))) {
            assert!(start.elapsed().as_secs() < 5);
        }
        // Another folder with the same name is watched again, and counts as a change.
        fs::create_dir(at("src")).unwrap();
        let dirs = crate::model::Dirs { config: at("config"), state: at("state") };
        let mut all = HashMap::from([("x".to_owned(), Watched { gone: true, ..w })]);
        step(&dirs, &mut all, &tx, &rx);
        assert!(!all["x"].gone && all["x"].changed.is_some());
        fs::write(at("src/g"), "1").unwrap();
        assert!(matches!(rx.recv_timeout(Duration::from_secs(5)), Ok(Event::Changed(_))));
    }
}
