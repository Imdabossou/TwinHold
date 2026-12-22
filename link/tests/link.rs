//! The device and the app's side of the connection, over a real one on this computer.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use twinhold_link::client::{Client, Folder, Paired, pair, search};
use twinhold_link::config::Home;
use twinhold_link::files::{Entry, Filter, Kind, Meter, OWN_DIR, TMP_PREFIX, stat, tmp_name};
use twinhold_link::server::Server;

struct Rig {
    t: tempfile::TempDir,
    home: Home,
    server: Server,
    paired: Paired,
}

impl Rig {
    fn new() -> Rig {
        let t = tempfile::tempdir().unwrap();
        let home = Home(t.path().join("home"));
        fs::create_dir(t.path().join("Docs")).unwrap();
        home.update(|c| {
            (c.port, c.name) = (0, "Laptop".into());
            Ok(())
        })
        .unwrap();
        home.add_folder(&t.path().join("Docs"), false).unwrap();
        let server = Server::start(&home).unwrap();
        let code = home.start_pairing().unwrap();
        let paired = pair(&at(server.port), &code, "pc").unwrap();
        Rig { t, home, server, paired }
    }
    fn client(&self) -> anyhow::Result<Client> {
        Client::connect(&at(self.server.port), self.paired.clone())
    }
    fn folder(&self, root: &str) -> Folder {
        Folder { device: Arc::new(self.client().unwrap()), root: root.into() }
    }
    fn path(&self, p: &str) -> PathBuf {
        self.t.path().join(p)
    }
}

fn at(port: u16) -> String {
    format!("127.0.0.1:{port}")
}

/// What changes from one call to the next, without needing a source of random numbers.
fn noise(len: usize, seed: &[u8]) -> Vec<u8> {
    let mut b = vec![0; len];
    blake3::Hasher::new().update(seed).finalize_xof().fill(&mut b);
    b
}

#[test]
fn pairing_needs_the_code_and_then_pins_the_device() {
    let r = Rig::new();
    let address = at(r.server.port);
    assert_eq!(r.client().unwrap().name, "Laptop");
    let why = |e: anyhow::Error| format!("{e:#}");
    assert!(why(pair(&address, "ABCD-EFGH-2345-MNOP", "x").unwrap_err()).contains("isn't waiting"));
    let code = r.home.start_pairing().unwrap();
    assert!(why(pair(&address, "ABCD-EFGH-2345-MNOP", "x").unwrap_err()).contains("code is wrong"));
    // A wrong try doesn't use it up.
    pair(&address, &code, "x").unwrap();
    assert!(pair(&address, &code, "x").is_err());

    let other = Paired { print: [7; 32], ..r.paired.clone() };
    assert!(why(Client::connect(&address, other).unwrap_err()).contains("isn't the device"));
    let wrong = Paired { key: "0".repeat(64), ..r.paired.clone() };
    assert!(why(Client::connect(&address, wrong).unwrap_err()).contains("isn't paired"));
}

/// Passes a connection on, after answering with a certificate of its own.
#[test]
fn someone_in_between_gets_nothing() {
    let (real, fake) = (Rig::new(), Rig::new());
    // The fake device doesn't know the code that the real one shows.
    let code = real.home.start_pairing().unwrap();
    fake.home.start_pairing().unwrap();
    assert!(pair(&at(fake.server.port), &code, "pc").is_err());
    assert_eq!(fake.home.load().unwrap().computers.len(), 1);
    // And a known device can't be swapped for another.
    assert!(Client::connect(&at(fake.server.port), real.paired.clone()).is_err());
}

#[test]
fn removing_a_computer_or_folder_works_at_once() {
    let r = Rig::new();
    let f = r.folder("Docs");
    f.mkdir("a", false).unwrap();
    r.home.remove_folder("Docs").unwrap();
    assert!(f.stat("a").unwrap_err().to_string().contains("doesn't share"));
    r.home.add_folder(&r.path("Docs"), false).unwrap();
    assert!(f.stat("a").unwrap().is_some());
    r.home.remove_computer("pc").unwrap();
    assert!(f.stat("a").is_err() && r.client().is_err());
}

