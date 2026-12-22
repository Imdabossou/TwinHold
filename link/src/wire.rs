//! The messages between TwinHold and a device. Each is a length and then JSON or plain file data,
//! inside TLS.

use crate::files::{Entry, Kind};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

pub const VERSION: u32 = 1;
pub const PORT: u16 = 21470;
/// Sent to everyone on the network to find devices. Padded, so the answer is never longer than the
/// question and can't be used to flood somebody else.
pub const ASK: &[u8; 512] = &{
    let mut b = [0; 512];
    let text = b"twinhold-link?";
    let mut i = 0;
    while i < text.len() {
        b[i] = text[i];
        i += 1;
    }
    b
};

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Found {
    pub name: String,
    pub port: u16,
    pub print: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Share {
    pub name: String,
    #[serde(default)]
    pub read_only: bool,
}

/// Folders, files or both, with the kind, size, date and permissions.
pub type Listed = (String, Plain);

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub struct Plain(bool, u64, i64, u32);

impl From<&Entry> for Plain {
    fn from(e: &Entry) -> Plain {
        Plain(e.is_dir(), e.size, e.mtime, e.mode)
    }
}

impl From<Plain> for Entry {
    fn from(p: Plain) -> Entry {
        Entry { kind: if p.0 { Kind::Dir } else { Kind::File }, size: p.1, mtime: p.2, mode: p.3 }
    }
}

/// `root` is a shared folder's name and the folders below it, such as `Documents/work`. Every other
/// path is inside that.
#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum Ask {
    Hello {
        version: u32,
        key: String,
    },
    Pair {
        version: u32,
        name: String,
        nonce: String,
        proof: String,
    },
    Scan {
        root: String,
        exclude: String,
    },
    Top {
        root: String,
    },
    Stat {
        root: String,
        path: String,
    },
    CreateRoot {
        root: String,
    },
    Mkdir {
        root: String,
        path: String,
        private: bool,
    },
    SetMode {
        root: String,
        path: String,
        mode: u32,
    },
    RemoveFile {
        root: String,
        path: String,
    },
    RemoveDir {
        root: String,
        path: String,
    },
    Rename {
        root: String,
        from: String,
        to: String,
        replace: bool,
    },
    Hash {
        root: String,
        path: String,
    },
    Space {
        root: String,
    },
    /// Makes sure everything written so far is really on the drive.
    Flush {
        root: String,
    },
    /// Sends a file. With `block`, the checksums of the old file's blocks follow, and blocks that
    /// are the same aren't sent.
    Get {
        root: String,
        path: String,
        size: u64,
        mtime: i64,
        block: Option<u32>,
    },
    /// Receives a file. With `old`, the checksums of that file's blocks are sent first.
    Put {
        root: String,
        path: String,
        old: Option<(String, u32)>,
        mtime: i64,
        mode: u32,
        verify: bool,
    },
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "is", rename_all = "snake_case")]
pub enum Reply {
    /// Still working. Sent often, so a slow drive isn't mistaken for a lost connection.
    Busy,
    Done,
    /// `last` means the device hangs up after this.
    Error {
        text: String,
        last: bool,
    },
    Welcome {
        name: String,
        system: String,
        version: String,
        shares: Vec<Share>,
    },
    Paired {
        proof: String,
        key: String,
    },
    Entry {
        entry: Option<Plain>,
    },
    Empty {
        yes: bool,
    },
    Names {
        names: Option<Vec<String>>,
    },
    Found {
        entries: Vec<Listed>,
    },
    /// More of what's in `Scanned`, when that would be too much for one message.
    Blocked {
        paths: Vec<String>,
    },
    Scanned {
        blocked: Vec<String>,
        warnings: Vec<String>,
        stale: Vec<String>,
        missing: bool,
    },
    Sum {
        hash: String,
    },
    Space {
        free: Option<u64>,
    },
}

/// A piece of a file.
#[derive(Debug, PartialEq)]
pub enum Piece {
    Data,
    /// The same as this block of the old file.
    Same,
    End,
    /// The sender couldn't go on. A reply with the reason follows.
    Broken,
}

