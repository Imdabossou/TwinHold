//! Backs up mailboxes over IMAP or POP3. Every message becomes an .eml file, in folders like the mailbox's.
//! The mailbox is only ever read.

use crate::model::{Dirs, read_settings, write_private};
use crate::store::{Entry, Kind, Meter, Scan};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufRead, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use twinhold_link::files::Filter;

/// A source like `mailbox:work`.
pub const PREFIX: &str = "mailbox:";

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Account {
    pub server: String,
    pub port: u16,
    pub user: String,
    /// Off only for a server on this computer, such as a mail bridge.
    pub tls: bool,
    #[serde(default)]
    pub pop3: bool,
}

fn secret(name: &str) -> String {
    format!("_mailbox-{name}")
}

pub fn load(dirs: &Dirs) -> Result<BTreeMap<String, Account>> {
    read_settings(&dirs.config.join("mailboxes.json"))
}

/// Saves an account once signing in has worked. `values` are the fields of the mailbox services.
pub fn add(dirs: &Dirs, name: &str, pop3: bool, values: &[String]) -> Result<()> {
    crate::remotes::valid_name(name)?;
    let mut all = load(dirs)?;
    if all.contains_key(name) {
        bail!("There's already a mailbox called {name}.");
    }
    let get = |n: usize| values.get(n).map_or("", |v| v.trim());
    let usual = if pop3 { 995 } else { 993 };
    let port = if get(1).is_empty() { usual } else { get(1).parse().context("The port isn't a number")? };
    let mut a = Account { server: get(0).into(), port, user: get(2).into(), tls: true, pop3 };
    ensure!(!a.server.is_empty() && !a.user.is_empty(), "Fill in the server and the user name.");
    a.tls = !(local(&a.server) && port != usual);
    let password = values.get(3).map_or("", String::as_str);
    connect(&a, password)?.end();
    dirs.set_password(&secret(name), password)?;
    all.insert(name.to_owned(), a);
    save(dirs, &all)
}

fn save(dirs: &Dirs, all: &BTreeMap<String, Account>) -> Result<()> {
    write_private(&dirs.config.join("mailboxes.json"), &serde_json::to_vec_pretty(all)?)
}

/// Forgets an account and its password. The mailbox and its backups stay.
pub fn remove(dirs: &Dirs, name: &str) -> Result<()> {
    let mut all = load(dirs)?;
    all.remove(name).with_context(|| format!("There's no mailbox called {name}."))?;
    save(dirs, &all)?;
    dirs.forget_password(&secret(name))
}

fn local(server: &str) -> bool {
    matches!(server, "localhost" | "127.0.0.1" | "::1")
}

trait Stream: Read + Write + Send {}
impl<T: Read + Write + Send> Stream for T {}

enum Session {
    /// The connection, and the folder that's open in it.
    Imap(Box<imap::Session<Box<dyn Stream>>>, String),
    Pop(Pop),
}

impl Session {
    fn end(&mut self) {
        match self {
            Session::Imap(s, _) => drop(s.logout()),
            Session::Pop(p) => drop(p.ask("QUIT")),
        }
    }
}

/// POP3 only has one list of messages. Nothing is deleted, because DELE is never sent.
struct Pop {
    stream: std::io::BufReader<Box<dyn Stream>>,
    /// An answer broke off, so what comes next could be the rest of that one.
    lost: bool,
}

impl Pop {
    fn new(stream: Box<dyn Stream>, a: &Account, password: &str) -> Result<Pop> {
        ensure!(!a.user.contains(['\r', '\n']) && !password.contains(['\r', '\n']), "The user name or password has a line break in it.");
        let mut p = Pop { stream: std::io::BufReader::new(stream), lost: false };
        p.answer()?;
        p.ask(&format!("USER {}", a.user)).and_then(|_| p.ask(&format!("PASS {password}"))).context(SIGN_IN)?;
        Ok(p)
    }

    fn line(&mut self) -> Result<Vec<u8>> {
        let mut line = vec![];
        if !self.lost {
            // Nobody sends lines this long on purpose.
            let read = (&mut self.stream).take(16 << 20).read_until(b'\n', &mut line);
            self.lost = read.is_err() || !line.ends_with(b"\n");
        }
        ensure!(!self.lost, "The connection to the mail server broke off");
        Ok(line)
    }

