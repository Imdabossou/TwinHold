//! Backs up mailboxes over IMAP. Every message becomes an .eml file, in folders like the mailbox's.
//! The mailbox is only ever read.

use crate::filter::Filter;
use crate::model::{Dirs, write_private};
use crate::store::{Entry, Kind, Meter, Scan};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A source like `mailbox:work`.
pub const PREFIX: &str = "mailbox:";

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Account {
    pub server: String,
    pub port: u16,
    pub user: String,
    /// Off only for a server on this computer, such as a mail bridge.
    pub tls: bool,
}

fn secret(name: &str) -> String {
    format!("_mailbox-{name}")
}

pub fn load(dirs: &Dirs) -> BTreeMap<String, Account> {
    std::fs::read(dirs.config.join("mailboxes.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Saves an account once signing in has worked. `values` are the fields of the "mailbox" service.
pub fn add(dirs: &Dirs, name: &str, values: &[String]) -> Result<()> {
    crate::remotes::valid_name(name)?;
    let mut all = load(dirs);
    if all.contains_key(name) {
        bail!("There's already a mailbox called {name}.");
    }
    let get = |n: usize| values.get(n).map_or("", |v| v.trim());
    let port = if get(1).is_empty() { 993 } else { get(1).parse().context("The port isn't a number")? };
    let mut a = Account { server: get(0).into(), port, user: get(2).into(), tls: true };
    ensure!(!a.server.is_empty() && !a.user.is_empty(), "Fill in the server and the user name.");
    a.tls = !(local(&a.server) && port != 993);
    let password = values.get(3).map_or("", String::as_str);
    connect(&a, password)?.logout().ok();
    dirs.set_password(&secret(name), password)?;
    all.insert(name.to_owned(), a);
    write_private(&dirs.config.join("mailboxes.json"), &serde_json::to_vec_pretty(&all)?)
}

fn local(server: &str) -> bool {
    matches!(server, "localhost" | "127.0.0.1" | "::1")
}

trait Stream: Read + Write + Send {}
impl<T: Read + Write + Send> Stream for T {}
type Session = imap::Session<Box<dyn Stream>>;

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
    let mut client = imap::Client::new(stream);
    client.read_greeting().with_context(fail)?;
    client.login(&a.user, password).map_err(|(e, _)| e).context("Signing in to the mailbox didn't work")
}

/// A folder has the number 0, which no message has.
struct Message {
    folder: String,
    uid: u32,
    entry: Entry,
}

pub struct Mail {
    /// The connection, and the folder that's open in it.
    session: Mutex<(Session, String)>,
    found: Mutex<BTreeMap<String, Message>>,
}

impl Mail {
    pub fn open(dirs: &Dirs, path: &str) -> Result<Mail> {
        let name = path.trim().strip_prefix(PREFIX).unwrap_or_default().trim_matches('/');
        let all = load(dirs);
        let a = all.get(name).with_context(|| format!("There's no mailbox called \"{name}\". Add it under Remotes."))?;
        let password = dirs.password(&secret(name)).context("The mailbox's password isn't saved. Add the mailbox again.")?;
        Ok(Mail { session: Mutex::new((connect(a, &password)?, String::new())), found: Mutex::default() })
    }

    pub fn scan(&self, filter: &Filter, meter: &Meter, out: &mut Scan) -> Result<()> {
        let mut guard = self.session.lock().unwrap();
        let (s, open) = &mut *guard;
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
        let (s, open) = &mut *guard;
        if *open != folder {
            s.examine(&folder)?;
            *open = folder;
        }
        let got = s.uid_fetch(uid.to_string(), "(UID BODY.PEEK[])")?;
        let body = got.iter().find(|m| m.uid == Some(uid)).and_then(|m| m.body()).context("is no longer in the mailbox")?;
        let mut f = std::fs::File::create(to)?;
        f.write_all(body)?;
        f.set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_nanos(mtime.max(0) as u64))?;
        Ok(())
    }
}

impl Drop for Mail {
    fn drop(&mut self) {
        if let Ok(s) = self.session.get_mut() {
            let _ = s.0.logout();
        }
    }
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