const SAME: u32 = u32::MAX;
const BROKEN: u32 = u32::MAX - 1;
const LARGEST: usize = 16 << 20;

/// A connection that gives up when the other side stays silent.
pub struct Tcp {
    inner: TcpStream,
    pub patience: Duration,
    /// Nothing may take longer than this, however slowly it trickles in.
    pub until: Option<Instant>,
}

impl Tcp {
    pub fn new(inner: TcpStream, patience: Duration) -> Result<Tcp> {
        inner.set_nodelay(true)?;
        inner.set_write_timeout(Some(Duration::from_secs(120)))?;
        Ok(Tcp { inner, patience, until: None })
    }
}

impl Read for Tcp {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self.until.map_or(self.patience, |u| u.saturating_duration_since(Instant::now()).min(self.patience));
        if left.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        self.inner.set_read_timeout(Some(left))?;
        self.inner.read(buf)
    }
}

impl Write for Tcp {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

pub struct Conn<S>(pub S);

const BROKE: &str = "The connection broke off";

impl<S: Read + Write> Conn<S> {
    pub fn send(&mut self, msg: &impl Serialize) -> Result<()> {
        let mut b = vec![0; 4];
        serde_json::to_writer(&mut b, msg)?;
        let n = b.len() - 4;
        ensure!(n <= LARGEST, "That's too much for one message");
        b[..4].copy_from_slice(&(n as u32).to_le_bytes());
        self.0.write_all(&b).and_then(|()| self.0.flush()).context(BROKE)
    }

    fn number(&mut self) -> Result<u32> {
        let mut b = [0; 4];
        self.0.read_exact(&mut b).context(BROKE)?;
        Ok(u32::from_le_bytes(b))
    }

    pub fn recv<T: DeserializeOwned>(&mut self, limit: usize) -> Result<T> {
        let n = self.number()? as usize;
        ensure!(n <= limit.min(LARGEST), "The other side isn't a TwinHold of this kind");
        let mut b = vec![];
        (&mut self.0).take(n as u64).read_to_end(&mut b).context(BROKE)?;
        ensure!(b.len() == n, BROKE);
        serde_json::from_slice(&b).context("The other side sent something this version doesn't know. Update TwinHold on both")
    }

    pub fn reply(&mut self, check: &mut dyn FnMut() -> Result<()>) -> Result<Reply> {
        loop {
            match self.recv(LARGEST)? {
                Reply::Busy => check()?,
                Reply::Error { text, last: false } => return Err(Told(text).into()),
                Reply::Error { text, last: true } => bail!(text),
                r => return Ok(r),
            }
        }
    }

    pub fn data(&mut self, b: &[u8]) -> Result<()> {
        self.0.write_all(&(b.len() as u32).to_le_bytes()).and_then(|()| self.0.write_all(b)).context(BROKE)
    }

    pub fn same(&mut self) -> Result<()> {
        self.0.write_all(&SAME.to_le_bytes()).context(BROKE)
    }

    pub fn end(&mut self) -> Result<()> {
        self.0.write_all(&0u32.to_le_bytes()).and_then(|()| self.0.flush()).context(BROKE)
    }

    pub fn broken(&mut self) -> Result<()> {
        self.0.write_all(&BROKEN.to_le_bytes()).context(BROKE)
    }

