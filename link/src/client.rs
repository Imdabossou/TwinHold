//! TwinHold's side of the connection to a device.

use crate::files::{self, Entry, Filter, Kind, Meter, Scan};
use crate::secure::{self, Print};
use crate::wire::{self, ASK, Ask, Conn, DELTA_FROM, Found, PIECE, PORT, Piece, Reply, Share, Tcp, Told, VERSION};
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::collections::BTreeMap;
use std::io::{Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Stream = rustls::StreamOwned<rustls::ClientConnection, Tcp>;

/// The device says something at least every second, so this long means it's gone.
const PATIENCE: Duration = Duration::from_secs(60);
/// The device hangs up on connections that aren't used for longer than this.
const FRESH: Duration = Duration::from_secs(120);
/// The device may have restarted or slept if a connection wasn't used for longer than this.
const DOUBTFUL: Duration = Duration::from_secs(2);
/// After the device couldn't be reached, others waiting for it don't try again for this long.
const GIVEN_UP: Duration = Duration::from_secs(30);

/// Marks errors after which it's no use to go on with the next file.
#[derive(Debug)]
pub struct Lost;

impl std::fmt::Display for Lost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The device can't be reached any more")
    }
}

impl std::error::Error for Lost {}

fn open(address: &str, print: Option<Print>) -> Result<Conn<Stream>> {
    let fail = || format!("Couldn't connect to {address}");
    let mut last = anyhow!("there's no such computer");
    for to in resolve(address).with_context(fail)? {
        match TcpStream::connect_timeout(&to, Duration::from_secs(5)) {
            Ok(tcp) => {
                let mut s = rustls::StreamOwned::new(secure::client(print)?, Tcp::new(tcp, PATIENCE)?);
                s.sock.until = Some(Instant::now() + Duration::from_secs(15));
                while s.conn.is_handshaking() {
                    s.conn.complete_io(&mut s.sock).with_context(fail)?;
                }
                s.sock.until = None;
                return Ok(Conn(s));
            }
            Err(e) => last = e.into(),
        }
    }
    Err(last.context(fail()))
}

/// A name or address, with or without a port.
fn resolve(address: &str) -> Result<Vec<SocketAddr>> {
    let a = address.trim();
    ensure!(!a.is_empty(), "Fill in the device's address.");
    if let Ok(ip) = a.parse::<std::net::IpAddr>() {
        return Ok(vec![(ip, PORT).into()]);
    }
    Ok(if a.contains(':') { a.to_socket_addrs()? } else { (a, PORT).to_socket_addrs()? }.collect())
}

/// What has to be remembered about a device.
#[derive(Debug, Clone)]
pub struct Paired {
    pub print: Print,
    pub key: String,
}

pub fn pair(address: &str, code: &str, my_name: &str) -> Result<Paired> {
    let code = secure::read_code(code)?;
    let mut c = open(address, None)?;
    let cert = c.0.conn.peer_certificates().and_then(<[_]>::first).context("The device has no certificate")?;
    let print = *blake3::hash(cert).as_bytes();
    let nonce = secure::random::<32>();
    let proof = secure::proof(&code, "app", &print, &nonce).to_hex().to_string();
    c.send(&Ask::Pair { version: VERSION, name: my_name.into(), nonce: data_encoding::HEXLOWER.encode(&nonce), proof })?;
    let Reply::Paired { proof, key } = c.reply(&mut || Ok(()))? else { bail!(ODD) };
    // Without this, somebody in between could hand out a key of their own.
    ensure!(blake3::Hash::from_hex(proof)? == secure::proof(&code, "device", &print, &nonce), "The device couldn't prove that it knows the code.");
    Ok(Paired { print, key })
}

const ODD: &str = "The device gave an answer that doesn't fit";

/// Devices on this network that answer within a moment.
pub fn search(port: u16, wait: Duration) -> Vec<(SocketAddr, Found)> {
    let mut all: Vec<(SocketAddr, Found)> = vec![];
    let Ok(udp) = UdpSocket::bind(("0.0.0.0", 0)) else { return all };
    let _ = udp.set_broadcast(true);
    let _ = udp.send_to(ASK, ("255.255.255.255", port));
    // For one on this computer, which a broadcast may not reach.
    let _ = udp.send_to(ASK, ("127.0.0.1", port));
    let end = Instant::now() + wait;
    let mut b = [0; 1024];
    while let Some(left) = end.checked_duration_since(Instant::now()).filter(|l| !l.is_zero()) {
        let _ = udp.set_read_timeout(Some(left));
        if let Ok((n, mut from)) = udp.recv_from(&mut b)
            && let Ok(f) = serde_json::from_slice::<Found>(&b[..n])
        {
            from.set_port(f.port);
            if !all.iter().any(|(_, x)| x.print == f.print) {
                all.push((from, f));
            }
        }
    }
    all
}

