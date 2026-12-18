//! Writes and checks the zip files of archive profiles.

use crate::plan::Item;
use crate::store::{Entry, Kind, Meter};
use anyhow::{Context, Result, bail};
use chrono::{Datelike, TimeZone, Timelike};
use std::fs::File;
use std::io::{BufReader, BufWriter, ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use zip::write::SimpleFileOptions;
use zip::{AesMode, CompressionMethod, ZipArchive, ZipWriter};

/// Puts `items` into a new zip file. Gives how many are in it, and a message for each file with a problem.
pub fn write(source: &Path, items: &[&Item], out: &Path, password: Option<&str>, meter: &Meter, done: &AtomicUsize) -> Result<(usize, Vec<String>)> {
    let file = File::options().write(true).create_new(true).mode(0o600).open(out).context("The archive can't be created")?;
    let mut zip = ZipWriter::new(BufWriter::with_capacity(1 << 20, file));
    let (mut inside, mut problems) = (0, vec![]);
    for i in items {
        meter.check()?;
        let Some(e) = &i.left else { continue };
        let mut o = SimpleFileOptions::default().unix_permissions(if e.mode == 0 { 0o600 } else { e.mode & 0o777 });
        if let Some(t) = date(e.mtime) {
            o = o.last_modified_time(t);
        }
        let encrypted = |o| match password {
            Some(p) => zip::write::FileOptions::with_aes_encryption(o, AesMode::Aes256, p),
            None => o,
        };
        match &e.kind {
            Kind::Dir => zip.add_directory(&i.path, o)?,
            Kind::Link(to) => zip.add_symlink(&i.path, to, encrypted(o))?,
            Kind::File => {
                let nofollow = rustix::fs::OFlags::NOFOLLOW.bits() as i32;
                let input = match File::options().read(true).custom_flags(nofollow).open(source.join(&i.path)) {
                    Ok(f) => f,
                    Err(err) => {
                        problems.push(format!("{}: can't be opened ({err})", i.path));
                        continue;
                    }
                };
                zip.start_file(&i.path, encrypted(o.compression_method(CompressionMethod::Deflated).large_file(e.size >= 0xF000_0000)))?;
                match add(&mut zip, input, e, meter)? {
                    Added::Whole => {}
                    Added::Changed => problems.push(format!("{}: changed while it was being archived, so this copy may be incomplete", i.path)),
                    Added::Unread(err) => {
                        problems.push(format!("{}: can't be read ({err})", i.path));
                        continue;
                    }
                }
            }
        }
        inside += 1;
        done.fetch_add(1, Ordering::Relaxed);
    }
    let mut w = zip.finish()?;
    w.flush()?;
    w.get_ref().sync_all()?;
    Ok((inside, problems))
}

enum Added {
    Whole,
    Changed,
    Unread(std::io::Error),
}

/// Copies one file in. Trouble reading it is returned, trouble writing the archive is an error.
fn add(zip: &mut ZipWriter<BufWriter<File>>, mut input: File, e: &Entry, meter: &Meter) -> Result<Added> {
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0;
    loop {
        match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                zip.write_all(&buf[..n]).context("The archive can't be written")?;
                total += n as u64;
                meter.copied(n as u64)?;
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => {
                zip.abort_file()?;
                return Ok(Added::Unread(err));
            }
        }
    }
    let m = input.metadata()?;
    let mtime = m.mtime().saturating_mul(1_000_000_000).saturating_add(m.mtime_nsec());
    Ok(if total == e.size && mtime == e.mtime { Added::Whole } else { Added::Changed })
}

/// Reads the whole archive back. The zip format has a checksum for every file.
pub fn check(path: &Path, files: usize, password: Option<&str>, meter: &Meter) -> Result<()> {
    let mut zip = ZipArchive::new(BufReader::new(File::open(path)?))?;
    if zip.len() != files {
        bail!("The archive holds {} items instead of {files}.", zip.len());
    }
    let mut buf = vec![0u8; 1 << 20];
    for n in 0..zip.len() {
        let mut f = match password {
            Some(p) if zip.by_index_raw(n)?.encrypted() => zip.by_index_decrypt(n, p.as_bytes())?,
            _ => zip.by_index(n)?,
        };
        loop {
            meter.check()?;
            if f.read(&mut buf).context("The archive can't be read back")? == 0 {
                break;
            }
        }
    }
    Ok(())
}

/// Zip files hold local time, from 1980 on.
fn date(ns: i64) -> Option<zip::DateTime> {
    let t = chrono::Local.timestamp_nanos(ns);
    let part = |n: u32| n as u8;
    zip::DateTime::from_date_and_time(
        u16::try_from(t.year()).ok()?,
        part(t.month()),
        part(t.day()),
        part(t.hour()),
        part(t.minute()),
        part(t.second().min(59)),
    )
    .ok()
}
