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
    /// Puts everything into one dated zip file.
    Archive,
}

impl Mode {
    pub const ALL: [Mode; 4] = [Mode::Backup, Mode::Mirror, Mode::Sync, Mode::Archive];
    pub fn label(self) -> &'static str {
        match self {
            Mode::Backup => "Backup",
            Mode::Mirror => "Mirror",
            Mode::Sync => "Sync",
            Mode::Archive => "Archive",
        }
    }
    pub fn explain(self) -> &'static str {
        match self {
            Mode::Backup => "Copies new and changed files to the destination. Never deletes anything there.",
            Mode::Mirror => "Makes the destination match the source, so files you delete are deleted there too.",
            Mode::Sync => "Keeps both folders the same. Changes and deletions go both ways.",
            Mode::Archive => "Puts everything into one dated .zip file, whenever something has changed.",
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
    /// False for a run that was missed, because the computer was off, and is caught up later.
    pub fn on_time(self, started: chrono::DateTime<chrono::Local>) -> bool {
        use chrono::{Datelike, Timelike};
        let (hour, minute, today) = match self {
            Schedule::Never | Schedule::Minutes { .. } => return true,
            Schedule::Daily { hour, minute } => (hour, minute, true),
            Schedule::Weekly { day, hour, minute } => (hour, minute, u32::from(day % 7) == started.weekday().num_days_from_monday()),
        };
        let planned = u32::from(hour) * 60 + u32::from(minute);
        today && (planned..planned + 10).contains(&(started.hour() * 60 + started.minute()))
    }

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

/// What the computer does after a scheduled run.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum Power {
    #[default]
    Nothing,
    Sleep,
    Hibernate,
    ShutDown,
}