#[test]
fn nothing_leads_out_of_the_shared_folder() {
    let r = Rig::new();
    fs::write(r.path("secret"), "x").unwrap();
    fs::create_dir(r.path("outside")).unwrap();
    fs::write(r.path("outside/f"), "x").unwrap();
    let f = r.folder("Docs");
    for bad in ["../secret", "/etc/passwd", "a/../../secret", ".", "a//b"] {
        assert!(f.stat(bad).is_err() && f.remove_file(bad).is_err() && f.rename(bad, "x", false).is_err(), "{bad}");
        assert!(f.rename("x", bad, true).is_err() && f.hash(bad, &Meter::default()).is_err(), "{bad}");
    }
    for root in ["", "Docs/..", "Other", "../Docs", "Docs/../../secret"] {
        assert!(r.folder(root).scan(&Filter::new("").unwrap(), &Meter::default()).is_err(), "{root}");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(r.path("outside"), r.path("Docs/link")).unwrap();
        std::os::unix::fs::symlink(r.path("secret"), r.path("Docs/file")).unwrap();
        assert!(f.stat("link/f").is_err() && f.remove_file("link/f").is_err() && f.mkdir("link/new", false).is_err());
        assert!(f.hash("file", &Meter::default()).is_err());
        let through = r.folder("Docs/link");
        assert!(through.stat("f").is_err() && through.scan(&Filter::new("").unwrap(), &Meter::default()).is_err());
        assert!(through.create_root().is_err() || !r.path("outside/new").exists());
        // Both are reported, and what they point at isn't.
        let s = f.scan(&Filter::new("").unwrap(), &Meter::default()).unwrap();
        assert_eq!((s.entries.len(), s.blocked.len()), (0, 2));
    }
    assert!(r.path("outside/f").exists() && r.path("secret").exists());
}

#[test]
fn read_only_folders_cannot_be_changed() {
    let r = Rig::new();
    fs::create_dir(r.path("Pics")).unwrap();
    fs::write(r.path("Pics/a"), "x").unwrap();
    r.home.add_folder(&r.path("Pics"), true).unwrap();
    let f = r.folder("Pics");
    assert!(f.device.shares.iter().any(|s| s.name == "Pics" && s.read_only));
    let e = f.stat("a").unwrap().unwrap();
    assert_eq!(f.hash("a", &Meter::default()).unwrap(), blake3::hash(b"x"));
    let no = [
        f.remove_file("a"),
        f.rename("a", "b", false),
        f.mkdir("d", false),
        f.set_mode("a", 0o777),
        f.create_root(),
        f.remove_dir("d").map(drop),
        f.put(&r.path("Pics/a"), &e, &tmp_name(), None, false, &Meter::default()),
    ];
    assert!(no.iter().all(Result::is_err), "{no:?}");
    assert_eq!(fs::read_dir(r.path("Pics")).unwrap().count(), 1);
}

#[test]
fn files_go_both_ways_unchanged() {
    let r = Rig::new();
    let f = r.folder("Docs");
    let m = Meter::default();
    for (n, len) in [0, 1, 128 << 10, (128 << 10) + 1, 3_000_000].into_iter().enumerate() {
        let data = noise(len, &[n as u8]);
        let here = r.path("here");
        fs::write(&here, &data).unwrap();
        let e = stat(&here).unwrap().unwrap();
        let tmp = tmp_name();
        f.put(&here, &e, &tmp, None, true, &m).unwrap();
        f.rename(&tmp, &format!("sub/{n}"), false).unwrap();
        let there = f.stat(&format!("sub/{n}")).unwrap().unwrap();
        assert_eq!((there.size, there.mtime, there.mode), (e.size, e.mtime, e.mode));
        let back = r.path(&format!("back{n}"));
        f.get(&format!("sub/{n}"), &there, &back, None, &m).unwrap();
        assert_eq!(fs::read(&back).unwrap(), data);
        assert_eq!(stat(&back).unwrap().unwrap(), e);
    }
    // Anywhere but under a temporary name, and where something is already, it's refused.
    let here = r.path("here");
    let e = stat(&here).unwrap().unwrap();
    assert!(f.put(&here, &e, "plain", None, false, &m).is_err());
    assert!(f.rename("sub/1", "sub/2", false).is_err());
    let old = Entry { mtime: e.mtime - 5_000_000_000, kind: Kind::File, ..e };
    assert!(f.put(&here, &old, &tmp_name(), None, false, &m).is_err(), "changed since it was compared");
    assert!(f.get("sub/4", &old, &r.path("x"), None, &m).is_err());
    let s = f.scan(&Filter::new("").unwrap(), &m).unwrap();
    assert_eq!(s.entries.len(), 6);
    let left = |d: &str| fs::read_dir(r.path(d)).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with(TMP_PREFIX)).count();
    // The device notices that the connection was dropped a moment later.
    let start = std::time::Instant::now();
    while left("Docs") > 0 && start.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(left("Docs"), 0);
}

