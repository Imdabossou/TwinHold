//! End-to-end runs on real folders. The rclone ones are skipped where rclone isn't installed.

use super::*;
use crate::model::Conflict;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

struct Env {
    t: tempfile::TempDir,
    dirs: Dirs,
    p: Profile,
}

impl Env {
    fn new(mode: Mode) -> Env {
        let t = tempfile::tempdir().unwrap();
        let dirs = Dirs { config: t.path().join("config"), state: t.path().join("state") };
        let loc = |n: &str| Location { path: t.path().join(n).display().to_string(), mount: None };
        fs::create_dir(t.path().join("l")).unwrap();
        fs::create_dir(t.path().join("r")).unwrap();
        let p = Profile { id: "test".into(), name: "Test".into(), mode, left: loc("l"), right: loc("r"), verify: true, ..Default::default() };
        Env { t, dirs, p }
    }
    fn at(&self, p: &str) -> PathBuf {
        self.t.path().join(p)
    }
    fn put(&self, p: &str, text: &str) {
        let path = self.at(p);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    fn age(&self, p: &str, secs: u64) {
        fs::File::options()
            .write(true)
            .open(self.at(p))
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(secs))
            .unwrap();
    }
    fn get(&self, p: &str) -> Option<String> {
        fs::read_to_string(self.at(p)).ok()
    }
    fn run_with(&self, opt: Options) -> Report {
        run(&self.dirs, &self.p, opt, &Progress::default())
    }
    fn ok(&self) -> Report {
        let r = self.run_with(Options::default());
        assert_eq!(r.status, Status::Ok, "{r:?}");
        r
    }
    /// Paths on one side, without TwinHold's own folder.
    fn tree(&self, side: &str) -> Vec<String> {
        let f = Filter::new(&Profile::default().exclude).unwrap();
        Store::Local(self.at(side)).scan(&f, true, &Meter::default()).unwrap().entries.into_keys().collect()
    }
    fn versions(&self) -> Vec<Version> {
        versions(&self.dirs, &self.p).unwrap()
    }
}