impl Power {
    pub const ALL: [Power; 4] = [Power::Nothing, Power::Sleep, Power::Hibernate, Power::ShutDown];
    pub fn label(self) -> &'static str {
        match self {
            Power::Nothing => "Leave the computer on",
            Power::Sleep => "Put it to sleep",
            Power::Hibernate => "Hibernate it",
            Power::ShutDown => "Shut it down",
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
    pub fn is_mailbox(&self) -> bool {
        self.path.trim().starts_with(crate::mailbox::PREFIX)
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

/// Fills in `{date}` and the like, so a path can change from run to run.
fn fill(path: &str, now: chrono::DateTime<chrono::Local>) -> String {
    if !path.contains('{') {
        return path.to_owned();
    }
    let dated =
        [("{date}", "%Y-%m-%d"), ("{year}", "%Y"), ("{month}", "%m"), ("{day}", "%d"), ("{hour}", "%H"), ("{week}", "%G-W%V"), ("{weekday}", "%A")];
    let path = dated.iter().fold(path.to_owned(), |p, (name, format)| p.replace(name, &now.format(format).to_string()));
    let computer = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    path.replace("{computer}", computer.trim()).replace("{user}", &std::env::var("USER").unwrap_or_default())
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
    /// How many files are copied at once.
    pub workers: u8,
    /// Where the drive allows it, only write the parts of large files that changed.
    pub delta: bool,
    /// Copy from a btrfs snapshot, so files in use are copied safely.
    pub snapshot: bool,
    /// Prints the encryption password, instead of it being saved here.
    pub password_command: String,
    /// Run when this program starts or closes.
    pub program: String,
    pub on_start: bool,
    pub on_exit: bool,
    /// Automatic runs wait for this network, if it isn't empty.
    pub network: String,
    /// Automatic runs wait until nobody has used the computer for this long.
    pub idle_minutes: u32,
    pub on_mains: bool,
    pub power: Power,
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
            workers: 4,
            delta: true,
            snapshot: false,
            password_command: String::new(),
            program: String::new(),
            on_start: false,
            on_exit: false,
            network: String::new(),
            idle_minutes: 0,
            on_mains: false,
            power: Power::Nothing,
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
        if self.right.is_mailbox() {
            bail!("Nothing can be written to a mailbox. Use it as the source.");
        }
        if self.left.is_mailbox() && !matches!(self.mode, Mode::Backup | Mode::Mirror) {
            bail!("A mailbox can only be backed up or mirrored.");
        }
        if self.mode == Mode::Archive && self.left.is_remote() {
            bail!("Only a folder on this computer can be archived.");
        }
        if self.remote_engine() && self.compare_content && self.mode != Mode::Archive {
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
        self.on_change || self.on_mount || self.on_login || self.waits_for_program()
    }

    pub fn waits_for_program(&self) -> bool {
        (self.on_start || self.on_exit) && !self.program.trim().is_empty()
    }

    /// With `{date}` and the like filled in.
    pub fn expanded(&self) -> Profile {
        let (mut p, now) = (self.clone(), chrono::Local::now());
        p.left.path = fill(&p.left.path, now);
        p.right.path = fill(&p.right.path, now);
        p
    }

    /// Whether the destination is remembered between runs.
    pub fn remembers(&self) -> bool {
        self.fast && matches!(self.mode, Mode::Backup | Mode::Mirror) && !self.left.is_mailbox()
    }

    /// Whether either side goes through rclone.
    pub fn remote_engine(&self) -> bool {
        // Archives have the zip format's own encryption and compression.
        let layered = self.mode != Mode::Archive && (self.encrypt || self.compress);
        self.left.is_remote() && !self.left.is_mailbox() || self.right.is_remote() || layered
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
    /// What the source held when the newest archive was made.
    pub fn archived(&self, id: &str) -> PathBuf {
        self.state.join("archived").join(id)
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
        for file in [self.ran(id), self.fast(id), self.hashes(id), self.archived(id)] {
            let _ = std::fs::remove_file(file);
        }
        let _ = std::fs::remove_dir_all(self.logs(id));
        Ok(())
    }

    /// Everything about these profiles except passwords, for another computer or as a backup.
    pub fn export(profiles: &[Profile]) -> Result<String> {
        Ok(serde_json::to_string_pretty(&serde_json::json!({ "twinhold": 1, "profiles": profiles }))?)
    }

    /// Adds exported profiles. Unless `keep_schedule` is set they don't run by themselves, because the
    /// file may come from someone else. `replace` overwrites a profile with the same id.
    pub fn import(&self, text: &str, keep_schedule: bool, replace: bool) -> Result<Vec<Profile>> {
        #[derive(Deserialize)]
        struct File {
            twinhold: u32,
            profiles: Vec<Profile>,
        }
        let f: File = serde_json::from_str(text).context("This isn't a file of exported TwinHold profiles")?;
        if f.twinhold != 1 {
            bail!("This file was made by a newer version of TwinHold.");
        }
        let mut all = f.profiles;
        all.iter().try_for_each(|p| p.validate().with_context(|| p.name.clone()))?;
        for p in &mut all {
            if !(replace && valid_id(&p.id)) {
                p.id.clear();
            }
            (p.left.mount, p.right.mount) = (None, None);
            if !keep_schedule {
                p.schedule = Schedule::Never;
                (p.on_change, p.on_mount, p.on_login, p.on_start, p.on_exit) = (false, false, false, false, false);
            }
            self.save(p)?;
        }
        Ok(all)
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
    /// The password of an encrypted profile, saved here or from the user's password manager.
    pub fn encryption_password(&self, p: &Profile) -> Result<String> {
        let command = p.password_command.trim();
        if command.is_empty() {
            return self
                .password(&p.id)
                .context("This profile is encrypted, but its password isn't saved on this computer. Enter it in the profile's settings.");
        }
        let out = std::process::Command::new("sh").args(["-c", command]).stdin(std::process::Stdio::null()).output()?;
        let text = String::from_utf8(out.stdout).ok();
        let first = text.as_deref().and_then(|t| t.lines().next()).filter(|l| !l.is_empty() && out.status.success());
        let Some(password) = first else {
            bail!("The password command didn't give a password. {}", String::from_utf8_lossy(&out.stderr).trim());
        };
        Ok(password.to_owned())
    }
    pub fn forget_password(&self, id: &str) -> Result<()> {
        match std::fs::remove_file(self.secret_path(id)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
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
    let path = real(path);
    let best = mounts().into_iter().map(|(m, _)| m).filter(|m| path.starts_with(m)).max_by_key(|m| m.as_os_str().len())?;
    (best != Path::new("/")).then_some(best)
}

/// Every mount point, with its filesystem's options.
pub fn mounts() -> Vec<(PathBuf, String)> {
    let table = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let options = |l: &str| l.rsplit(' ').next().unwrap_or_default().to_owned();
    table.lines().filter_map(|l| Some((unescape(l.split(' ').nth(4)?), options(l)))).collect()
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
    fn paths_can_hold_the_date() {
        use chrono::TimeZone;
        let t = chrono::Local.with_ymd_and_hms(2027, 1, 3, 9, 5, 0).unwrap();
        assert_eq!(fill("/b/{year}/{month}/{date} {hour} {week} {weekday}/{other}", t), "/b/2027/01/2027-01-03 09 2026-W53 Sunday/{other}");
    }

    #[test]
    fn late_runs_are_told_from_those_on_time() {
        use chrono::TimeZone;
        let at = |d, h, m| chrono::Local.with_ymd_and_hms(2026, 12, d, h, m, 5).unwrap();
        let daily = Schedule::Daily { hour: 23, minute: 5 };
        assert!(daily.on_time(at(18, 23, 5)) && daily.on_time(at(18, 23, 9)));
        assert!(!daily.on_time(at(18, 8, 0)) && !daily.on_time(at(18, 23, 30)));
        let friday = Schedule::Weekly { day: 4, hour: 9, minute: 0 };
        assert!(friday.on_time(at(18, 9, 1)) && !friday.on_time(at(19, 9, 1)));
    }

    #[test]
    fn imported_profiles_do_not_start_by_themselves() {
        let t = tempfile::tempdir().unwrap();
        let d = Dirs { config: t.path().join("c"), state: t.path().join("s") };
        let loc = |p: &str| Location { path: p.into(), mount: None };
        let mut p = Profile { name: "X".into(), left: loc("/a"), right: loc("/b"), on_change: true, ..Default::default() };
        p.schedule = Schedule::Daily { hour: 1, minute: 2 };
        d.save(&mut p).unwrap();
        let text = Dirs::export(std::slice::from_ref(&p)).unwrap();
        let got = d.import(&text, false, false).unwrap();
        assert!(got[0].id == "x-2" && got[0].schedule == Schedule::Never && !got[0].watched());
        assert_eq!(d.import(&text, true, true).unwrap(), [p.clone()]);
        assert_eq!(d.load().0.len(), 2);
        assert!(d.import("{}", true, true).is_err());
        assert!(d.import(&text.replace("\"/b\"", "\"/a\""), false, false).is_err() && d.load().0.len() == 2);
    }

    #[test]
    fn passwords_can_come_from_a_command() {
        let t = tempfile::tempdir().unwrap();
        let d = Dirs { config: t.path().join("c"), state: t.path().join("s") };
        let ask = |c: &str| d.encryption_password(&Profile { id: "x".into(), password_command: c.into(), ..Default::default() });
        assert!(ask("").is_err() && ask("echo no >&2; exit 1").is_err() && ask("true").is_err());
        assert_eq!(ask("printf ' a b\nnote\n'").unwrap(), " a b");
    }

    #[test]
    fn unescapes_mount_points() {
        assert_eq!(unescape("/run/media/My\\040Disk"), PathBuf::from("/run/media/My Disk"));
    }
}
