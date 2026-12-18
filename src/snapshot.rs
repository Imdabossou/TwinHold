//! Copies from a btrfs snapshot, so files that are in use are copied as they were at one moment.

use crate::model::mounts;
use anyhow::{Context, Result, bail};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use twinhold_link::files::TMP_PREFIX;

const BTRFS: i64 = 0x9123_683E;
/// The inode number of the top of every btrfs subvolume.
const TOP: u64 = 256;
/// The inode number of the empty folder a snapshot has in place of a subvolume inside it.
pub const HOLE: u64 = 2;

/// Deleted again when dropped.
pub struct Snapshot {
    path: PathBuf,
    sudo: bool,
}

impl Snapshot {
    /// Takes a snapshot, and gives the place in it that matches `source`.
    pub fn take(source: &Path) -> Result<(Snapshot, PathBuf)> {
        let source = source.canonicalize().with_context(|| source.display().to_string())?;
        if rustix::fs::statfs(&source)?.f_type as i64 != BTRFS {
            bail!("Copying from a snapshot needs a source on a btrfs drive. Turn it off for this profile.");
        }
        let table = mounts();
        if let Some(m) = table.iter().find(|(m, _)| *m != source && m.starts_with(&source)) {
            bail!("{} is a separate drive, which a snapshot leaves out. Give it its own profile.", m.0.display());
        }
        let top = source.ancestors().find(|a| std::fs::metadata(a).is_ok_and(|m| m.ino() == TOP)).context("The btrfs subvolume wasn't found")?;
        let options = table.iter().filter(|(m, _)| top.starts_with(m)).max_by_key(|(m, _)| m.as_os_str().len()).map_or("", |(_, o)| o);
        // Without one of these a snapshot could be made, but not deleted again.
        let sudo = !rustix::process::geteuid().is_root() && !options.split(',').any(|o| o == "user_subvol_rm_allowed");
        let prefix = format!("{TMP_PREFIX}snap-");
        for e in std::fs::read_dir(top)?.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let owner = name.strip_prefix(&prefix).and_then(|r| r.split('-').next());
            if owner.is_some_and(|pid| !Path::new("/proc").join(pid).exists()) {
                drop(Snapshot { path: e.path(), sudo });
            }
        }
        static N: AtomicU32 = AtomicU32::new(0);
        let path = top.join(format!("{prefix}{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        btrfs(sudo, &["subvolume", "snapshot", "-r"], &[top, &path])
            .context("The snapshot couldn't be made. The user guide explains how to allow it")?;
        let inside = path.join(source.strip_prefix(top)?);
        Ok((Snapshot { path, sudo }, inside))
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        if let Err(e) = btrfs(self.sudo, &["subvolume", "delete"], &[&self.path]) {
            eprintln!("The snapshot {} couldn't be deleted: {e:#}", self.path.display());
        }
    }
}

fn btrfs(sudo: bool, args: &[&str], paths: &[&Path]) -> Result<()> {
    let mut c = Command::new(if sudo { "sudo" } else { "btrfs" });
    if sudo {
        c.args(["-n", "btrfs"]);
    }
    let out = c.args(args).args(paths).stdin(std::process::Stdio::null()).output().context("btrfs couldn't be started")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}