pub struct Client {
    address: String,
    paired: Paired,
    idle: Mutex<Vec<(Instant, Conn<Stream>)>>,
    /// Held while connecting, because the device only lets a few sign in at once. When it last
    /// couldn't be reached.
    failed: Mutex<Option<Instant>>,
    pub name: String,
    pub system: String,
    pub shares: Vec<Share>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.name)
    }
}

fn hello(address: &str, p: &Paired) -> Result<(Conn<Stream>, Reply)> {
    let mut c = open(address, Some(p.print))?;
    c.send(&Ask::Hello { version: VERSION, key: p.key.clone() })?;
    let r = c.reply(&mut || Ok(()))?;
    Ok((c, r))
}

impl Client {
    pub fn connect(address: &str, paired: Paired) -> Result<Client> {
        let (c, r) = hello(address, &paired)?;
        let Reply::Welcome { name, system, shares, .. } = r else { bail!(ODD) };
        Ok(Client { address: address.into(), paired, idle: Mutex::new(vec![(Instant::now(), c)]), failed: Mutex::default(), name, system, shares })
    }

    /// Runs one exchange on a connection of its own, and keeps that for the next if it still works.
    fn with<T>(&self, f: impl FnOnce(&mut Conn<Stream>) -> Result<T>) -> Result<T> {
        let mut c = match self.ready() {
            Some(c) => c,
            None => self.sign_in()?,
        };
        let r = f(&mut c);
        // After "no, because", the connection is as good as before.
        if r.as_ref().map_or_else(|e| e.downcast_ref::<Told>().is_some(), |_| true) {
            self.idle.lock().unwrap_or_else(|e| e.into_inner()).push((Instant::now(), c));
        }
        r
    }

    /// A connection from before that still works.
    fn ready(&self) -> Option<Conn<Stream>> {
        let (used, mut c) = {
            let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
            idle.retain(|(used, _)| used.elapsed() < FRESH);
            idle.pop()?
        };
        if used.elapsed() < DOUBTFUL {
            return Some(c);
        }
        // It already knows who this is, and says so if it's still there.
        c.0.sock.patience = Duration::from_secs(5);
        let there = c.send(&Ask::Hello { version: VERSION, key: String::new() }).and_then(|()| c.reply(&mut || Ok(())));
        c.0.sock.patience = PATIENCE;
        if there.is_err_and(|e| e.downcast_ref::<Told>().is_some()) {
            return Some(c);
        }
        // Whatever ended this one ended the others too.
        self.idle.lock().unwrap_or_else(|e| e.into_inner()).retain(|(used, _)| used.elapsed() < DOUBTFUL);
        None
    }

    /// Another connection. Tries for a moment, because the device may be starting again.
    fn sign_in(&self) -> Result<Conn<Stream>> {
        let mut failed = self.failed.lock().unwrap_or_else(|e| e.into_inner());
        ensure!(failed.is_none_or(|t| t.elapsed() > GIVEN_UP), Lost);
        let mut tries = 0;
        loop {
            tries += 1;
            match hello(&self.address, &self.paired) {
                Ok((c, _)) => {
                    *failed = None;
                    return Ok(c);
                }
                Err(e) if tries < 3 && e.downcast_ref::<std::io::Error>().is_some() => std::thread::sleep(Duration::from_secs(2)),
                Err(e) => {
                    *failed = Some(Instant::now());
                    return Err(e.context(Lost));
                }
            }
        }
    }

    fn ask(&self, ask: &Ask, meter: &Meter) -> Result<Reply> {
        self.with(|c| {
            c.send(ask)?;
            c.reply(&mut || meter.check())
        })
    }
}

/// A folder on a device, such as `Documents/work`.
#[derive(Clone, Debug)]
pub struct Folder {
    pub device: Arc<Client>,
    pub root: String,
}

fn done(r: Reply) -> Result<()> {
    if matches!(r, Reply::Done) { Ok(()) } else { bail!(ODD) }
}