#[test]
fn backup_copies_everything_then_settles() {
    let e = Env::new(Mode::Backup);
    e.put("l/a/b/file.txt", "hello");
    e.put("l/odd name ü 'x'.txt", "odd");
    fs::create_dir(e.at("l/empty")).unwrap();
    std::os::unix::fs::symlink("a/b/file.txt", e.at("l/link")).unwrap();
    fs::set_permissions(e.at("l/a/b/file.txt"), fs::Permissions::from_mode(0o750)).unwrap();
    fs::set_permissions(e.at("l/a/b"), fs::Permissions::from_mode(0o555)).unwrap();
    assert_eq!(e.ok().copied, 3);
    assert_eq!(e.tree("l"), e.tree("r"));
    assert_eq!(fs::metadata(e.at("r/a/b/file.txt")).unwrap().permissions().mode() & 0o777, 0o750);
    assert_eq!(fs::metadata(e.at("r/a/b")).unwrap().permissions().mode() & 0o777, 0o755, "always writable by the owner");
    assert_eq!(fs::read_link(e.at("r/link")).unwrap(), PathBuf::from("a/b/file.txt"));
    let again = e.ok();
    assert_eq!((again.copied, again.deleted), (0, 0));
    for s in ["l", "r"] {
        fs::set_permissions(e.at(s).join("a/b"), fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn replaced_and_deleted_files_can_be_restored() {
    let mut e = Env::new(Mode::Mirror);
    e.p.max_change_percent = 0;
    e.put("l/d/a.txt", "one");
    e.put("l/b.txt", "b");
    e.ok();
    e.put("l/d/a.txt", "second");
    fs::remove_file(e.at("l/b.txt")).unwrap();
    let r = e.ok();
    assert_eq!((r.copied, r.deleted), (1, 1));
    assert_eq!(e.tree("r"), ["d", "d/a.txt"]);
    let v = e.versions();
    assert_eq!(v.len(), 2);
    for v in &v {
        restore_version(&e.dirs, &e.p, v).unwrap();
    }
    assert_eq!(e.get("l/d/a.txt").unwrap(), "one");
    assert_eq!(e.get("l/b.txt").unwrap(), "b");
    // What the restore replaced is kept as well.
    assert_eq!(versions_on(&Store::Local(e.at("l")), Side::Left).unwrap().len(), 1);
}

#[test]
fn old_versions_are_limited() {
    let mut e = Env::new(Mode::Backup);
    e.p.keep_versions = 2;
    for i in 0..6 {
        e.put("l/sub/a.txt", &"x".repeat(i + 1));
        e.ok();
    }
    let sizes: Vec<u64> = e.versions().iter().map(|v| v.entry.size).collect();
    assert_eq!(sizes, [5, 4]);
    assert_eq!(fs::read_dir(e.at("r/.twinhold/versions")).unwrap().count(), 2, "emptied folders go too");
}

#[test]
fn sync_round_trip() {
    let e = Env::new(Mode::Sync);
    for f in ["l/one", "l/two", "l/dir/x", "r/three"] {
        e.put(f, f);
    }
    e.ok();
    assert_eq!(e.tree("l"), e.tree("r"));
    assert_eq!(e.tree("l").len(), 5);
    fs::remove_file(e.at("l/one")).unwrap();
    fs::remove_dir_all(e.at("r/dir")).unwrap();
    e.put("r/two", "edited on the right");
    let r = e.ok();
    assert_eq!((r.copied, r.deleted), (1, 2));
    assert_eq!(e.tree("l"), ["three", "two"]);
    assert_eq!(e.tree("r"), ["three", "two"]);
    assert_eq!(e.get("l/two").unwrap(), "edited on the right");
    let r = e.ok();
    assert_eq!((r.copied, r.deleted), (0, 0));
}

#[test]
fn sync_conflict_keeps_both_files() {
    let e = Env::new(Mode::Sync);
    e.put("l/d/note.txt", "left text");
    e.put("r/d/note.txt", "right");
    e.age("r/d/note.txt", 100);
    e.ok();
    assert_eq!(e.tree("l"), e.tree("r"));
    assert_eq!(e.get("r/d/note.txt").unwrap(), "left text");
    let other = e.tree("l").into_iter().find(|p| p.contains("(conflict ")).unwrap();
    assert_eq!(e.get(&format!("l/{other}")).unwrap(), "right");
    assert_eq!(e.ok().copied, 0, "settled");
    // Both are known now, so a deletion carries over.
    fs::remove_file(e.at(&format!("l/{other}"))).unwrap();
    assert_eq!(e.ok().deleted, 1);
}

#[test]
fn first_sync_of_identical_files_with_other_dates_is_not_a_conflict() {
    let e = Env::new(Mode::Sync);
    e.put("l/a", "same");
    e.put("r/a", "same");
    e.age("r/a", 5000);
    assert_eq!(e.ok().copied, 0);
    e.put("r/a", "new!");
    assert_eq!(e.ok().copied, 1);
    assert_eq!(e.get("l/a").unwrap(), "new!");
}

#[test]
fn skipped_conflict_stays_a_conflict() {
    let mut e = Env::new(Mode::Sync);
    e.p.conflict = Conflict::Skip;
    e.put("l/a", "left one");
    e.put("r/a", "right");
    for _ in 0..2 {
        let r = e.run_with(Options::default());
        assert_eq!((r.status, r.conflicts, r.copied), (Status::Problems, 1, 0));
    }
}

#[test]
fn emptied_source_stops_the_mirror() {
    let e = Env::new(Mode::Mirror);
    for i in 0..15 {
        e.put(&format!("l/f{i}"), "x");
    }
    e.ok();
    fs::remove_dir_all(e.at("l")).unwrap();
    assert_eq!(e.run_with(Options::default()).status, Status::Failed, "missing source");
    fs::create_dir(e.at("l")).unwrap();
    assert_eq!(e.run_with(Options::default()).status, Status::Failed, "empty source");
    assert_eq!(e.tree("r").len(), 15);
    let r = e.run_with(Options { force: true, ..Default::default() });
    assert_eq!((r.status, r.deleted), (Status::Ok, 15));
    assert_eq!(e.versions().len(), 15);
}

#[test]
fn vanished_destination_is_not_recreated() {
    let e = Env::new(Mode::Sync);
    e.put("l/a", "x");
    e.ok();
    fs::remove_dir_all(e.at("r")).unwrap();
    for _ in 0..3 {
        assert_eq!(e.run_with(Options::default()).status, Status::Failed);
        assert!(!e.at("r").exists());
    }
    assert!(e.get("l/a").is_some());
}

#[test]
fn a_new_destination_is_created_after_changing_the_path() {
    let mut e = Env::new(Mode::Sync);
    e.put("l/a", "x");
    e.ok();
    e.p.right.path = e.at("r2").display().to_string();
    e.ok();
    assert_eq!(e.tree("r2"), ["a"]);
}

#[test]
fn recent_temporary_files_are_left_alone() {
    let e = Env::new(Mode::Mirror);
    e.put("l/a", "x");
    e.put("r/.twinhold-tmp-1-1", "another run's work");
    e.ok();
    assert!(e.at("r/.twinhold-tmp-1-1").exists());
    assert_eq!(e.tree("r"), ["a"]);
}

#[test]
fn unmounted_drive_stops_the_run() {
    let mut e = Env::new(Mode::Backup);
    e.put("l/a", "x");
    e.p.right.mount = Some(e.at("r"));
    let r = e.run_with(Options::default());
    assert!(r.message.contains("isn't mounted"), "{}", r.message);
    assert!(e.tree("r").is_empty());
}

#[test]
fn file_edited_after_the_preview_is_left_alone() {
    let e = Env::new(Mode::Mirror);
    e.put("l/a", "new text");
    e.put("r/a", "old");
    e.put("r/b", "b");
    let pre = prepare(&e.dirs, &e.p, false, &Progress::default()).unwrap();
    e.put("r/a", "edited meanwhile");
    e.put("r/b", "edited too");
    let r = run_prepared(&e.dirs, pre, Options { force: true, ..Default::default() }, &Progress::default());
    assert_eq!((r.status, r.errors.len()), (Status::Problems, 2));
    assert_eq!(e.get("r/a").unwrap(), "edited meanwhile");
    assert_eq!(e.get("r/b").unwrap(), "edited too");
}

#[test]
fn unreadable_source_folder_protects_its_backup() {
    let e = Env::new(Mode::Mirror);
    e.put("l/private/a", "x");
    e.put("l/b", "x");
    e.ok();
    fs::set_permissions(e.at("l/private"), fs::Permissions::from_mode(0o000)).unwrap();
    let readable = fs::read_dir(e.at("l/private")).is_ok();
    let r = e.run_with(Options::default());
    fs::set_permissions(e.at("l/private"), fs::Permissions::from_mode(0o755)).unwrap();
    if !readable {
        assert_eq!(r.deleted, 0);
        assert!(!r.warnings.is_empty());
    }
    assert!(e.get("r/private/a").is_some());
}

#[test]
fn full_restore_brings_back_a_lost_source() {
    let e = Env::new(Mode::Mirror);
    e.put("l/d/a", "x");
    e.put("l/b", "y");
    e.ok();
    fs::remove_dir_all(e.at("l")).unwrap();
    let pre = prepare(&e.dirs, &e.p, true, &Progress::default()).unwrap();
    assert_eq!(run_prepared(&e.dirs, pre, Options::default(), &Progress::default()).status, Status::Ok);
    assert_eq!(e.tree("l"), e.tree("r"));
}

#[test]
fn hooks_run_and_a_failing_one_stops_the_run() {
    let mut e = Env::new(Mode::Backup);
    e.put("l/a", "x");
    e.p.after = format!("echo $TWINHOLD_STATUS > '{}'", e.at("out").display());
    e.ok();
    assert_eq!(e.get("out").unwrap(), "ok\n");
    e.put("l/b", "x");
    e.p.before = "echo broken >&2; exit 3".into();
    let r = e.run_with(Options::default());
    assert!(r.status == Status::Failed && r.message.contains("broken"), "{r:?}");
    assert!(e.get("r/b").is_none());
    assert_eq!(e.get("out").unwrap(), "failed\n");
}

#[test]
fn only_one_run_at_a_time() {
    let e = Env::new(Mode::Backup);
    let held = lock(&e.dirs, "test").unwrap();
    assert!(is_running(&e.dirs, "test"));
    assert!(e.run_with(Options::default()).message.contains("already running"));
    drop(held);
    assert!(!is_running(&e.dirs, "test"));
    e.ok();
}

#[test]
fn content_comparison_finds_a_hidden_change() {
    let mut e = Env::new(Mode::Backup);
    e.put("l/a", "good");
    e.ok();
    let date = fs::metadata(e.at("r/a")).unwrap().modified().unwrap();
    e.put("r/a", "rot!");
    fs::File::options().write(true).open(e.at("r/a")).unwrap().set_modified(date).unwrap();
    assert_eq!(e.ok().copied, 0);
    e.p.compare_content = true;
    assert_eq!(e.ok().copied, 1);
    assert_eq!(e.get("r/a").unwrap(), "good");
}

#[test]
fn conflict_names_keep_the_extension() {
    assert_eq!(conflict_name("a/b.tar", "S"), "a/b (conflict S).tar");
    assert_eq!(conflict_name(".bashrc", "S"), ".bashrc (conflict S)");
}

fn have_rclone() -> bool {
    std::process::Command::new("rclone").arg("version").output().is_ok()
}

#[test]
fn encrypted_mirror_versions_and_restore() {
    if !have_rclone() {
        return;
    }
    let mut e = Env::new(Mode::Mirror);
    e.p.encrypt = true;
    e.p.max_change_percent = 0;
    e.put("l/dir/secret plans.txt", "the plan");
    e.put("l/b.txt", "b");
    assert!(e.run_with(Options::default()).message.contains("password"));
    e.dirs.set_password("test", "hunter2 \"quoted\"").unwrap();
    assert_eq!(e.ok().copied, 2);
    let raw = e.tree("r").join("\n");
    assert!(!raw.contains("secret") && !raw.is_empty(), "{raw}");
    assert_eq!(e.ok().copied, 0, "settles");
    e.put("l/dir/secret plans.txt", "a new plan");
    fs::remove_file(e.at("l/b.txt")).unwrap();
    let r = e.ok();
    assert_eq!((r.copied, r.deleted), (1, 1));
    let v = e.versions();
    assert_eq!(v.len(), 2);
    v.iter().for_each(|v| restore_version(&e.dirs, &e.p, v).unwrap());
    assert_eq!(e.get("l/dir/secret plans.txt").unwrap(), "the plan");
    assert_eq!(e.get("l/b.txt").unwrap(), "b");
    let before = e.tree("r");
    e.dirs.set_password("test", "wrong").unwrap();
    let r = e.run_with(Options { force: true, ..Default::default() });
    assert!(r.status == Status::Failed && r.message.contains("password"), "{r:?}");
    assert_eq!(e.tree("r"), before);
}

#[test]
fn remote_sync_through_rclone() {
    if !have_rclone() {
        return;
    }
    let mut e = Env::new(Mode::Sync);
    // An on-the-fly alias remote, so the test goes through rclone without any account.
    e.p.right.path = format!(":alias,remote='{}':", e.at("r").display());
    e.put("l/d/a.txt", "a");
    e.put("r/b.txt", "b");
    e.ok();
    assert_eq!(e.tree("l"), e.tree("r"));
    assert_eq!(e.tree("l"), ["b.txt", "d", "d/a.txt"]);
    e.put("r/d/a.txt", "changed");
    fs::remove_file(e.at("l/b.txt")).unwrap();
    let r = e.ok();
    assert_eq!((r.copied, r.deleted), (1, 1));
    assert_eq!(e.get("l/d/a.txt").unwrap(), "changed");
    assert_eq!(e.tree("r"), ["d", "d/a.txt"]);
    assert_eq!(e.ok().copied, 0);
}

#[test]
fn renamed_files_are_moved_not_copied() {
    for mode in [Mode::Mirror, Mode::Sync] {
        let e = Env::new(mode);
        e.put("l/old/a.bin", "some content");
        e.put("l/keep", "k");
        e.ok();
        fs::create_dir(e.at("l/new")).unwrap();
        fs::rename(e.at("l/old/a.bin"), e.at("l/new/b.bin")).unwrap();
        fs::remove_dir(e.at("l/old")).unwrap();
        let r = e.ok();
        assert_eq!((r.copied, r.deleted, r.moved), (0, 0, 1), "{mode:?}");
        assert_eq!(e.tree("r"), ["keep", "new", "new/b.bin"]);
        let r = e.ok();
        assert!(r.actions.is_empty(), "{r:?}");
    }
}

#[test]
fn fast_backup_trusts_its_memory_but_never_overwrites_surprises() {
    let mut e = Env::new(Mode::Mirror);
    (e.p.fast, e.p.max_change_percent) = (true, 0);
    e.put("l/a", "one");
    e.put("l/b", "b");
    e.ok();
    assert!(prepare(&e.dirs, &e.p, false, &Progress::default()).unwrap().fast.is_some());
    e.put("l/a", "two!");
    fs::remove_file(e.at("l/b")).unwrap();
    let r = e.ok();
    assert_eq!((r.copied, r.deleted), (1, 1));
    assert_eq!((e.get("r/a").unwrap().as_str(), e.tree("r").len()), ("two!", 1));
    // Changed behind its back: left alone and reported, then the next run looks properly.
    e.put("r/a", "surprise");
    e.put("l/a", "three");
    let r = e.run_with(Options::default());
    assert_eq!((r.status, r.errors.len()), (Status::Problems, 1));
    assert_eq!(e.get("r/a").unwrap(), "surprise");
    assert_eq!(e.ok().copied, 1);
    assert_eq!(e.get("r/a").unwrap(), "three");
    // A vanished destination is still noticed.
    fs::remove_dir_all(e.at("r")).unwrap();
    assert_eq!(e.run_with(Options::default()).status, Status::Failed);
}

#[test]
fn check_finds_damage_until_the_file_is_replaced() {
    let e = Env::new(Mode::Backup);
    e.put("l/a", "good");
    e.put("l/b", "fine");
    e.ok();
    let check = || check(&e.dirs, &e.p, &Progress::default());
    assert_eq!(check().status, Status::Ok);
    let date = fs::metadata(e.at("r/a")).unwrap().modified().unwrap();
    e.put("r/a", "b@d!");
    fs::File::options().write(true).open(e.at("r/a")).unwrap().set_modified(date).unwrap();
    for _ in 0..2 {
        let r = check();
        assert_eq!((r.status, r.errors.len()), (Status::Problems, 1), "{r:?}");
    }
    e.put("l/a", "newer");
    e.ok();
    assert_eq!(check().status, Status::Ok);
}

#[test]
fn speed_limit_slows_copies() {
    let mut e = Env::new(Mode::Backup);
    e.p.speed_limit = 2000;
    for i in 0..4 {
        e.put(&format!("l/{i}"), &"x".repeat(250_000));
    }
    let t = std::time::Instant::now();
    e.ok();
    assert!(t.elapsed().as_millis() >= 450, "{:?}", t.elapsed());
}

#[test]
fn watched_runs_with_nothing_to_do_leave_no_log() {
    let e = Env::new(Mode::Backup);
    let opt = Options { watched: true, scheduled: true, ..Default::default() };
    e.put("l/a", "x");
    e.run_with(opt);
    e.run_with(opt);
    assert_eq!(reports(&e.dirs, "test").len(), 1);
}

#[test]
fn compressed_backups_round_trip() {
    if !have_rclone() {
        return;
    }
    for encrypt in [false, true] {
        let mut e = Env::new(Mode::Mirror);
        (e.p.compress, e.p.encrypt, e.p.max_change_percent) = (true, encrypt, 0);
        e.dirs.set_password("test", "pa\"ss,word:'").unwrap();
        let text = "the same line again and again\n".repeat(20_000);
        e.put("l/d/big.txt", &text);
        e.put("l/small", "s");
        assert_eq!(e.ok().copied, 2);
        let stored: u64 = Store::Local(e.at("r")).list("").unwrap().iter().map(|(_, e)| e.size).sum();
        assert!(stored < text.len() as u64 / 10, "{stored} bytes stored");
        assert!(e.ok().actions.is_empty(), "settles");
        e.put("l/d/big.txt", "short now");
        assert_eq!(e.ok().copied, 1);
        let v = e.versions();
        assert_eq!(v.len(), 1, "{v:?}");
        restore_version(&e.dirs, &e.p, &v[0]).unwrap();
        assert_eq!(e.get("l/d/big.txt").unwrap(), text);
        fs::remove_dir_all(e.at("l")).unwrap();
        let pre = prepare(&e.dirs, &e.p, true, &Progress::default()).unwrap();
        assert_eq!(run_prepared(&e.dirs, pre, Options::default(), &Progress::default()).status, Status::Ok);
        assert_eq!(e.get("l/d/big.txt").unwrap(), "short now");
    }
}

fn zip_names(path: &std::path::Path) -> Vec<String> {
    let z = zip::ZipArchive::new(fs::File::open(path).unwrap()).unwrap();
    let mut v: Vec<String> = z.file_names().map(|n| n.unwrap().into_owned()).collect();
    v.sort();
    v
}

#[test]
fn archives_are_made_on_changes_and_tidied() {
    let mut e = Env::new(Mode::Archive);
    e.p.keep_versions = 2;
    e.put("l/a/one.txt", "one");
    e.put("l/skip.tmp", "x");
    e.p.exclude = "*.tmp".into();
    std::os::unix::fs::symlink("a/one.txt", e.at("l/link")).unwrap();
    e.put("r/notes.zip", "not ours");
    e.put("r/test-old.zip", "not ours either");
    assert_eq!(e.ok().copied, 2);
    let first = archives(&e.p, &Store::Local(e.at("r"))).unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(zip_names(&e.at("r").join(&first[0].0)), ["a/", "a/one.txt", "link"]);
    assert!(e.ok().actions.is_empty(), "nothing changed");
    for text in ["two!", "three"] {
        e.put("l/a/one.txt", text);
        e.ok();
    }
    let now = archives(&e.p, &Store::Local(e.at("r"))).unwrap();
    assert!(now.len() == 2 && !now.contains(&first[0]));
    assert!(e.get("r/notes.zip").is_some() && e.get("r/test-old.zip").is_some());
    let mut z = zip::ZipArchive::new(fs::File::open(e.at("r").join(&now[1].0)).unwrap()).unwrap();
    assert_eq!(std::io::read_to_string(z.by_name("a/one.txt").unwrap()).unwrap(), "three");
    // A deleted archive is made again.
    fs::remove_file(e.at("r").join(&now[1].0)).unwrap();
    assert_eq!(e.ok().copied, 2);
}

#[test]
fn encrypted_archives_need_the_password() {
    let mut e = Env::new(Mode::Archive);
    e.put("l/secret.txt", "very private text");
    (e.p.encrypt, e.p.password_command) = (true, "echo hunter2".into());
    e.ok();
    let made = archives(&e.p, &Store::Local(e.at("r"))).unwrap().remove(0).0;
    let path = e.at("r").join(made);
    let mut z = zip::ZipArchive::new(fs::File::open(&path).unwrap()).unwrap();
    assert!(z.by_name("secret.txt").is_err());
    assert!(crate::archive::check(&path, 1, Some("wrong"), &Meter::default()).is_err());
    assert!(crate::archive::check(&path, 2, Some("hunter2"), &Meter::default()).is_err());
    crate::archive::check(&path, 1, Some("hunter2"), &Meter::default()).unwrap();
}

#[test]
fn an_unreadable_file_is_reported_and_keeps_older_archives() {
    let mut e = Env::new(Mode::Archive);
    e.p.keep_versions = 1;
    e.put("l/a", "a");
    e.put("l/b", "b");
    e.ok();
    e.put("l/c", "c");
    fs::set_permissions(e.at("l/b"), fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(e.at("l/b")).is_ok() {
        return; // root can read everything
    }
    let r = e.run_with(Options::default());
    assert_eq!((r.status, r.errors.len()), (Status::Problems, 1), "{r:?}");
    assert_eq!(archives(&e.p, &Store::Local(e.at("r"))).unwrap().len(), 2);
}

#[test]
fn partial_archives_do_not_replace_complete_ones() {
    let mut e = Env::new(Mode::Archive);
    e.p.keep_versions = 1;
    e.put("l/a", "a");
    e.put("l/d/b", "b");
    let made = |e: &Env| archives(&e.p, &Store::Local(e.at("r"))).unwrap().len();
    // Skipping a file in the preview only counts for that run.
    let mut pre = prepare(&e.dirs, &e.p, false, &Progress::default()).unwrap();
    pre.items.iter_mut().find(|i| i.path == "a").unwrap().action = Action::Skip;
    assert_eq!(run_prepared(&e.dirs, pre, Options::default(), &Progress::default()).copied, 1);
    assert_eq!(e.ok().copied, 2);
    assert_eq!(made(&e), 1);
    // An unreadable folder isn't a deleted one.
    fs::set_permissions(e.at("l/d"), fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(e.at("l/d")).is_err() {
        e.put("l/a", "new");
        e.run_with(Options::default());
        assert_eq!(made(&e), 2);
    }
    fs::set_permissions(e.at("l/d"), fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn archives_go_to_remotes() {
    if !have_rclone() {
        return;
    }
    let mut e = Env::new(Mode::Archive);
    e.p.right.path = format!(":alias,remote='{}':", e.at("r").display());
    e.p.keep_versions = 1;
    for text in ["1", "22"] {
        e.put("l/a", text);
        e.ok();
    }
    assert!(e.ok().actions.is_empty());
    let made = archives(&e.p, &Store::Local(e.at("r"))).unwrap();
    assert_eq!(made.len(), 1);
    assert_eq!(zip_names(&e.at("r").join(&made[0].0)), ["a"]);
    assert_eq!(fs::read_dir(e.at("state/archives")).unwrap().count(), 0);
}

#[test]
fn large_files_are_updated_in_part() {
    // Only shares data where the drive can, but the result must be right everywhere.
    let mut e = Env::new(Mode::Mirror);
    e.p.delta = true;
    let mut data: Vec<u8> = (0..6_000_000u32).map(|n| (n % 251) as u8).collect();
    fs::write(e.at("l/big"), &data).unwrap();
    e.ok();
    for size in [5_500_000, 7_000_000] {
        data.resize(size, 7);
        data[3_000_000] ^= 0xff;
        fs::write(e.at("l/big"), &data).unwrap();
        assert_eq!(e.ok().copied, 1);
        assert!(fs::read(e.at("r/big")).unwrap() == data);
    }
    let old = e.versions();
    assert_eq!(old.iter().map(|v| v.entry.size).collect::<Vec<_>>(), [5_500_000, 6_000_000]);
}

#[test]
fn mailboxes_are_backed_up_and_mirrored() {
    let mut e = Env::new(Mode::Backup);
    let text = |n: u32| format!("Subject: {n}\r\n\r\nHello\r\n");
    let messages = Arc::new(Mutex::new(BTreeMap::from([(3, text(3)), (8, text(8))])));
    let port = crate::mailbox::tests::serve(messages.clone());
    let add = |name: &str, pass: &str| {
        crate::mailbox::add(&e.dirs, name, false, &["127.0.0.1".into(), port.to_string(), "anna@example.com".into(), pass.into()])
    };
    assert!(add("work", "wrong").is_err());
    add("work", "right").unwrap();
    assert!(add("work", "right").is_err(), "taken");
    e.p.left.path = "mailbox:work".into();
    let r = e.ok();
    assert_eq!(r.copied, 2, "{r:?}");
    assert_eq!(e.tree("r"), ["Entwürfe", "INBOX", "INBOX/7-3.eml", "INBOX/7-8.eml"]);
    assert_eq!(e.get("r/INBOX/7-8.eml").unwrap(), text(8));
    assert!(e.ok().actions.is_empty(), "the server's sizes are off by a little");
    messages.lock().unwrap().remove(&3);
    messages.lock().unwrap().insert(9, text(9));
    assert_eq!(e.ok().copied, 1);
    assert!(e.get("r/INBOX/7-3.eml").is_some(), "a backup keeps deleted messages");
    e.p.mode = Mode::Mirror;
    assert_eq!(e.ok().deleted, 1);
    assert!(prepare(&e.dirs, &e.p, true, &Progress::default()).is_err(), "no restoring into a mailbox");
    e.p.mode = Mode::Sync;
    assert_eq!(e.run_with(Options::default()).status, Status::Failed);
}

#[test]
fn pop3_mailboxes_are_backed_up() {
    let mut e = Env::new(Mode::Mirror);
    e.p.max_change_percent = 0;
    let text = |n: u32| format!("Date: Wed, 17 Jul 2024 02:44:25 +0000\r\nSubject: {n}\r\n\r\n.\r\n..dots\r\nend\r\n");
    let messages = Arc::new(Mutex::new(BTreeMap::from([(3, text(3)), (8, text(8))])));
    let port = crate::mailbox::tests::serve_pop(messages.clone());
    let add = |pass: &str| {
        let values = ["127.0.0.1".into(), port.to_string(), "anna".into(), pass.into()];
        crate::mailbox::add(&e.dirs, "old", true, &values)
    };
    assert!(add("wrong").is_err());
    add("right").unwrap();
    e.p.left.path = "mailbox:old".into();
    assert_eq!(e.ok().copied, 2);
    let files = e.tree("r");
    assert_eq!(files.len(), 3, "{files:?}");
    let mut got: Vec<String> = files[1..].iter().map(|f| e.get(&format!("r/{f}")).unwrap()).collect();
    got.sort();
    assert_eq!(got, [text(3), text(8)], "dots at the start of a line survive");
    let date = fs::metadata(e.at("r").join(&files[1])).unwrap().modified().unwrap();
    assert_eq!(DateTime::<Local>::from(date).timestamp(), 1_721_184_265);
    assert!(e.ok().actions.is_empty());
    messages.lock().unwrap().remove(&3);
    let r = e.ok();
    assert_eq!((r.copied, r.deleted), (0, 1), "numbers shift, names don't");
    assert_eq!(e.get(&format!("r/{}", e.tree("r")[1])).unwrap(), text(8));
    crate::mailbox::remove(&e.dirs, "old").unwrap();
    assert!(e.dirs.password("_mailbox-old").is_none());
    assert_eq!(e.run_with(Options::default()).status, Status::Failed);
}

#[test]
fn dated_destinations_start_anew_each_day() {
    let mut e = Env::new(Mode::Backup);
    e.p.right.path += "/{year}";
    e.put("l/a", "a");
    assert_eq!(e.ok().copied, 1);
    assert_eq!(e.get(&format!("r/{}/a", Local::now().format("%Y"))).as_deref(), Some("a"));
}

/// Moves one side to a "device" on this computer, sharing the folder it's in.
fn on_device(e: &mut Env, side: Side) -> twinhold_link::server::Server {
    let dir = if side == Side::Left { "l" } else { "r" };
    let home = twinhold_link::config::Home(e.at(&format!("link-{dir}")));
    home.update(|c| {
        c.port = 0;
        Ok(())
    })
    .unwrap();
    home.add_folder(&e.at(dir), false).unwrap();
    let server = twinhold_link::server::Server::start(&home).unwrap();
    let name = format!("dev-{dir}");
    crate::devices::add(&e.dirs, &name, &[format!("127.0.0.1:{}", server.port), home.start_pairing().unwrap()]).unwrap();
    let path = format!("device:{name}/{dir}");
    assert!(crate::devices::places(&e.dirs).contains(&path));
    (if side == Side::Left { &mut e.p.left } else { &mut e.p.right }).path = path;
    server
}

#[test]
fn backups_go_to_a_device_and_back() {
    let mut e = Env::new(Mode::Mirror);
    let _d = on_device(&mut e, Side::Right);
    e.put("l/a/b.txt", "one");
    e.put("l/c.txt", "see");
    e.put("l/empty", "");
    fs::set_permissions(e.at("l/a"), fs::Permissions::from_mode(0o750)).unwrap();
    e.age("l/a/b.txt", 5000);
    assert_eq!(e.ok().copied, 3);
    assert_eq!(e.get("r/a/b.txt").as_deref(), Some("one"));
    assert_eq!(fs::metadata(e.at("r/a")).unwrap().permissions().mode() & 0o777, 0o750);
    assert!(e.ok().actions.is_empty());

    e.put("l/a/b.txt", "two!");
    fs::remove_file(e.at("l/c.txt")).unwrap();
    let r = e.ok();
    assert_eq!((r.copied, r.deleted), (1, 1));
    assert_eq!((e.get("r/a/b.txt").as_deref(), e.get("r/c.txt")), (Some("two!"), None));
    let v = e.versions();
    assert_eq!(v.len(), 2);
    let old = v.iter().find(|v| v.path == "a/b.txt").unwrap();
    restore_version(&e.dirs, &e.p, old).unwrap();
    assert_eq!(e.get("l/a/b.txt").as_deref(), Some("one"));

    fs::remove_dir_all(e.at("l")).unwrap();
    let pre = prepare(&e.dirs, &e.p, true, &Progress::default()).unwrap();
    let r = run_prepared(&e.dirs, pre, Options { force: true, ..Default::default() }, &Progress::default());
    assert_eq!(r.status, Status::Ok, "{r:?}");
    assert_eq!(e.get("l/a/b.txt").as_deref(), Some("two!"));
}

#[test]
fn a_device_is_mirrored_with_moves_and_protected_when_it_goes_away() {
    let mut e = Env::new(Mode::Mirror);
    let _d = on_device(&mut e, Side::Left);
    for n in 0..5 {
        e.put(&format!("l/{n}"), &format!("file {n}"));
    }
    e.age("l/3", 9000);
    assert_eq!(e.ok().copied, 5);
    fs::create_dir(e.at("l/sub")).unwrap();
    fs::rename(e.at("l/3"), e.at("l/sub/three")).unwrap();
    let r = e.ok();
    assert_eq!((r.moved, r.copied, r.deleted), (1, 0, 0), "{r:?}");
    assert_eq!(e.get("r/sub/three").as_deref(), Some("file 3"));

    fs::rename(e.at("l"), e.at("unplugged")).unwrap();
    let r = e.run_with(Options { force: true, ..Default::default() });
    assert_eq!(r.status, Status::Failed);
    assert!(r.message.contains("isn't there right now"), "{}", r.message);
    assert_eq!(e.get("r/0").as_deref(), Some("file 0"));
}

#[test]
fn a_read_only_device_can_be_backed_up_but_not_changed() {
    let mut e = Env::new(Mode::Mirror);
    let _d = on_device(&mut e, Side::Left);
    let home = twinhold_link::config::Home(e.at("link-l"));
    home.update(|c| {
        c.folders[0].read_only = true;
        Ok(())
    })
    .unwrap();
    e.put("l/a", "x");
    assert_eq!(e.ok().copied, 1);
    e.p.mode = Mode::Sync;
    e.put("r/b", "y");
    let r = e.run_with(Options::default());
    assert_eq!(r.status, Status::Problems);
    assert!(r.errors[0].contains("read-only"), "{r:?}");
    assert_eq!((e.get("l/b"), e.get("r/b").as_deref()), (None, Some("y")));
}

#[test]
fn two_devices_stay_in_sync() {
    let mut e = Env::new(Mode::Sync);
    let (_a, _b) = (on_device(&mut e, Side::Left), on_device(&mut e, Side::Right));
    e.put("l/a", "left");
    e.put("r/b", "right");
    e.put("l/same", "same");
    e.put("r/same", "same");
    e.age("r/same", 300);
    assert_eq!(e.ok().copied, 2);
    assert_eq!((e.get("l/b").as_deref(), e.get("r/a").as_deref()), (Some("right"), Some("left")));
    fs::remove_file(e.at("r/a")).unwrap();
    e.put("l/b", "newer left");
    e.put("r/b", "newer right, too");
    e.age("r/b", 100);
    e.run_with(Options { force: true, ..Default::default() });
    assert_eq!(e.get("l/a"), None);
    assert_eq!((e.get("l/b").as_deref(), e.get("r/b").as_deref()), (Some("newer left"), Some("newer left")));
    for side in ["l", "r"] {
        let other = e.tree(side).into_iter().find(|n| n.contains("conflict")).unwrap();
        assert_eq!(e.get(&format!("{side}/{other}")).as_deref(), Some("newer right, too"));
    }
    assert!(e.ok().actions.is_empty());
}

#[test]
fn devices_and_remotes_work_together() {
    if !have_rclone() {
        return;
    }
    let mut e = Env::new(Mode::Mirror);
    let _d = on_device(&mut e, Side::Left);
    e.p.encrypt = true;
    e.dirs.set_password(&e.p.id, "secret").unwrap();
    e.put("l/a/x", "from the device");
    assert_eq!(e.ok().copied, 1);
    assert!(e.ok().actions.is_empty());
    fs::remove_file(e.at("l/a/x")).unwrap();
    let pre = prepare(&e.dirs, &e.p, true, &Progress::default()).unwrap();
    let r = run_prepared(&e.dirs, pre, Options { force: true, ..Default::default() }, &Progress::default());
    assert_eq!((r.status, e.get("l/a/x").as_deref()), (Status::Ok, Some("from the device")), "{r:?}");

    e.p.right.path = "device:dev-l/l/other".into();
    assert!(e.p.validate().is_err(), "encrypting onto a device isn't supported");
}

#[test]
fn archives_and_checks_work_on_a_device() {
    let mut e = Env::new(Mode::Archive);
    let _d = on_device(&mut e, Side::Right);
    e.put("l/a", "x");
    e.ok();
    assert_eq!(e.tree("r").len(), 1);

    e.p.mode = Mode::Backup;
    e.p.right.path += "/deeper";
    e.ok();
    assert_eq!(check(&e.dirs, &e.p, &Progress::default()).status, Status::Ok);
    let when = fs::metadata(e.at("r/deeper/a")).unwrap().modified().unwrap();
    fs::write(e.at("r/deeper/a"), "y").unwrap();
    fs::File::options().write(true).open(e.at("r/deeper/a")).unwrap().set_modified(when).unwrap();
    let r = check(&e.dirs, &e.p, &Progress::default());
    assert!(r.errors[0].contains("damaged"), "{r:?}");
    e.p.compare_content = true;
    assert_eq!(e.ok().copied, 1);
    assert_eq!(e.get("r/deeper/a").as_deref(), Some("x"));
}

#[test]
fn a_device_that_is_off_fails_cleanly() {
    let mut e = Env::new(Mode::Mirror);
    let d = on_device(&mut e, Side::Right);
    e.put("l/a", "x");
    e.ok();
    drop(d);
    let r = e.run_with(Options::default());
    assert_eq!(r.status, Status::Failed);
    assert!(r.message.contains("can't be reached"), "{}", r.message);
    crate::devices::remove(&e.dirs, "dev-r").unwrap();
    assert!(e.run_with(Options::default()).message.contains("There's no device"));
}

#[test]
fn check_remembers_files_it_could_not_read() {
    let e = Env::new(Mode::Backup);
    e.put("l/a", "good");
    e.put("l/sub/b", "fine");
    e.ok();
    let check = || check(&e.dirs, &e.p, &Progress::default());
    let mode = |p: &str, m| fs::set_permissions(e.at(p), fs::Permissions::from_mode(m)).unwrap();
    assert_eq!(check().status, Status::Ok);
    mode("r/a", 0);
    mode("r/sub", 0);
    if fs::read(e.at("r/a")).is_ok() {
        return; // Root can read everything.
    }
    assert_eq!(check().errors.len(), 1);
    mode("r/a", 0o644);
    mode("r/sub", 0o755);
    for (p, bad) in [("r/a", "b@d!"), ("r/sub/b", "f1ne")] {
        let date = fs::metadata(e.at(p)).unwrap().modified().unwrap();
        e.put(p, bad);
        fs::File::options().write(true).open(e.at(p)).unwrap().set_modified(date).unwrap();
    }
    let r = check();
    assert_eq!(r.errors.iter().filter(|m| m.contains("damaged")).count(), 2, "{r:?}");
    fs::write(e.dirs.hashes("test"), "{oops").unwrap();
    assert_eq!(check().status, Status::Failed);
}

#[test]
fn hooks_can_leave_programs_running_and_be_stopped() {
    let mut e = Env::new(Mode::Backup);
    e.put("l/a", "x");
    e.p.before = "sleep 20 & true".into();
    let t = std::time::Instant::now();
    e.ok();
    e.p.before = "exec sleep 20".into();
    let pr = Progress::default();
    std::thread::scope(|s| {
        let r = s.spawn(|| run(&e.dirs, &e.p, Options::default(), &pr));
        std::thread::sleep(std::time::Duration::from_millis(300));
        pr.meter.cancel.store(true, Ordering::Relaxed);
        assert_eq!(r.join().unwrap().status, Status::Stopped);
    });
    assert!(t.elapsed().as_secs() < 10);
    e.p.before = "echo why >&2; exit 3".into();
    assert!(e.run_with(Options::default()).message.contains("why"));
}

#[test]
fn long_names_still_fit_after_a_conflict() {
    let name = format!("d/{}.txt", "ü".repeat(120));
    let other = conflict_name(&name, "20261222-010203-456");
    assert!(other.len() <= 255 + 2 && other.ends_with("ü (conflict 20261222-010203-456).txt"), "{other}");
}

#[test]
fn files_replaced_by_a_restore_can_be_brought_back() {
    let e = Env::new(Mode::Backup);
    e.put("l/a", "backed up");
    e.ok();
    e.put("l/a", "newer work");
    let pre = prepare(&e.dirs, &e.p, true, &Progress::default()).unwrap();
    run_prepared(&e.dirs, pre, Options { force: true, ..Default::default() }, &Progress::default());
    assert_eq!(e.get("l/a").as_deref(), Some("backed up"));
    let v = e.versions();
    assert_eq!((v.len(), v[0].side), (1, Side::Left));
    restore_version(&e.dirs, &e.p, &v[0]).unwrap();
    assert_eq!(e.get("l/a").as_deref(), Some("newer work"));
}

#[test]
fn a_device_lost_on_the_way_ends_the_run() {
    let mut e = Env::new(Mode::Backup);
    let d = on_device(&mut e, Side::Right);
    for n in 0..300 {
        e.put(&format!("l/{n}"), "x");
    }
    let pre = prepare(&e.dirs, &e.p, false, &Progress::default()).unwrap();
    drop(d);
    let r = run_prepared(&e.dirs, pre, Options::default(), &Progress::default());
    assert_eq!((r.status, r.copied), (Status::Problems, 0));
    assert!(r.errors.len() < 20 && r.errors.last().unwrap().contains("left for the next run"), "{:?}", r.errors);
}