    fn answer(&mut self) -> Result<String> {
        let line = String::from_utf8_lossy(&self.line()?).trim_end().to_owned();
        match line.strip_prefix("+OK") {
            Some(rest) => Ok(rest.trim().to_owned()),
            None => bail!("{}", line.trim_start_matches("-ERR").trim()),
        }
    }

    fn ask(&mut self, command: &str) -> Result<String> {
        let to = self.stream.get_mut();
        to.write_all(format!("{command}\r\n").as_bytes())?;
        to.flush()?;
        self.answer()
    }

    /// An answer of many lines ends with a lone dot. Lines that start with one have it doubled.
    fn body(&mut self, command: &str) -> Result<Vec<u8>> {
        self.ask(command)?;
        let mut all = vec![];
        loop {
            let line = self.line()?;
            match line.strip_prefix(b".") {
                Some(b"\r\n" | b"\n") => return Ok(all),
                Some(rest) => all.extend(rest),
                None => all.extend(line),
            }
        }
    }

    /// The second word of each line, by message number.
    fn table(&mut self, command: &str) -> Result<BTreeMap<u32, String>> {
        let text = String::from_utf8_lossy(&self.body(command)?).into_owned();
        let row = |l: &str| l.split_once(' ').and_then(|(n, v)| Some((n.parse().ok()?, v.trim().to_owned())));
        text.lines().map(|l| row(l).context("The mail server's list can't be read")).collect()
    }
}

const SIGN_IN: &str = "Signing in to the mailbox didn't work";

fn connect(a: &Account, password: &str) -> Result<Session> {
    let fail = || format!("Couldn't connect to {}", a.server);
    let mut tcp = Err(anyhow!("there's no such server"));
    for to in (a.server.as_str(), a.port).to_socket_addrs().with_context(fail)? {
        tcp = TcpStream::connect_timeout(&to, Duration::from_secs(20)).map_err(Into::into);
        if tcp.is_ok() {
            break;
        }
    }
    let tcp = tcp.with_context(fail)?;
    tcp.set_read_timeout(Some(Duration::from_secs(120)))?;
    tcp.set_write_timeout(Some(Duration::from_secs(120)))?;
    let stream: Box<dyn Stream> = if a.tls {
        let mut roots = rustls::RootCertStore::empty();
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        #[expect(deprecated, reason = "ring is the provider the mail sender uses too")]
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let name = rustls::pki_types::ServerName::try_from(a.server.clone())?;
        Box::new(rustls::StreamOwned::new(rustls::ClientConnection::new(Arc::new(config), name)?, tcp))
    } else {
        ensure!(local(&a.server), "The password isn't sent to another computer without encryption.");
        Box::new(tcp)
    };
    if a.pop3 {
        return Ok(Session::Pop(Pop::new(stream, a, password)?));
    }
    let mut client = imap::Client::new(stream);
    client.read_greeting().with_context(fail)?;
    let s = client.login(&a.user, password).map_err(|(e, _)| e).context(SIGN_IN)?;
    Ok(Session::Imap(Box::new(s), String::new()))
}

/// A folder has the number 0, which no message has.
struct Message {
    folder: String,
    uid: u32,
    entry: Entry,
}

pub struct Mail {
    session: Mutex<Session>,
    found: Mutex<BTreeMap<String, Message>>,
}

impl Mail {
    pub fn open(dirs: &Dirs, path: &str) -> Result<Mail> {
        let name = path.trim().strip_prefix(PREFIX).unwrap_or_default().trim_matches('/');
        let all = load(dirs)?;
        let a = all.get(name).with_context(|| format!("There's no mailbox called \"{name}\". Add it under Remotes."))?;
        let password = dirs.password(&secret(name)).context("The mailbox's password isn't saved. Add the mailbox again.")?;
        Ok(Mail { session: Mutex::new(connect(a, &password)?), found: Mutex::default() })
    }

