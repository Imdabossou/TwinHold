//! Which files a profile leaves alone.

use crate::model::Profile;
use anyhow::{Context, Result};
use ignore::gitignore::{Gitignore, GitignoreBuilder};

/// TwinHold's own folder on each side, holding old versions.
pub const OWN_DIR: &str = ".twinhold";
pub const TMP_PREFIX: &str = ".twinhold-tmp-";

pub struct Filter {
    rules: Gitignore,
    pub max_size: u64,
}

impl Filter {
    pub fn new(p: &Profile) -> Result<Filter> {
        let mut b = GitignoreBuilder::new("");
        for line in p.exclude.lines() {
            b.add_line(None, line).with_context(|| format!("\"{line}\" isn't a valid pattern"))?;
        }
        Ok(Filter { rules: b.build()?, max_size: p.max_size_mb.saturating_mul(1_000_000) })
    }

    /// For a walk that skips excluded folders entirely.
    pub fn excluded(&self, path: &str, dir: bool) -> bool {
        let name = path.rsplit('/').next().unwrap_or(path);
        name == OWN_DIR || name.starts_with(TMP_PREFIX) || is_rclone_partial(name) || self.rules.matched(path, dir).is_ignore()
    }

    /// For a single path, such as one the watcher reports.
    pub fn ignores(&self, path: &str) -> bool {
        self.excluded_deep(path, false)
    }

    /// For a flat listing, where an excluded parent may not have been seen.
    pub fn excluded_deep(&self, path: &str, dir: bool) -> bool {
        self.excluded(path, dir) || path.match_indices('/').any(|(i, _)| self.excluded(&path[..i], true))
    }
}

/// Left behind when rclone is killed in the middle of a copy: `name.1a2b3c4d.partial`.
fn is_rclone_partial(name: &str) -> bool {
    name.strip_suffix(".partial")
        .and_then(|n| n.rsplit_once('.'))
        .is_some_and(|(_, hex)| hex.len() == 8 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_gitignore_rules() {
        let f = Filter::new(&Profile { exclude: "*.tmp\n/build/\ncache/\n!keep.tmp".into(), ..Default::default() }).unwrap();
        assert!(f.excluded("a/b.tmp", false));
        assert!(!f.excluded("a/keep.tmp", false));
        assert!(f.excluded("build", true));
        assert!(!f.excluded("a/build", true));
        assert!(f.excluded_deep("x/cache/deep/file", false));
        assert!(f.excluded("sub/.twinhold", true));
        assert!(f.excluded("a.txt.0badcafe.partial", false));
        assert!(!f.excluded("my.partial", false));
    }
}
