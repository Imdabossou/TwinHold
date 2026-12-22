//! Lines up two versions of a text file for showing side by side.

use crate::store::{self, Entry, Kind, Meter, Store};
use anyhow::{Result, bail};
use similar::{DiffOp, TextDiff};
use std::path::Path;

const LIMIT: u64 = 2_000_000;

pub struct Row {
    /// Line number and text, where that side has a line.
    pub left: Option<(usize, String)>,
    pub right: Option<(usize, String)>,
    pub same: bool,
}

pub fn files(path: &str, sides: [(&Store, Option<&Entry>); 2]) -> Result<Vec<Row>> {
    let mut text = [String::new(), String::new()];
    for (out, (store, entry)) in text.iter_mut().zip(sides) {
        if let Some(e) = entry {
            *out = read(store, path, e)?;
        }
    }
    Ok(rows(&text[0], &text[1]))
}

fn read(store: &Store, path: &str, e: &Entry) -> Result<String> {
    if e.kind != Kind::File || e.size > LIMIT {
        bail!("Only text files up to 2 MB can be compared.");
    }
    let bytes = match store {
        Store::Local(root) => std::fs::read(root.join(path))?,
        remote => {
            let dir = Temp::new()?;
            store::copy((remote, path), (&Store::Local(dir.0.clone()), "file"), e, store::How::default(), &Meter::default(), false, &mut || Ok(()))?;
            std::fs::read(dir.0.join("file"))?
        }
    };
    match String::from_utf8(bytes) {
        Ok(s) if !s.contains('\0') => Ok(s),
        _ => bail!("This isn't a text file, so it can't be compared line by line."),
    }
}

/// A private folder for one downloaded file.
pub struct Temp(pub std::path::PathBuf);

impl Temp {
    pub fn new() -> Result<Temp> {
        Temp::inside(std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, Into::into))
    }

    /// For a file that may not fit in memory.
    pub fn on_disk(size: u64) -> Result<Temp> {
        tidy(Path::new("/var/tmp"));
        let t = Temp::inside("/var/tmp".into())?;
        if twinhold_link::files::free_space(&t.0).is_some_and(|free| free < size) {
            bail!("can't be passed on, because there isn't enough space for it in /var/tmp");
        }
        Ok(t)
    }

    fn inside(base: std::path::PathBuf) -> Result<Temp> {
        use std::os::unix::fs::DirBuilderExt;
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = base.join(format!("{TEMP}{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Temp(dir))
    }
}

const TEMP: &str = "twinhold-compare-";

/// Removes copies left behind by runs that were killed.
fn tidy(base: &Path) {
    for e in std::fs::read_dir(base).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(pid) = name.strip_prefix(TEMP).and_then(|r| r.split('-').next()) else { continue };
        let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|a| a.as_secs() > 86_400));
        if old && !Path::new("/proc").join(pid).exists() {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        // Only ever holds copies, which may be unfinished ones with other names.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn rows(a: &str, b: &str) -> Vec<Row> {
    let (la, lb): (Vec<&str>, Vec<&str>) = (a.lines().collect(), b.lines().collect());
    let line = |l: &[&str], n: usize, end: usize| (n < end).then(|| (n + 1, l[n].replace('\t', "    ")));
    let mut out = vec![];
    for op in TextDiff::configure().timeout(std::time::Duration::from_secs(5)).diff_slices(&la, &lb).ops() {
        let (x, y) = (op.old_range(), op.new_range());
        for n in 0..x.len().max(y.len()) {
            out.push(Row { left: line(&la, x.start + n, x.end), right: line(&lb, y.start + n, y.end), same: matches!(op, DiffOp::Equal { .. }) });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_up_changes() {
        let r = rows("a\nb\nc\nd", "a\nx\ny\nc");
        let got: Vec<_> = r.iter().map(|r| (r.left.as_ref().map(|l| l.1.as_str()), r.right.as_ref().map(|l| l.1.as_str()), r.same)).collect();
        assert_eq!(
            got,
            [
                (Some("a"), Some("a"), true),
                (Some("b"), Some("x"), false),
                (None, Some("y"), false),
                (Some("c"), Some("c"), true),
                (Some("d"), None, false)
            ]
        );
        assert_eq!(rows("", "n").len(), 1);
    }
}