/// Counts what passes through.
fn counting(to: u16) -> (u16, Arc<AtomicU64>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let (port, count) = (l.local_addr().unwrap().port(), Arc::new(AtomicU64::new(0)));
    let all = count.clone();
    std::thread::spawn(move || {
        for a in l.incoming().flatten() {
            let b = TcpStream::connect(("127.0.0.1", to)).unwrap();
            for (mut x, mut y) in [(a.try_clone().unwrap(), b.try_clone().unwrap()), (b, a)] {
                let n = all.clone();
                std::thread::spawn(move || {
                    let mut buf = vec![0; 1 << 16];
                    while let Ok(k @ 1..) = x.read(&mut buf) {
                        n.fetch_add(k as u64, Ordering::SeqCst);
                        if y.write_all(&buf[..k]).is_err() {
                            break;
                        }
                    }
                    let _ = y.shutdown(std::net::Shutdown::Both);
                });
            }
        }
    });
    (port, count)
}

#[test]
fn only_changed_parts_of_large_files_are_sent() {
    let r = Rig::new();
    let (port, count) = counting(r.server.port);
    let f = Folder { device: Arc::new(Client::connect(&at(port), r.paired.clone()).unwrap()), root: "Docs".into() };
    let m = Meter::default();
    let before = noise(20_000_000, b"old");
    let mut after = before.clone();
    after[7_000_000..7_000_100].fill(1);
    for (name, after) in [("same length", after.clone()), ("longer", [&after[..], &[5; 300_000]].concat()), ("shorter", after[..15_000_001].to_vec())]
    {
        // Up.
        let here = r.path("here");
        fs::write(&here, &after).unwrap();
        let e = stat(&here).unwrap().unwrap();
        fs::write(r.path("Docs/big"), &before).unwrap();
        count.store(0, Ordering::SeqCst);
        let tmp = tmp_name();
        f.put(&here, &e, &tmp, Some("big"), true, &m).unwrap();
        let sent = count.load(Ordering::SeqCst);
        assert!(sent < 900_000, "{name}: {sent} bytes up");
        assert!(fs::read(r.path("Docs").join(&tmp)).unwrap() == after, "{name}");
        f.rename(&tmp, "big", true).unwrap();
        // And down.
        let (old, new) = (r.path("old"), r.path("new"));
        fs::write(&old, &before).unwrap();
        let _ = fs::remove_file(&new);
        count.store(0, Ordering::SeqCst);
        f.get("big", &e, &new, Some(&old), &m).unwrap();
        let sent = count.load(Ordering::SeqCst);
        assert!(sent < 900_000, "{name}: {sent} bytes down");
        assert!(fs::read(&new).unwrap() == after, "{name}");
    }
}

#[test]
fn old_versions_are_only_visible_when_asked_for() {
    let r = Rig::new();
    fs::write(r.path("Docs/a"), "1").unwrap();
    fs::write(r.path("Docs/b.tmp"), "1").unwrap();
    let f = r.folder("Docs");
    f.rename("a", &format!("{OWN_DIR}/versions/x/a"), false).unwrap();
    let names = |f: &Folder, ex: &str| f.scan(&Filter::new(ex).unwrap(), &Meter::default()).unwrap().entries.into_keys().collect::<Vec<_>>();
    assert!(names(&f, "*.tmp").is_empty());
    assert_eq!(names(&f.below(&format!("{OWN_DIR}/versions")), ""), ["x", "x/a"]);
    assert!(f.below("nothing").scan(&Filter::new("").unwrap(), &Meter::default()).unwrap().missing);
    assert_eq!(f.top().unwrap().unwrap(), ["b.tmp"]);
}

#[test]
fn a_missing_drive_is_not_an_empty_folder() {
    let r = Rig::new();
    let f = r.folder("Docs");
    fs::rename(r.path("Docs"), r.path("gone")).unwrap();
    let e = f.scan(&Filter::new("").unwrap(), &Meter::default()).unwrap_err();
    assert!(e.to_string().contains("isn't there right now"), "{e}");
    assert!(f.create_root().is_err() && !r.path("Docs").exists());
}

