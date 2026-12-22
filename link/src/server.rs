//! Answers paired computers. They can only reach the shared folders, and never through a link.

use crate::config::{Config, Folder, Home, key_sum, shown};
use crate::files::{self, Entry, Filter, Meter, OWN_DIR};
use crate::secure::{self, Print};
use crate::wire::{self, Ask, Conn, Found, PIECE, Piece, Reply, Tcp, Told, VERSION};
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::io::{Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

/// Connections at once, and how many of them may still be proving who they are.
const MOST: usize = 128;
const STRANGERS: usize = 16;
const SIGN_IN: Duration = Duration::from_secs(10);
const IDLE: Duration = Duration::from_secs(600);
/// What fits in one message. A folder can hold a great many links, which are all left out.
const MOST_BLOCKED: usize = 10_000;
const MOST_WARNINGS: usize = 1000;

type Stream = rustls::StreamOwned<rustls::ServerConnection, Tcp>;

struct Shared {
    home: Home,
    tls: Arc<rustls::ServerConfig>,
    print: Print,
    stop: AtomicBool,
    all: AtomicUsize,
    strangers: AtomicUsize,
}

/// Runs until it's dropped.
pub struct Server {
    shared: Arc<Shared>,
    pub port: u16,
}

struct Counted<'a>(&'a AtomicUsize);

