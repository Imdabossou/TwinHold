//! Profiles and where they are kept on disk.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Copies new and changed files from left to right. Never deletes.
    #[default]
    Backup,
    /// Makes the right side identical to the left, including deletions.
    Mirror,
    /// Carries changes and deletions both ways.
    Sync,
}

impl Mode {
    pub const ALL: [Mode; 3] = [Mode::Backup, Mode::Mirror, Mode::Sync];
    pub fn label(self) -> &'static str {
        match self {
            Mode::Backup => "Backup",
            Mode::Mirror => "Mirror",
            Mode::Sync => "Sync",
        }
    }
    pub fn explain(self) -> &'static str {
        match self {
            Mode::Backup => "Copies new and changed files to the destination. Never deletes anything there.",
            Mode::Mirror => "Makes the destination match the source, so files you delete are deleted there too.",
            Mode::Sync => "Keeps both folders the same. Changes and deletions go both ways.",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum Conflict {
    #[default]
    KeepBoth,
    Newer,
    Left,
    Right,
    Skip,
}

impl Conflict {
    pub const ALL: [Conflict; 5] = [Conflict::KeepBoth, Conflict::Newer, Conflict::Left, Conflict::Right, Conflict::Skip];
    pub fn label(self) -> &'static str {
        match self {
            Conflict::KeepBoth => "Keep both files",
            Conflict::Newer => "Use the newer file",
            Conflict::Left => "Use the left file",
            Conflict::Right => "Use the right file",
            Conflict::Skip => "Leave it for me to decide",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase", tag = "every")]
pub enum Schedule {
    #[default]
    Never,
    Minutes {
        n: u32,
    },
    Daily {
        hour: u8,
        minute: u8,
    },
    Weekly {
        /// 0 is Monday.
        day: u8,
        hour: u8,
        minute: u8,
    },
}

pub const DAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];

impl Schedule {
    pub fn describe(self) -> String {
        match self {
            Schedule::Never => "Only when started by hand".into(),
            Schedule::Minutes { n } if n % 60 == 0 => format!("Every {} h", n / 60),
            Schedule::Minutes { n } => format!("Every {n} min"),
            Schedule::Daily { hour, minute } => format!("Daily at {hour:02}:{minute:02}"),
            Schedule::Weekly { day, hour, minute } => format!("{}s at {hour:02}:{minute:02}", DAYS[usize::from(day % 7)]),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
#[serde(default)]
pub struct Location {
    /// A folder (`/…` or `~/…`) or an rclone path (`remote:folder`).
    pub path: String,
    /// The drive the folder was on when the profile was saved. A run stops if it isn't mounted,
    /// so a backup never lands in the empty mount point underneath.
    pub mount: Option<PathBuf>,
}

impl Location {
    pub fn is_remote(&self) -> bool {
        is_remote(&self.path)
    }
    pub fn local(&self) -> Option<PathBuf> {
        if self.is_remote() {
            return None;
        }
        Some(expand(&self.path))
    }
}

pub fn expand(path: &str) -> PathBuf {
    let path = path.trim();
    if path == "~" {
        return home();
    }
    match path.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None => PathBuf::from(path),
    }
}

pub fn is_remote(path: &str) -> bool {
    let path = path.trim();
    // rclone also takes a remote described on the spot, like `:sftp,host=example.com:folder`.
    path.len() > 1 && path.starts_with(':')
        || !path.starts_with(['/', '~', '.']) && path.split_once(':').is_some_and(|(name, _)| !name.is_empty() && !name.contains('/'))
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum Email {
    #[default]
    Never,
    Problems,
    Always,
}

impl Email {
    pub const ALL: [Email; 3] = [Email::Never, Email::Problems, Email::Always];
    pub fn label(self) -> &'static str {
        match self {
            Email::Never => "Never",
            Email::Problems => "When something goes wrong",
            Email::Always => "After every run",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub group: String,
    pub mode: Mode,
    pub left: Location,
    pub right: Location,
    /// Patterns to leave out, one per line, in .gitignore syntax.
    pub exclude: String,
    /// 0 means no limit.
    pub max_size_mb: u64,
    /// Compare what's in the files, not just size and date.
    pub compare_content: bool,
    /// Read every copy back and compare it.
    pub verify: bool,
    pub conflict: Conflict,
    pub versions: bool,
    /// How many old versions of each file to keep. 0 means no limit.
    pub keep_versions: u32,
    /// Remove old versions after this many days. 0 means never.
    pub keep_days: u32,
    /// Stop if more than this share of a side's files would be replaced or deleted. 0 turns it off.
    pub max_change_percent: u8,
    pub encrypt: bool,
    pub schedule: Schedule,
    pub before: String,
    pub after: String,
    pub notify_success: bool,
    /// Run once files have stopped changing for `change_delay` seconds.
    pub on_change: bool,
    pub change_delay: u32,
    /// Run when the drive either side is on gets connected.
    pub on_mount: bool,
    pub on_login: bool,
    pub compress: bool,
    /// kB per second, 0 for no limit.
    pub speed_limit: u32,
    /// Remember what the destination holds instead of looking through it on every run.
    pub fast: bool,
    /// Move files at the destination that were moved or renamed at the source.
    pub detect_moves: bool,
    pub email: Email,
    /// A Rhai script with a decide(file) function.
    pub script: String,
    /// Automatic runs only start between these hours. The same hour twice means any time.
    pub from_hour: u8,
    pub to_hour: u8,
}

impl Default for Profile {
    fn default() -> Self {
        Profile {
            id: String::new(),
            name: String::new(),
            group: String::new(),
            mode: Mode::Backup,
            left: Location::default(),
            right: Location::default(),
            exclude: "lost+found/\n.Trash-*/\n".into(),
            max_size_mb: 0,
            compare_content: false,
            verify: false,
            conflict: Conflict::KeepBoth,
            versions: true,
            keep_versions: 10,
            keep_days: 0,
            max_change_percent: 50,
            encrypt: false,
            schedule: Schedule::Never,
            before: String::new(),
            after: String::new(),
            notify_success: false,
            on_change: false,
            change_delay: 10,
            on_mount: false,
            on_login: false,
            compress: false,
            speed_limit: 0,
            fast: false,
            detect_moves: true,
            email: Email::Never,
            script: String::new(),
            from_hour: 0,
            to_hour: 0,
        }
    }
}

impl Profile {
    /// Everything that can be checked without touching the two sides.
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            bail!("Give the profile a name.");
        }
        for (loc, side) in [(&self.left, "first"), (&self.right, "second")] {
            if loc.path.trim().is_empty() {
                bail!("Choose the {side} folder.");
            }
            if let Some(p) = loc.local()
                && !p.is_absolute()
            {
                bail!("{} isn't a full path. Start it with / or ~/, or use remote:folder for an rclone remote.", loc.path);
            }
        }
        if self.remote_engine() && self.compare_content {
            bail!("Comparing file contents only works between two unencrypted folders on this computer.");
        }
        crate::filter::Filter::new(self)?;
        crate::script::validate(&self.script)?;
        if let (Some(a), Some(b)) = (self.left.local(), self.right.local()) {
            let (a, b) = (real(&a), real(&b));
            if a == b {
                bail!("Both sides are the same folder.");
            }
            if a.starts_with(&b) || b.starts_with(&a) {
                bail!("One folder is inside the other. Choose two separate folders.");
            }
        } else if self.left.path.trim().trim_end_matches('/') == self.right.path.trim().trim_end_matches('/') {
            bail!("Both sides are the same folder.");
        }
        Ok(())
    }

    pub fn allowed_now(&self) -> bool {
        use chrono::Timelike;
        self.allowed_at(chrono::Local::now().hour() as u8)
    }

    fn allowed_at(&self, hour: u8) -> bool {
        let (from, to) = (self.from_hour, self.to_hour);
        if from <= to { from == to || (from..to).contains(&hour) } else { hour >= from || hour < to }
    }

    /// Whether the background watcher has anything to do for this profile.
    pub fn watched(&self) -> bool {
        self.on_change || self.on_mount || self.on_login
    }

    /// Whether either side goes through rclone.
    pub fn remote_engine(&self) -> bool {
        self.left.is_remote() || self.right.is_remote() || self.encrypt || self.compress
    }
}

/// The real path, resolving links in the part that exists.
fn real(p: &Path) -> PathBuf {
    let mut rest = vec![];
    let mut cur = p;
    loop {
        if let Ok(base) = cur.canonicalize() {
            return rest.iter().rev().fold(base, |acc: PathBuf, part| acc.join(part));
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                cur = parent;
            }
            _ => return p.to_owned(),
        }
    }
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home().join(fallback))
}

/// Where profiles, secrets, sync state and logs live.
#[derive(Clone, Debug)]
pub struct Dirs {
    pub config: PathBuf,
    pub state: PathBuf,
}

impl Dirs {
    pub fn user() -> Dirs {
        Dirs { config: xdg("XDG_CONFIG_HOME", ".config").join("twinhold"), state: xdg("XDG_STATE_HOME", ".local/state").join("twinhold") }
    }

    fn profile_path(&self, id: &str) -> PathBuf {
        self.config.join("profiles").join(format!("{id}.json"))
    }
    fn secret_path(&self, id: &str) -> PathBuf {
        self.config.join("secrets").join(id)
    }
    pub fn sync_state(&self, id: &str) -> PathBuf {
        self.state.join("sync").join(format!("{id}.json"))
    }
    /// What the destination held after the last run, for fast backups.
    pub fn fast(&self, id: &str) -> PathBuf {
        self.state.join("fast").join(format!("{id}.json"))
    }
    /// Checksums for noticing files that go bad.
    pub fn hashes(&self, id: &str) -> PathBuf {
        self.state.join("hashes").join(format!("{id}.json"))
    }
    /// Which two folders this profile last ran on successfully.
    pub fn ran(&self, id: &str) -> PathBuf {
        self.state.join("ran").join(id)
    }
    pub fn logs(&self, id: &str) -> PathBuf {
        self.state.join("logs").join(id)
    }
    pub fn lock(&self, id: &str) -> PathBuf {
        self.state.join("locks").join(id)
    }

    /// All profiles, plus a message for each file that couldn't be read.
    pub fn load(&self) -> (Vec<Profile>, Vec<String>) {
        let (mut profiles, mut errors) = (vec![], vec![]);
        for e in std::fs::read_dir(self.config.join("profiles")).into_iter().flatten().flatten() {
            let path = e.path();
            if path.extension().is_none_or(|x| x != "json") {
                continue;
            }
            let stem = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            let read = || -> Result<Profile> { Ok(serde_json::from_slice(&std::fs::read(&path)?)?) };
            match read() {
                Ok(p) if valid_id(&stem) => profiles.push(Profile { id: stem, ..p }),
                Ok(_) => errors.push(format!("{} has an unexpected file name", path.display())),
                Err(err) => errors.push(format!("{}: {err}", path.display())),
            }
        }
        profiles.sort_by_key(|p| (p.group.to_lowercase(), p.name.to_lowercase(), p.id.clone()));
        (profiles, errors)
    }

    /// Finds a profile by id, or by name ignoring case.
    pub fn find(&self, key: &str) -> Result<Profile> {
        let (profiles, _) = self.load();
        if let Some(p) = profiles.iter().find(|p| p.id == key) {
            return Ok(p.clone());
        }
        let mut named = profiles.iter().filter(|p| p.name.eq_ignore_ascii_case(key));
        match (named.next(), named.next()) {
            (Some(p), None) => Ok(p.clone()),
            (Some(_), Some(_)) => bail!("More than one profile is called \"{key}\". Use its id from `twinhold list`."),
            _ => bail!("There's no profile called \"{key}\". Run `twinhold list` to see them."),
        }
    }

    pub fn save(&self, p: &mut Profile) -> Result<()> {
        p.validate()?;
        if p.id.is_empty() {
            p.id = self.new_id(&p.name);
        }
        let old = std::fs::read(self.profile_path(&p.id)).ok().and_then(|b| serde_json::from_slice::<Profile>(&b).ok());
        let (old_left, old_right) = old.map(|o| (o.left, o.right)).unwrap_or_default();
        for (loc, old) in [(&mut p.left, old_left), (&mut p.right, old_right)] {
            let now = loc.local().and_then(|path| mount_of(&path));
            // Saving while the drive is unplugged mustn't forget which drive it was.
            let unplugged = loc.path == old.path && old.mount.as_ref().is_some_and(|m| now.as_ref().is_none_or(|n| !n.starts_with(m)));
            loc.mount = if unplugged { old.mount } else { now };
        }
        write_private(&self.profile_path(&p.id), &serde_json::to_vec_pretty(p)?)
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        std::fs::remove_file(self.profile_path(id))?;
        let _ = std::fs::remove_file(self.secret_path(id));
        let _ = std::fs::remove_file(self.sync_state(id));
        for file in [self.ran(id), self.fast(id), self.hashes(id)] {
            let _ = std::fs::remove_file(file);
        }
        let _ = std::fs::remove_dir_all(self.logs(id));
        Ok(())
    }

    fn new_id(&self, name: &str) -> String {
        let slug: String = name.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
        let slug = slug.split('-').filter(|s| !s.is_empty()).collect::<Vec<_>>().join("-");
        let slug: String = if slug.is_empty() { "profile".into() } else { slug.chars().take(40).collect() };
        let free = |id: &String| !self.profile_path(id).exists();
        std::iter::once(slug.clone()).chain((2..).map(|n| format!("{slug}-{n}"))).find(free).unwrap()
    }

    pub fn password(&self, id: &str) -> Option<String> {
        std::fs::read_to_string(self.secret_path(id)).ok().filter(|s| !s.is_empty())
    }
    pub fn set_password(&self, id: &str, password: &str) -> Result<()> {
        write_private(&self.secret_path(id), password.as_bytes())
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Writes through a temporary file, so a crash never leaves half a file, readable only by the user.
pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = path.parent().context("no parent folder")?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let tmp = dir.join(format!(".{}.{}.tmp", path.file_name().unwrap_or_default().to_string_lossy(), std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let write = || -> Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    };
    write().inspect_err(|_| drop(std::fs::remove_file(&tmp))).with_context(|| format!("Couldn't write {}", path.display()))
}

/// The mount point holding `path`, unless it's the root filesystem.
pub fn mount_of(path: &Path) -> Option<PathBuf> {
    let table = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    let path = real(path);
    let best = table.lines().filter_map(|l| l.split(' ').nth(4)).map(unescape).filter(|m| path.starts_with(m)).max_by_key(|m| m.as_os_str().len())?;
    (best != Path::new("/")).then_some(best)
}

/// mountinfo writes spaces and other odd characters as octal, like `\040`.
fn unescape(s: &str) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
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
    PathBuf::from(std::ffi::OsString::from_vec(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_remotes_from_folders() {
        assert!(is_remote("nas:backups/pc"));
        assert!(is_remote("s3:"));
        assert!(is_remote(":sftp,host='a/b':x"));
        assert!(!is_remote("/mnt/a:b"));
        assert!(!is_remote("~/x:y"));
        assert!(!is_remote("folder/a:b"));
    }

    #[test]
    fn refuses_overlapping_folders() {
        let t = tempfile::tempdir().unwrap();
        let make = |l: &str, r: &str| Profile {
            name: "x".into(),
            left: Location { path: t.path().join(l).display().to_string(), mount: None },
            right: Location { path: t.path().join(r).display().to_string(), mount: None },
            ..Default::default()
        };
        std::fs::create_dir_all(t.path().join("a")).unwrap();
        std::os::unix::fs::symlink(t.path().join("a"), t.path().join("link")).unwrap();
        assert!(make("a", "b").validate().is_ok());
        assert!(make("a", "a/b").validate().is_err());
        assert!(make("a/b", "a").validate().is_err());
        assert!(make("a", "link/new").validate().is_err());
        assert!(make("a", "ab").validate().is_ok());
    }

    #[test]
    fn saves_loads_and_names_profiles() {
        let t = tempfile::tempdir().unwrap();
        let d = Dirs { config: t.path().join("c"), state: t.path().join("s") };
        for _ in 0..2 {
            let mut p = Profile {
                name: "My Docs!".into(),
                left: Location { path: "/a".into(), mount: None },
                right: Location { path: "nas:b".into(), mount: None },
                ..Default::default()
            };
            d.save(&mut p).unwrap();
        }
        let (all, errors) = d.load();
        assert!(errors.is_empty());
        assert_eq!(all.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["my-docs", "my-docs-2"]);
        assert!(d.find("my docs!").is_err(), "ambiguous");
        assert!(d.find("my-docs-2").is_ok());
    }

    #[test]
    fn saving_with_the_drive_unplugged_keeps_its_mount_point() {
        let t = tempfile::tempdir().unwrap();
        let d = Dirs { config: t.path().join("c"), state: t.path().join("s") };
        let loc = |p: &str| Location { path: p.into(), mount: None };
        let mut p = Profile { name: "x".into(), left: loc("/a"), right: loc("/not-mounted/b"), ..Default::default() };
        d.save(&mut p).unwrap();
        p.right.mount = Some("/not-mounted".into());
        write_private(&d.profile_path(&p.id), &serde_json::to_vec(&p).unwrap()).unwrap();
        p.right.mount = None;
        d.save(&mut p).unwrap();
        assert_eq!(p.right.mount, Some("/not-mounted".into()));
        p.right.path = "/elsewhere".into();
        d.save(&mut p).unwrap();
        assert_eq!(p.right.mount, None);
    }

    #[test]
    fn allowed_hours_can_cross_midnight() {
        let at = |from_hour, to_hour, h| Profile { from_hour, to_hour, ..Default::default() }.allowed_at(h);
        assert!(at(0, 0, 13) && at(9, 17, 9) && at(9, 17, 16) && at(22, 6, 23) && at(22, 6, 5));
        assert!(!at(9, 17, 17) && !at(9, 17, 3) && !at(22, 6, 6) && !at(22, 6, 12));
    }

    #[test]
    fn unescapes_mount_points() {
        assert_eq!(unescape("/run/media/My\\040Disk"), PathBuf::from("/run/media/My Disk"));
    }
}