#[test]
fn strangers_are_turned_away() {
    let r = Rig::new();
    // Noise, a huge length, and silence.
    for bytes in [&b"GET / HTTP/1.1\r\n\r\n"[..], &[0x16, 3, 1, 255, 255, 1], &[]] {
        TcpStream::connect(at(r.server.port)).unwrap().write_all(bytes).unwrap();
    }
    let silent: Vec<TcpStream> = (0..40).map(|_| TcpStream::connect(at(r.server.port)).unwrap()).collect();
    // Those in excess are hung up on straight away.
    let mut last = silent.last().unwrap();
    last.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    assert_eq!(last.read(&mut [0; 1]).unwrap_or(0), 0);
    drop(silent);
    let start = std::time::Instant::now();
    while r.client().is_err() {
        assert!(start.elapsed() < Duration::from_secs(8), "it recovers");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn devices_are_found_by_searching() {
    let t = tempfile::tempdir().unwrap();
    let home = Home(t.path().into());
    // The search goes to the same port number as the connection.
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    home.update(|c| {
        (c.port, c.name) = (port, "Attic".into());
        Ok(())
    })
    .unwrap();
    let _server = Server::start(&home).unwrap();
    let found = search(port, Duration::from_millis(700));
    assert!(found.iter().any(|(a, f)| f.name == "Attic" && a.port() == port), "{found:?}");
}

#[test]
fn closing_frees_the_port() {
    let mut r = Rig::new();
    let port = r.server.port;
    let f = r.folder("Docs");
    r.home
        .update(|c| {
            c.port = port;
            Ok(())
        })
        .unwrap();
    r.server = Server::start(&spare(&r)).unwrap();
    assert!(f.stat("a").is_err(), "open connections end too");
    let start = std::time::Instant::now();
    while Server::start(&r.home).is_err() {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_restarted_device_is_reached_again() {
    let mut r = Rig::new();
    let f = r.folder("Docs");
    f.mkdir("a", false).unwrap();
    let port = r.server.port;
    r.home
        .update(|c| {
            c.port = port;
            Ok(())
        })
        .unwrap();
    r.server = Server::start(&spare(&r)).unwrap();
    let start = std::time::Instant::now();
    r.server = loop {
        match Server::start(&r.home) {
            Ok(s) => break s,
            Err(e) => assert!(start.elapsed() < Duration::from_secs(5), "{e:#}"),
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    std::thread::sleep(Duration::from_millis(2100));
    assert!(f.stat("a").unwrap().is_some());
}

/// A device that shares nothing, on any free port.
fn spare(r: &Rig) -> Home {
    let h = Home(r.path("spare"));
    h.update(|c| {
        c.port = 0;
        Ok(())
    })
    .unwrap();
    h
}

#[test]
fn a_device_that_is_gone_is_given_up_quickly() {
    let r = Rig::new();
    let f = r.folder("Docs");
    let Rig { t: _t, server, .. } = r;
    drop(server);
    let lost = |e: anyhow::Error| e.downcast_ref::<twinhold_link::client::Lost>().is_some();
    while !lost(f.stat("a").unwrap_err()) {}
    let start = std::time::Instant::now();
    assert!((0..1000).all(|_| lost(f.stat("a").unwrap_err())));
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[cfg(unix)]
#[test]
fn a_great_many_links_are_all_reported() {
    let r = Rig::new();
    for n in 0..12_345 {
        std::os::unix::fs::symlink("nowhere", r.path(&format!("Docs/{n}"))).unwrap();
    }
    let s = r.folder("Docs").scan(&Filter::new("").unwrap(), &Meter::default()).unwrap();
    assert_eq!((s.blocked.len(), s.warnings.len()), (12_345, 1001));
    assert!(s.warnings[1000].contains("11345 more"));
}

#[test]
fn searching_works_once_the_port_is_free() {
    let t = tempfile::tempdir().unwrap();
    let home = Home(t.path().into());
    // As when the window hands over to the background service.
    let held = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    let port = held.local_addr().unwrap().port();
    home.update(|c| {
        c.port = port;
        Ok(())
    })
    .unwrap();
    let _server = Server::start(&home).unwrap();
    drop(held);
    let start = std::time::Instant::now();
    while search(port, Duration::from_millis(300)).is_empty() {
        assert!(start.elapsed() < Duration::from_secs(8));
    }
}

#[test]
fn links_are_never_opened() {
    let t = tempfile::tempdir().unwrap();
    let (file, link) = (t.path().join("file"), t.path().join("link"));
    fs::write(&file, "x").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&file, &link).unwrap();
    // Not every account may make links there.
    #[cfg(windows)]
    if std::os::windows::fs::symlink_file(&file, &link).is_err() {
        return;
    }
    assert!(twinhold_link::files::open(&file).is_ok());
    assert!(twinhold_link::files::open(&link).is_err());
}