/// Names from a device become paths here, so they get the same checks as the other way round.
fn safe(path: &str) -> Result<()> {
    wire::parts(path).map(drop)
}

impl Folder {
    fn ask(&self, ask: &Ask) -> Result<Reply> {
        self.device.ask(ask, &Meter::default())
    }

    /// A folder below this one.
    pub fn below(&self, path: &str) -> Folder {
        Folder { device: self.device.clone(), root: files::join(&self.root, path) }
    }

    pub fn scan(&self, filter: &Filter, meter: &Meter) -> Result<Scan> {
        self.device.with(|c| {
            c.send(&Ask::Scan { root: self.root.clone(), exclude: filter.exclude.clone() })?;
            let (mut entries, mut left_out) = (BTreeMap::new(), std::collections::BTreeSet::new());
            loop {
                match c.reply(&mut || meter.check())? {
                    Reply::Found { entries: some } => {
                        meter.check()?;
                        meter.seen.fetch_add(some.len() as u64, std::sync::atomic::Ordering::Relaxed);
                        for (path, e) in some {
                            safe(&path)?;
                            entries.insert(path, Entry::from(e));
                        }
                    }
                    Reply::Blocked { paths } => left_out.extend(paths),
                    Reply::Scanned { blocked, warnings, stale, missing } => {
                        stale.iter().try_for_each(|p| safe(p))?;
                        left_out.extend(blocked);
                        return Ok(Scan { entries, blocked: left_out, warnings, stale, missing, ..Scan::default() });
                    }
                    _ => bail!(ODD),
                }
            }
        })
    }

    pub fn top(&self) -> Result<Option<Vec<String>>> {
        let Reply::Names { names } = self.ask(&Ask::Top { root: self.root.clone() })? else { bail!(ODD) };
        names.iter().flatten().try_for_each(|n| safe(n))?;
        Ok(names)
    }

    /// An empty path means this folder itself.
    pub fn stat(&self, path: &str) -> Result<Option<Entry>> {
        match self.ask(&Ask::Stat { root: self.root.clone(), path: path.into() })? {
            Reply::Entry { entry } => Ok(entry.map(Into::into)),
            _ => bail!(ODD),
        }
    }

    pub fn create_root(&self) -> Result<()> {
        done(self.ask(&Ask::CreateRoot { root: self.root.clone() })?)
    }

    pub fn mkdir(&self, path: &str, private: bool) -> Result<()> {
        done(self.ask(&Ask::Mkdir { root: self.root.clone(), path: path.into(), private })?)
    }

    pub fn set_mode(&self, path: &str, mode: u32) -> Result<()> {
        done(self.ask(&Ask::SetMode { root: self.root.clone(), path: path.into(), mode })?)
    }

    pub fn remove_file(&self, path: &str) -> Result<()> {
        done(self.ask(&Ask::RemoveFile { root: self.root.clone(), path: path.into() })?)
    }

    /// Only if it's empty. False if something is still in it.
    pub fn remove_dir(&self, path: &str) -> Result<bool> {
        match self.ask(&Ask::RemoveDir { root: self.root.clone(), path: path.into() })? {
            Reply::Empty { yes } => Ok(yes),
            _ => bail!(ODD),
        }
    }

    pub fn rename(&self, from: &str, to: &str, replace: bool) -> Result<()> {
        done(self.ask(&Ask::Rename { root: self.root.clone(), from: from.into(), to: to.into(), replace })?)
    }

    pub fn hash(&self, path: &str, meter: &Meter) -> Result<blake3::Hash> {
        match self.device.ask(&Ask::Hash { root: self.root.clone(), path: path.into() }, meter)? {
            Reply::Sum { hash } => Ok(blake3::Hash::from_hex(hash)?),
            _ => bail!(ODD),
        }
    }

    pub fn free_space(&self) -> Result<Option<u64>> {
        match self.ask(&Ask::Space { root: self.root.clone() })? {
            Reply::Space { free } => Ok(free),
            _ => bail!(ODD),
        }
    }

    pub fn flush(&self) -> Result<()> {
        done(self.ask(&Ask::Flush { root: self.root.clone() })?)
    }