impl<'a> Counted<'a> {
    fn new(n: &'a AtomicUsize, most: usize) -> Option<Counted<'a>> {
        let me = Counted(n);
        (n.fetch_add(1, Ordering::SeqCst) < most).then_some(me)
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Server {
    pub fn start(home: &Home) -> Result<Server> {
        let c = home.load()?;
        let (tls, print) = secure::server(&home.0)?;
        let listener = TcpListener::bind(("0.0.0.0", c.port))
            .with_context(|| format!("Port {} can't be used. TwinHold Link may already be running, or another program has it", c.port))?;
        let port = listener.local_addr()?.port();
        let zero = || AtomicUsize::new(0);
        let shared = Arc::new(Shared { home: home.clone(), tls, print, stop: AtomicBool::new(false), all: zero(), strangers: zero() });
        let s = shared.clone();
        std::thread::Builder::new().name("link".into()).spawn(move || listen(&listener, &s))?;
        let bind = move || UdpSocket::bind(("0.0.0.0", c.port)).ok();
        let (s, mut udp) = (shared.clone(), bind());
        std::thread::Builder::new().name("link-find".into()).spawn(move || {
            // Being found on the network is a convenience, so it's fine if that port is taken. The
            // window may still be letting go of it.
            while udp.is_none() && !s.stop.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_secs(1));
                udp = bind();
            }
            if let Some(udp) = udp {
                answer_searches(&udp, &s, port);
            }
        })?;
        Ok(Server { shared, port })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        // Wakes the listeners up, so the port is free straight away.
        let _ = UdpSocket::bind(("127.0.0.1", 0)).and_then(|u| u.send_to(b"", ("127.0.0.1", self.port)));
        let _ = TcpStream::connect_timeout(&([127, 0, 0, 1], self.port).into(), Duration::from_secs(1));
    }
}

fn listen(listener: &TcpListener, s: &Arc<Shared>) {
    for tcp in listener.incoming() {
        if s.stop.load(Ordering::SeqCst) {
            return;
        }
        let Ok(tcp) = tcp else {
            // Such as too many open files.
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        let s = s.clone();
        let _ = std::thread::Builder::new().name("link-computer".into()).spawn(move || {
            let Some(_one) = Counted::new(&s.all, MOST) else { return };
            // A lost connection is nothing to report here: the other side does.
            let _ = serve(&s, tcp);
        });
    }
}

fn answer_searches(udp: &UdpSocket, s: &Shared, port: u16) {
    let _ = udp.set_read_timeout(Some(Duration::from_secs(1)));
    let mut b = [0; 1024];
    while !s.stop.load(Ordering::SeqCst) {
        if let Ok((n, from)) = udp.recv_from(&mut b)
            && b[..n] == wire::ASK[..]
            && let Ok(c) = s.home.load()
        {
            let name = c.name.chars().take(60).collect();
            let me = Found { name, port, print: data_encoding::HEXLOWER.encode(&s.print) };
            if let Ok(m) = serde_json::to_vec(&me)
                && m.len() <= wire::ASK.len()
            {
                let _ = udp.send_to(&m, from);
            }
        }
    }
}

fn serve(s: &Shared, tcp: TcpStream) -> Result<()> {
    let Some(stranger) = Counted::new(&s.strangers, STRANGERS) else { return Ok(()) };
    let mut tcp = Tcp::new(tcp, IDLE)?;
    tcp.until = Some(Instant::now() + SIGN_IN);
    let mut c = Conn(rustls::StreamOwned::new(rustls::ServerConnection::new(s.tls.clone())?, tcp));
    let key = match sign_in(s, &mut c) {
        Ok(Some(k)) => k,
        Ok(None) => return Ok(()),
        Err(e) => {
            let _ = c.send(&Reply::Error { text: format!("{e:#}"), last: true });
            return Err(e);
        }
    };
    c.0.sock.until = None;
    drop(stranger);
    loop {
        let ask: Ask = c.recv(1 << 20)?;
        // Read again every time, so taking away a folder or a computer works at once.
        let allowed = s.home.load().and_then(|config| {
            ensure!(!s.stop.load(Ordering::SeqCst), "TwinHold Link was closed there");
            ensure!(knows(&config, &key), NOT_PAIRED);
            Ok(config)
        });
        let config = match allowed {
            Ok(c) => c,
            Err(e) => return c.send(&Reply::Error { text: format!("{e:#}"), last: true }),
        };
        if let Err(e) = answer(&config, ask, &mut c) {
            // After anything but a deliberate answer, what follows on the wire is uncertain.
            let last = e.downcast_ref::<Drained>().is_some();
            c.send(&Reply::Error { text: format!("{e:#}"), last })?;
            if last {
                return Ok(());
            }
        }
    }
}

const NOT_PAIRED: &str = "This computer isn't paired with that device any more. Add it again";

/// Marks errors after which the connection can't be used any further.
#[derive(Debug)]
struct Drained(String);

impl std::fmt::Display for Drained {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Drained {}

fn knows(c: &Config, key: &str) -> bool {
    let Ok(sum) = blake3::Hash::from_hex(key_sum(key)) else { return false };
    // Hashes compare in constant time.
    c.computers.iter().any(|x| blake3::Hash::from_hex(&x.key).is_ok_and(|k| k == sum))
}

/// The key of a computer that's allowed in, or None once it has been paired.
fn sign_in(s: &Shared, c: &mut Conn<Stream>) -> Result<Option<String>> {
    match c.recv(4096)? {
        Ask::Hello { version, key } => {
            check_version(version)?;
            let config = s.home.load()?;
            ensure!(knows(&config, &key), NOT_PAIRED);
            let shares = config.folders.iter().map(Folder::share).collect();
            let (system, version) = (std::env::consts::OS.into(), env!("CARGO_PKG_VERSION").into());
            c.send(&Reply::Welcome { name: config.name, system, version, shares })?;
            Ok(Some(key))
        }
        Ask::Pair { version, name, nonce, proof } => {
            check_version(version)?;
            let nonce =
                data_encoding::HEXLOWER.decode(nonce.as_bytes()).ok().and_then(|n| n.try_into().ok()).context("That isn't a pairing request")?;
            let (code, _) = s.home.pairing().context("The device isn't waiting to be paired. Choose \"Pair a computer\" there first")?;
            let plain = secure::read_code(&code)?;
            let right = blake3::Hash::from_hex(proof).is_ok_and(|p| p == secure::proof(&plain, "app", &s.print, &nonce));
            ensure!(right, "The code is wrong");
            let key = s.home.accept(&name, &code)?;
            let proof = secure::proof(&plain, "device", &s.print, &nonce).to_hex().to_string();
            c.send(&Reply::Paired { proof, key })?;
            Ok(None)
        }
        _ => bail!("Sign in first"),
    }
}

fn check_version(v: u32) -> Result<()> {
    ensure!(v == VERSION, "{} there is too old. Update it", if v < VERSION { "TwinHold" } else { "TwinHold Link" });
    Ok(())
}

/// Runs something slow while telling the other side that it's still going. Stops it if they've gone.
fn work<T: Send>(c: &mut Conn<Stream>, f: impl FnOnce(&Meter) -> Result<T> + Send) -> Result<T> {
    let meter = Meter::default();
    std::thread::scope(|s| {
        let (tx, rx) = mpsc::channel();
        let m = &meter;
        s.spawn(move || drop(tx.send(f(m))));
        loop {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(r) => return r,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Err(e) = c.send(&Reply::Busy) {
                        meter.cancel.store(true, Ordering::Relaxed);
                        return Err(e);
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => bail!("Something went wrong on the device"),
            }
        }
    })
}

/// A folder inside a share.
struct Root {
    path: PathBuf,
    read_only: bool,
}

impl Root {
    fn find(config: &Config, root: &str) -> Result<Root> {
        let names = wire::parts(root)?;
        let f =
            config.folders.iter().find(|f| f.name == names[0]).with_context(|| format!("The device doesn't share a folder called {}", names[0]))?;
        // If the drive isn't there, everything on it would look deleted.
        let there = f.path.is_dir() && f.mount.as_ref().is_none_or(|m| files::mount_of(&f.path).is_some_and(|now| now.starts_with(m)));
        ensure!(there, "The folder {} isn't there right now. Is its drive connected?", shown(&f.path));
        let mut r = Root { path: f.path.clone(), read_only: f.read_only };
        if names.len() > 1 {
            r.path = r.at(&names[1..].join("/"))?;
            no_link(&r.path)?;
        }
        Ok(r)
    }

    /// The full path of something inside, making sure no link leads out on the way. The last part
    /// may be a link itself, because nothing follows it.
    fn at(&self, path: &str) -> Result<PathBuf> {
        let parts = wire::parts(path)?;
        let mut p = self.path.clone();
        for (n, part) in parts.iter().enumerate() {
            if cfg!(windows) {
                wire::windows_name(part)?;
            }
            if n > 0 && std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) {
                bail!("\"{path}\" goes through a link");
            }
            p.push(part);
        }
        Ok(p)
    }

    fn writable(&self) -> Result<&Root> {
        ensure!(!self.read_only, "That folder is shared as read-only");
        Ok(self)
    }
}

fn answer(config: &Config, ask: Ask, c: &mut Conn<Stream>) -> Result<()> {
    let find = |root: &str| Root::find(config, root);
    let find_to_write = |root: &str| {
        let r = find(root)?;
        r.writable()?;
        Ok::<_, anyhow::Error>(r)
    };
    let reply = match ask {
        Ask::Hello { .. } | Ask::Pair { .. } => bail!("Already signed in"),
        Ask::Scan { root, exclude } => {
            let (r, filter) = (find(&root)?, Filter::new(&exclude)?);
            let scan = work(c, |m| files::scan(&r.path, &filter, false, m))?;
            let all: Vec<wire::Listed> = scan.entries.iter().map(|(p, e)| (p.clone(), e.into())).collect();
            for part in all.chunks(1000) {
                c.send(&Reply::Found { entries: part.to_vec() })?;
            }
            let (mut blocked, mut warnings): (Vec<String>, _) = (scan.blocked.into_iter().collect(), scan.warnings);
            while blocked.len() > MOST_BLOCKED {
                let paths = blocked.split_off(blocked.len() - 1000);
                c.send(&Reply::Blocked { paths })?;
            }
            if warnings.len() > MOST_WARNINGS {
                let more = warnings.len() - MOST_WARNINGS;
                warnings.truncate(MOST_WARNINGS);
                warnings.push(format!("and {more} more were left out for reasons like these"));
            }
            Reply::Scanned { blocked, warnings, stale: scan.stale, missing: scan.missing }
        }
        Ask::Top { root } => {
            let r = find(&root)?;
            Reply::Names { names: files::top(&r.path)? }
        }
        Ask::Stat { root, path } => {
            let r = find(&root)?;
            let p = if path.is_empty() { r.path } else { r.at(&path)? };
            let e = files::stat(&p)?;
            ensure!(!e.as_ref().is_some_and(|e| matches!(e.kind, files::Kind::Link(_))), "is a link now");
            Reply::Entry { entry: e.as_ref().map(Into::into) }
        }
        Ask::CreateRoot { root } => {
            let r = find_to_write(&root)?;
            files::make_dir(&r.path, false, true)?;
            Reply::Done
        }
        Ask::Mkdir { root, path, private } => {
            files::make_dir(&find_to_write(&root)?.at(&path)?, private, false)?;
            Reply::Done
        }
        Ask::SetMode { root, path, mode } => {
            let p = find_to_write(&root)?.at(&path)?;
            no_link(&p)?;
            files::set_dir_mode(&p, mode);
            Reply::Done
        }
        Ask::RemoveFile { root, path } => {
            std::fs::remove_file(find_to_write(&root)?.at(&path)?)?;
            Reply::Done
        }
        Ask::RemoveDir { root, path } => {
            let p = find_to_write(&root)?.at(&path)?;
            no_link(&p)?;
            Reply::Empty { yes: files::remove_dir(&p)? }
        }
        Ask::Rename { root, from, to, replace } => {
            let r = find_to_write(&root)?;
            let (a, b) = (r.at(&from)?, r.at(&to)?);
            if let Some(parent) = b.parent() {
                files::make_dir(parent, to.starts_with(OWN_DIR), true)?;
            }
            if replace {
                std::fs::rename(&a, &b)?
            } else {
                files::rename_new(&a, &b)?
            }
            Reply::Done
        }
        Ask::Hash { root, path } => {
            let p = find(&root)?.at(&path)?;
            Reply::Sum { hash: work(c, |m| files::hash_file(&p, m))?.to_hex().to_string() }
        }
        Ask::Space { root } => Reply::Space { free: files::free_space(&find(&root)?.path) },
        Ask::Flush { root } => {
            // Harmless for read-only folders, and asked for both sides of a run.
            let r = find(&root)?;
            work(c, |_| flush(&r.path))?;
            Reply::Done
        }
        Ask::Get { root, path, size, mtime, block } => return get(&find(&root), &path, (size, mtime), block, c),
        Ask::Put { root, path, old, mtime, mode, verify } => {
            let r = find_to_write(&root)?;
            return put(&r, &path, old, (mtime, mode), verify, c);
        }
    };
    c.send(&reply)
}

fn no_link(p: &Path) -> Result<()> {
    ensure!(!std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()), "{} is a link", shown(p));
    Ok(())
}

/// Elsewhere every file is flushed on its own as it's written.
fn flush(path: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    rustix::fs::syncfs(std::fs::File::open(path)?)?;
    let _ = path;
    Ok(())
}

const CHANGED: &str = "changed since it was compared. The next run will pick it up";

fn get(root: &Result<Root>, path: &str, expect: (u64, i64), block: Option<u32>, c: &mut Conn<Stream>) -> Result<()> {
    // These follow the question either way, so they're read before anything can go wrong.
    let sums = block.map(|_| wire::read_sums(c)).transpose()?;
    let p = root.as_ref().map_err(|e| anyhow!("{e:#}"))?.at(path)?;
    let mut f = files::open(&p).context("can't be opened")?;
    let now = |f: &std::fs::File| Ok::<_, anyhow::Error>(Entry::from_meta(&p, &f.metadata()?)?.map(|e| (e.size, e.mtime)));
    ensure!(now(&f)? == Some(expect), CHANGED);
    let size = block.map_or(Ok(PIECE), wire::valid_block)?;
    c.send(&Reply::Done)?;
    let (mut hash, mut buf, mut total) = (blake3::Hasher::new(), vec![0; size], 0);
    let mut send = || -> Result<()> {
        for n in 0.. {
            let k = files::read_full(&mut f, &mut buf).context("can't be read")?;
            if k == 0 {
                break;
            }
            total += k as u64;
            hash.update(&buf[..k]);
            if sums.as_ref().is_some_and(|s| wire::is_same(s, n, &buf[..k])) { c.same() } else { c.data(&buf[..k]) }
                .map_err(|_| Drained("gone".into()))?;
        }
        Ok(())
    };
    if let Err(e) = send() {
        if e.downcast_ref::<Drained>().is_none() {
            c.broken()?;
        }
        return Err(e);
    }
    if total != expect.0 || now(&f)? != Some(expect) {
        c.broken()?;
        bail!(CHANGED);
    }
    c.end()?;
    c.send(&Reply::Sum { hash: hash.finalize().to_hex().to_string() })
}

fn put(root: &Root, path: &str, old: Option<(String, u32)>, (mtime, mode): (i64, u32), verify: bool, c: &mut Conn<Stream>) -> Result<()> {
    let to = root.at(path)?;
    // Only ever a new temporary file, which is renamed afterwards.
    let name = path.rsplit('/').next().unwrap_or_default();
    ensure!(name.starts_with(files::TMP_PREFIX), "Files are only written under a temporary name");
    let old = old.map(|(p, block)| Ok::<_, anyhow::Error>((files::open(&root.at(&p)?)?, wire::valid_block(block)?))).transpose()?;
    let mut out = files::create(&to).context("can't be created at the destination")?;
    let mut receive = || -> Result<()> {
        let sums = match &old {
            Some((f, block)) => Some(work(c, |m| wire::block_sums(&mut &*f, *block, &|| m.check()))?),
            None => None,
        };
        c.send(&Reply::Done)?;
        if let Some(s) = sums {
            wire::send_sums(c, &s)?;
        }
        let sum = receive_data(c, &mut out, old.as_ref().map(|(f, b)| (f, *b)))?;
        let Reply::Sum { hash } = c.recv(4096)? else { bail!("The file wasn't finished") };
        ensure!(blake3::Hash::from_hex(hash)? == sum, "was damaged on the way");
        files::set_mode(&out, mode);
        files::set_date(&out, mtime).context("can't have its date set")?;
        if verify || cfg!(not(target_os = "linux")) {
            // Can take minutes on a slow drive.
            work(c, |_| Ok(out.sync_all()?))?;
        }
        if verify {
            ensure!(work(c, |m| files::hash_file(&to, m))? == sum, "doesn't match the original after copying");
        }
        Ok(())
    };
    let done = receive();
    // Windows doesn't rename files that are open.
    drop((out, old));
    if let Err(e) = done {
        let _ = std::fs::remove_file(&to);
        return Err(e);
    }
    c.send(&Reply::Done)
}

/// How much of a file is still read after it can't be saved, so the sender gets to hear why.
const DRAIN: u64 = 64 << 20;

fn receive_data(c: &mut Conn<Stream>, out: &mut std::fs::File, old: Option<(&std::fs::File, usize)>) -> Result<blake3::Hash> {
    let (mut hash, mut buf, mut n) = (blake3::Hasher::new(), vec![], 0u64);
    let cloned = old.is_some_and(|(f, _)| files::clone_from(out, f));
    let mut total = 0;
    loop {
        let piece = c.piece(&mut buf).map_err(|e| Drained(format!("{e:#}")))?;
        let mut write = || -> Result<()> {
            match (&piece, old) {
                (Piece::Same, Some((mut f, block))) => {
                    f.seek(SeekFrom::Start(n * block as u64))?;
                    buf.resize(block, 0);
                    let k = files::read_full(&mut f, &mut buf)?;
                    buf.truncate(k);
                    if cloned {
                        out.seek(SeekFrom::Current(k as i64))?;
                    } else {
                        out.write_all(&buf)?;
                    }
                }
                (Piece::Data, _) => out.write_all(&buf)?,
                (Piece::End, _) => {}
                (Piece::Same, None) | (Piece::Broken, _) => bail!(Drained("The file wasn't finished".into())),
            }
            Ok(())
        };
        if let Err(e) = write() {
            if e.downcast_ref::<Drained>().is_some() {
                return Err(e);
            }
            return Err(drain(c, &e));
        }
        if piece == Piece::End {
            out.set_len(total)?;
            return Ok(hash.finalize());
        }
        hash.update(&buf);
        total += buf.len() as u64;
        n += 1;
    }
}

fn drain(c: &mut Conn<Stream>, why: &anyhow::Error) -> anyhow::Error {
    let (mut buf, mut seen) = (vec![], 0);
    let text = format!("can't be written ({why:#})");
    while seen < DRAIN {
        match c.piece(&mut buf) {
            Ok(Piece::End) => {
                // Its checksum still follows.
                return if c.recv::<Reply>(4096).is_ok() { Told(text).into() } else { Drained(text).into() };
            }
            Ok(Piece::Data) => seen += buf.len() as u64,
            Ok(Piece::Same) => {}
            _ => break,
        }
    }
    Drained(text).into()
}