    /// Reads the next piece into `buf`.
    pub fn piece(&mut self, buf: &mut Vec<u8>) -> Result<Piece> {
        let n = match self.number()? {
            0 => return Ok(Piece::End),
            SAME => return Ok(Piece::Same),
            BROKEN => return Ok(Piece::Broken),
            n => n as usize,
        };
        ensure!(n <= LARGEST, "The other side sent too much at once");
        buf.resize(n, 0);
        self.0.read_exact(buf).context(BROKE)?;
        Ok(Piece::Data)
    }
}

/// An answer the other side gave on purpose, after which the connection still works.
#[derive(Debug)]
pub struct Told(pub String);

impl std::fmt::Display for Told {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Told {}

/// Files are sent and compared in pieces of this size.
pub const PIECE: usize = 128 << 10;
/// Smaller files aren't worth comparing piece by piece.
pub const DELTA_FROM: u64 = 4 << 20;
const SUM: usize = 16;

/// Bigger blocks for bigger files, so the list of checksums stays small.
pub fn block_size(size: u64) -> u32 {
    let mut b = PIECE as u64;
    while size / b > 1 << 18 && b < 4 << 20 {
        b *= 2;
    }
    b as u32
}

pub fn valid_block(b: u32) -> Result<usize> {
    ensure!((PIECE..=4 << 20).contains(&(b as usize)), "That block size isn't supported");
    Ok(b as usize)
}

pub fn block_sum(b: &[u8]) -> [u8; SUM] {
    blake3::hash(b).as_bytes()[..SUM].try_into().expect("a hash is longer")
}

pub fn block_sums(f: &mut impl Read, block: usize, check: &dyn Fn() -> Result<()>) -> Result<Vec<u8>> {
    let mut buf = vec![0; block];
    let mut all = vec![];
    loop {
        check()?;
        match crate::files::read_full(f, &mut buf)? {
            0 => return Ok(all),
            n => all.extend(block_sum(&buf[..n])),
        }
    }
}

/// Whether the old file's block number `n` was the same as `b`.
pub fn is_same(sums: &[u8], n: usize, b: &[u8]) -> bool {
    sums.get(n * SUM..(n + 1) * SUM).is_some_and(|s| s == block_sum(b))
}

/// Receives a list of checksums.
pub fn read_sums<S: Read + Write>(c: &mut Conn<S>) -> Result<Vec<u8>> {
    let (mut all, mut buf) = (vec![], vec![]);
    while c.piece(&mut buf)? == Piece::Data {
        all.extend_from_slice(&buf);
        ensure!(all.len() <= 64 << 20, "The other side sent too much at once");
    }
    Ok(all)
}

pub fn send_sums<S: Read + Write>(c: &mut Conn<S>, sums: &[u8]) -> Result<()> {
    sums.chunks(1 << 20).try_for_each(|s| c.data(s))?;
    c.end()
}

/// Splits a path that came over the network, refusing anything that could lead somewhere else.
pub fn parts(path: &str) -> Result<Vec<&str>> {
    let mut all = vec![];
    for p in path.split('/') {
        if p.is_empty() || p == "." || p == ".." || p.contains('\0') {
            bail!("\"{path}\" isn't a path inside the folder");
        }
        all.push(p);
    }
    Ok(all)
}

/// Windows can't hold every name, and quietly changes some of them.
pub fn windows_name(name: &str) -> Result<()> {
    let stem = name.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    let numbered = |p: &str| stem.strip_prefix(p).is_some_and(|n| matches!(n, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"));
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") || numbered("COM") || numbered("LPT");
    let odd = name.chars().any(|c| c.is_control() || r#"<>:"\|?*"#.contains(c)) || name.ends_with(['.', ' ']);
    ensure!(!device && !odd, "Windows doesn't allow the name \"{name}\"");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_cannot_lead_outside() {
        assert_eq!(parts("a/b c/d").unwrap(), ["a", "b c", "d"]);
        for bad in ["", "/etc", "a/../b", "..", "a//b", "a/", "./a", "a\0b"] {
            assert!(parts(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn windows_names() {
        for ok in ["a.txt", ".hidden", "console", "com10", "a b", "ä", "nullable.txt"] {
            assert!(windows_name(ok).is_ok(), "{ok}");
        }
        for bad in ["a:b", "CON", "nul.txt", "com1.log", "a\\b", "end.", "end ", "what?", "a\nb"] {
            assert!(windows_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn blocks_grow_with_the_file() {
        assert_eq!(block_size(5 << 20), 128 << 10);
        assert!(block_size(1 << 40) == 4 << 20 && block_size(1 << 50) == 4 << 20);
        valid_block(block_size(u64::MAX)).unwrap();
        assert!(valid_block(0).is_err() && valid_block(u32::MAX).is_err());
    }
}