    /// Downloads a file to `tmp`, which mustn't exist yet. `old` is the local file it will replace,
    /// whose parts don't have to be sent again.
    pub fn get(&self, path: &str, e: &Entry, tmp: &Path, old: Option<&Path>, meter: &Meter) -> Result<blake3::Hash> {
        let mut out = files::create(tmp).context("can't be created at the destination")?;
        let old = old.filter(|_| e.size >= DELTA_FROM).and_then(|p| files::open(p).ok());
        let block = old.as_ref().map(|_| wire::block_size(e.size));
        let size = block.map_or(PIECE, |b| b as usize);
        let sums = match &old {
            Some(f) => Some(wire::block_sums(&mut &*f, size, &|| meter.check()).context("The old file can't be read")?),
            None => None,
        };
        let cloned = old.as_ref().is_some_and(|f| files::clone_from(&out, f));
        self.device.with(|c| {
            c.send(&Ask::Get { root: self.root.clone(), path: path.into(), size: e.size, mtime: e.mtime, block })?;
            if let Some(s) = &sums {
                wire::send_sums(c, s)?;
            }
            done(c.reply(&mut || meter.check())?)?;
            let (mut hash, mut buf, mut total) = (blake3::Hasher::new(), vec![], 0u64);
            loop {
                let skip = match c.piece(&mut buf)? {
                    Piece::End => break,
                    Piece::Broken => {
                        c.reply(&mut || Ok(()))?;
                        bail!(ODD);
                    }
                    Piece::Data => false,
                    Piece::Same => {
                        let mut f = old.as_ref().context(ODD)?;
                        f.seek(SeekFrom::Start(total))?;
                        buf.resize(size, 0);
                        let k = files::read_full(&mut f, &mut buf)?;
                        buf.truncate(k);
                        cloned
                    }
                };
                if skip { out.seek(SeekFrom::Current(buf.len() as i64)).map(drop) } else { out.write_all(&buf) }.context("can't be written")?;
                hash.update(&buf);
                total += buf.len() as u64;
                ensure!(total <= e.size, ODD);
                meter.copied(buf.len() as u64)?;
            }
            let Reply::Sum { hash: want } = c.reply(&mut || Ok(()))? else { bail!(ODD) };
            let hash = hash.finalize();
            ensure!(total == e.size && blake3::Hash::from_hex(want)? == hash, "was damaged on the way");
            out.set_len(total)?;
            files::set_mode(&out, e.mode);
            files::set_date(&out, e.mtime).context("can't have its date set")?;
            Ok(hash)
        })
    }

    /// Uploads a file to the temporary name `tmp`. `old` is the file there that it will replace.
    pub fn put(&self, from: &Path, e: &Entry, tmp: &str, old: Option<&str>, verify: bool, meter: &Meter) -> Result<()> {
        let mut f = files::open(from).context("can't be opened")?;
        let block = wire::block_size(e.size);
        let old = old.filter(|_| e.size >= DELTA_FROM).map(|o| (o.to_owned(), block));
        let size = if old.is_some() { block as usize } else { PIECE };
        self.device.with(|c| {
            c.send(&Ask::Put { root: self.root.clone(), path: tmp.into(), old: old.clone(), mtime: e.mtime, mode: e.mode, verify })?;
            done(c.reply(&mut || meter.check())?)?;
            let sums = old.as_ref().map(|_| wire::read_sums(c)).transpose()?;
            let (mut hash, mut buf, mut total) = (blake3::Hasher::new(), vec![0; size], 0);
            for n in 0.. {
                let k = files::read_full(&mut f, &mut buf).context("can't be read")?;
                if k == 0 {
                    break;
                }
                hash.update(&buf[..k]);
                total += k as u64;
                let sent = if sums.as_ref().is_some_and(|s| wire::is_same(s, n, &buf[..k])) { c.same() } else { c.data(&buf[..k]) };
                // If the device gave up, it may have said why.
                sent.map_err(|e| c.reply(&mut || Ok(())).err().unwrap_or(e))?;
                meter.copied(k as u64)?;
            }
            let now = Entry::from_meta(from, &f.metadata()?)?.context("has an unexpected file type")?;
            // Hanging up here makes the device throw its copy away.
            ensure!(
                total == e.size && now.size == e.size && now.mtime == e.mtime && now.kind == Kind::File,
                "changed while it was being copied. The next run will pick it up"
            );
            c.end()?;
            c.send(&Reply::Sum { hash: hash.finalize().to_hex().to_string() })?;
            done(c.reply(&mut || meter.check())?)
        })
    }
}