    pub fn scan(&self, filter: &Filter, meter: &Meter, out: &mut Scan) -> Result<()> {
        let mut guard = self.session.lock().unwrap();
        let (s, open) = match &mut *guard {
            Session::Imap(s, open) => (s, open),
            Session::Pop(p) => {
                *self.found.lock().unwrap() = scan_pop(p, filter, out)?;
                return Ok(());
            }
        };
        let folders: Vec<(String, String)> = s
            .list(Some(""), Some("*"))?
            .iter()
            .filter(|n| !n.attributes().contains(&imap_proto::NameAttribute::NoSelect))
            .map(|n| (n.name().to_owned(), folder_path(n.name(), n.delimiter())))
            .collect();
        let mut found = BTreeMap::new();
        let folder_entry = Entry { kind: Kind::Dir, size: 0, mtime: 0, mode: 0 };
        for (folder, path) in folders {
            meter.check()?;
            if filter.excluded_deep(&path, true) {
                continue;
            }
            let up = path.match_indices('/').map(|(i, _)| &path[..i]).chain([path.as_str()]);
            up.for_each(|d| {
                out.entries.insert(d.to_owned(), folder_entry.clone());
                found.insert(d.to_owned(), Message { folder: String::new(), uid: 0, entry: folder_entry.clone() });
            });
            // Opening read-only doesn't mark anything as read.
            let info = match s.examine(&folder) {
                Ok(i) => i,
                Err(imap::Error::No(e)) => {
                    out.block(&path, format!("can't be opened ({e})"));
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            open.clone_from(&folder);
            // Servers give every message a number that stays the same for as long as this one does.
            let Some(validity) = info.uid_validity else {
                out.block(&path, "can't be backed up, because the server doesn't number its messages");
                continue;
            };
            if info.exists == 0 {
                continue;
            }
            let list = s.uid_fetch("1:*", "(UID RFC822.SIZE INTERNALDATE)")?;
            if list.len() < info.exists as usize {
                // Missing ones mustn't look deleted.
                out.block(&path, "can't be listed completely");
            }
            for m in list.iter() {
                let (Some(uid), Some(size)) = (m.uid, m.size) else {
                    out.block(&path, "can't be listed completely");
                    continue;
                };
                let file = format!("{path}/{validity}-{uid}.eml");
                if filter.excluded(&file, false) {
                    continue;
                }
                meter.seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let mtime = m.internal_date().map_or(0, |d| d.timestamp().saturating_mul(1_000_000_000));
                let entry = Entry { kind: Kind::File, size: size.into(), mtime, mode: 0 };
                if found.insert(file.clone(), Message { folder: folder.clone(), uid, entry: entry.clone() }).is_some() {
                    out.block(&file, "there are two folders with this name");
                }
                out.entries.insert(file, entry);
            }
        }
        *self.found.lock().unwrap() = found;
        Ok(())
    }

    /// Messages and folders never change, so what the scan saw still holds.
    pub fn stat(&self, path: &str) -> Option<Entry> {
        self.found.lock().unwrap().get(path).map(|m| m.entry.clone())
    }

    /// Saves a message as a file with the date it arrived.
    pub fn save(&self, path: &str, to: &std::path::Path) -> Result<()> {
        let (folder, uid, mtime) = {
            let found = self.found.lock().unwrap();
            let m = found.get(path).context("is no longer in the mailbox")?;
            (m.folder.clone(), m.uid, m.entry.mtime)
        };
        let mut guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
        let mut f = std::fs::File::create(to)?;
        let mtime = match &mut *guard {
            Session::Imap(s, open) => {
                if *open != folder {
                    s.examine(&folder)?;
                    *open = folder;
                }
                let got = s.uid_fetch(uid.to_string(), "(UID BODY.PEEK[])")?;
                f.write_all(got.iter().find(|m| m.uid == Some(uid)).and_then(|m| m.body()).context("is no longer in the mailbox")?)?;
                mtime
            }
            Session::Pop(p) => {
                let body = p.body(&format!("RETR {uid}"))?;
                f.write_all(&body)?;
                sent(&body).unwrap_or(mtime)
            }
        };
        f.set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_nanos(mtime.max(0) as u64))?;
        Ok(())
    }
}

impl Drop for Mail {
    fn drop(&mut self) {
        if let Ok(s) = self.session.get_mut() {
            s.end();
        }
    }
}

/// Messages are told apart by the name the server gives each one, which never changes.
fn scan_pop(p: &mut Pop, filter: &Filter, out: &mut Scan) -> Result<BTreeMap<String, Message>> {
    const INBOX: &str = "Inbox";
    let names = p.table("UIDL").context("This server doesn't name its messages, so they can't be backed up")?;
    let sizes = p.table("LIST")?;
    let mut found = BTreeMap::new();
    let mut add = |path: String, uid, entry: Entry| {
        out.entries.insert(path.clone(), entry.clone());
        if found.insert(path.clone(), Message { folder: String::new(), uid, entry }).is_some() {
            out.block(&path, "the server gave two messages the same name");
        }
    };
    add(INBOX.to_owned(), 0, Entry { kind: Kind::Dir, size: 0, mtime: 0, mode: 0 });
    for (n, name) in names {
        // The server's own names may hold any character.
        let path = format!("{INBOX}/{}.eml", &blake3::hash(name.as_bytes()).to_hex()[..24]);
        if !filter.excluded_deep(&path, false) {
            let size = sizes.get(&n).and_then(|s| s.parse().ok()).context("The mail server's list can't be read")?;
            add(path, n, Entry { kind: Kind::File, size, mtime: 0, mode: 0 });
        }
    }
    Ok(found)
}

/// When a message says it was sent, in nanoseconds since 1970.
fn sent(message: &[u8]) -> Option<i64> {
    let head = String::from_utf8_lossy(&message[..message.len().min(64 << 10)]).into_owned();
    let line = head.lines().take_while(|l| !l.is_empty()).find(|l| l.get(..5).is_some_and(|n| n.eq_ignore_ascii_case("date:")))?;
    // Some add the time zone's name in brackets.
    let date = line[5..].split('(').next()?.trim();
    chrono::DateTime::parse_from_rfc2822(date).ok()?.timestamp_nanos_opt()
}

/// A folder's path on disk. Nothing the server sends can lead outside the backup.
fn folder_path(name: &str, delimiter: Option<&str>) -> String {
    let name = decode(name).unwrap_or_else(|| name.to_owned());
    let parts: Vec<&str> = match delimiter {
        Some(d) if !d.is_empty() => name.split(d).collect(),
        _ => vec![&name],
    };
    let clean = |p: &&str| {
        let p: String = p.chars().map(|c| if c == '/' || c.is_control() { '_' } else { c }).collect();
        if matches!(p.as_str(), "" | "." | "..") { "_".to_owned() } else { p }
    };
    parts.iter().map(clean).collect::<Vec<_>>().join("/")
}

/// IMAP's own variant of UTF-7, in which "Entw&APw-rfe" is "Entwürfe".
fn decode(s: &str) -> Option<String> {
    let (mut out, mut rest) = (String::new(), s);
    while let Some((plain, after)) = rest.split_once('&') {
        out += plain;
        let (code, next) = after.split_once('-')?;
        rest = next;
        if code.is_empty() {
            out.push('&');
            continue;
        }
        let (mut bits, mut have, mut units) = (0u32, 0, vec![]);
        for c in code.bytes() {
            let v = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+,".iter().position(|x| *x == c)?;
            bits = bits << 6 | v as u32;
            have += 6;
            if have >= 16 {
                have -= 16;
                units.push((bits >> have) as u16);
                bits &= (1 << have) - 1;
            }
        }
        out += &String::from_utf16(&units).ok()?;
    }
    Some(out + rest)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    #[test]
    fn folder_names_are_readable_and_safe() {
        assert_eq!(folder_path("Entw&APw-rfe", Some("/")), "Entwürfe");
        assert_eq!(folder_path("A.B &- C", Some(".")), "A/B & C");
        assert_eq!(folder_path("../../etc", Some("/")), "_/_/etc");
        assert_eq!(folder_path("a/b", Some(".")), "a_b");
        assert_eq!(folder_path("bad &code", None), "bad &code");
    }

    #[test]
    fn dates_come_from_the_header_only() {
        assert_eq!(sent(b"To: x\r\ndate: Wed, 17 Jul 2024 02:44:25 +0200 (CEST)\r\n\r\nhi"), Some(1_721_177_065_000_000_000));
        assert_eq!(sent(b"To: x\r\n\r\nDate: Wed, 17 Jul 2024 02:44:25 +0200\r\n"), None);
    }

    /// Gives its pieces one by one. An empty one is a connection that stalls for too long.
    struct Script(Vec<&'static str>);
    impl Read for Script {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            match self.0.remove(0) {
                "" => Err(std::io::ErrorKind::WouldBlock.into()),
                s => {
                    b[..s.len()].copy_from_slice(s.as_bytes());
                    Ok(s.len())
                }
            }
        }
    }
    impl Write for Script {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn the_rest_of_one_message_is_never_taken_for_another() {
        let script = Script(vec!["+OK\r\nhalf\r\n", "", "+OK but still the first\r\n.\r\n"]);
        let mut p = Pop { stream: std::io::BufReader::new(Box::new(script)), lost: false };
        assert!(p.body("RETR 1").is_err());
        assert!(p.body("RETR 2").is_err());
    }

    /// The same over POP3.
    pub fn serve_pop(messages: Arc<Mutex<BTreeMap<u32, String>>>) -> u16 {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for s in server.incoming().flatten() {
                let all: Vec<(u32, String)> = messages.lock().unwrap().clone().into_iter().collect();
                std::thread::spawn(move || {
                    let mut w = s.try_clone().unwrap();
                    write!(w, "+OK ready\r\n").unwrap();
                    for line in BufReader::new(s).lines().map_while(Result::ok) {
                        let list = |f: &dyn Fn(&(u32, String)) -> String| {
                            let rows: String = all.iter().enumerate().map(|(n, m)| format!("{} {}\r\n", n + 1, f(m))).collect();
                            format!("+OK\r\n{rows}.\r\n")
                        };
                        let r = match line.split_once(' ').unwrap_or((&line, "")) {
                            ("PASS", "right") | ("USER", _) => "+OK\r\n".into(),
                            ("UIDL", _) => list(&|m| format!("id/{}", m.0)),
                            ("LIST", _) => list(&|m| m.1.len().to_string()),
                            ("RETR", n) => {
                                let text = &all[n.parse::<usize>().unwrap() - 1].1;
                                format!("+OK\r\n{}.\r\n", text.replace("\n.", "\n.."))
                            }
                            _ => "-ERR no\r\n".into(),
                        };
                        if w.write_all(r.as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        port
    }

    /// A small mail server holding these messages in INBOX, for as many connections as needed.
    pub fn serve(messages: Arc<Mutex<BTreeMap<u32, String>>>) -> u16 {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for s in server.incoming().flatten() {
                let messages = messages.clone();
                std::thread::spawn(move || answer(s, &messages));
            }
        });
        port
    }

    fn answer(s: TcpStream, messages: &Mutex<BTreeMap<u32, String>>) {
        let mut w = s.try_clone().unwrap();
        write!(w, "* OK ready\r\n").unwrap();
        for line in BufReader::new(s).lines().map_while(Result::ok) {
            let (tag, command) = line.split_once(' ').unwrap();
            let all = messages.lock().unwrap().clone();
            let mut r = String::new();
            let mut end = "OK done";
            if command.starts_with("LOGIN") {
                end = if command.contains("right") { "OK in" } else { "NO wrong password" };
            } else if command.starts_with("LIST") {
                r = "* LIST (\\Noselect) \"/\" \"Top\"\r\n* LIST () \"/\" \"INBOX\"\r\n* LIST () \"/\" \"Entw&APw-rfe\"\r\n".into();
            } else if command.starts_with("EXAMINE") {
                let n = if command.contains("INBOX") { all.len() } else { 0 };
                r = format!("* FLAGS ()\r\n* {n} EXISTS\r\n* 0 RECENT\r\n* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT 99] ok\r\n");
            } else if command.starts_with("UID FETCH 1:*") {
                for (n, (uid, text)) in all.iter().enumerate() {
                    let n = n + 1;
                    r += &format!("* {n} FETCH (UID {uid} RFC822.SIZE {} INTERNALDATE \"17-Jul-2024 02:44:25 +0000\")\r\n", text.len() + 5);
                }
            } else if let Some(rest) = command.strip_prefix("UID FETCH ") {
                let uid: u32 = rest.split(' ').next().unwrap().parse().unwrap();
                if let Some(text) = all.get(&uid) {
                    r = format!("* 1 FETCH (UID {uid} BODY[] {{{}}}\r\n{text})\r\n", text.len());
                }
            }
            if write!(w, "{r}{tag} {end}\r\n").is_err() {
                return;
            }
        }
    }
}
