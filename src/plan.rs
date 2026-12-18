//! Decides what a run would do. Pure logic: nothing here touches a file.

use crate::filter::Filter;
use crate::model::{Conflict, Mode, Profile};
use crate::store::{Entry, Kind, Scan, same_time};
use std::collections::{BTreeMap, BTreeSet, HashSet};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Side {
    Left,
    Right,
}

impl Side {
    pub fn other(self) -> Side {
        match self {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    /// Copy to this side, replacing what's there.
    Copy(Side),
    Delete(Side),
    /// The file is already on this side under another name, in `Item::from`.
    Move(Side),
    KeepBoth,
    /// Needs the user's decision. Nothing happens until then.
    Conflict,
    Skip,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub path: String,
    pub left: Option<Entry>,
    pub right: Option<Entry>,
    pub action: Action,
    /// What the plan chose, so a changed decision can be undone.
    pub planned: Action,
    pub why: &'static str,
    pub from: Option<String>,
}

impl Item {
    pub fn on(&self, side: Side) -> Option<&Entry> {
        match side {
            Side::Left => self.left.as_ref(),
            Side::Right => self.right.as_ref(),
        }
    }
    pub fn is_dir(&self) -> bool {
        self.left.as_ref().or(self.right.as_ref()).is_some_and(Entry::is_dir)
    }
    /// Folder on one side, file on the other: no copy can fix that.
    pub fn clash(&self) -> bool {
        matches!((&self.left, &self.right), (Some(l), Some(r)) if l.is_dir() != r.is_dir())
    }
    /// Bytes this item copies.
    pub fn bytes(&self) -> u64 {
        match self.action {
            Action::Copy(to) => self.on(to.other()).map_or(0, |e| e.size),
            Action::KeepBoth => self.left.as_ref().map_or(0, |e| e.size) + self.right.as_ref().map_or(0, |e| e.size),
            _ => 0,
        }
    }
    /// The side on which an existing file would be replaced or deleted.
    pub fn loses(&self) -> Option<Side> {
        match self.action {
            Action::Copy(s) | Action::Delete(s) if !self.is_dir() && self.on(s).is_some() => Some(s),
            _ => None,
        }
    }
}

/// How both sides looked after the last sync, which is how a deletion is told from a new file.
pub type State = BTreeMap<String, (Entry, Entry)>;

pub struct Plan {
    pub items: Vec<Item>,
    /// Already the same on both sides.
    pub same: Vec<String>,
    pub notes: Vec<String>,
}

pub struct Input<'a> {
    pub profile: &'a Profile,
    pub left: &'a Scan,
    pub right: &'a Scan,
    pub state: &'a State,
    /// Results of comparing contents, where that was done.
    pub content: &'a BTreeMap<String, bool>,
    /// Copy everything from right to left instead.
    pub restore: bool,
}

pub fn same_meta(a: &Entry, b: &Entry, no_mtime: bool) -> bool {
    match (&a.kind, &b.kind) {
        (Kind::File, Kind::File) => a.size == b.size && (no_mtime || same_time(a.mtime, b.mtime)),
        (a, b) => a == b,
    }
}

/// Finds files that were only moved or renamed: one that has gone from a side, and an identical
/// one about to be copied there. `identical` compares contents: (side, old path, new path).
pub fn find_moves(items: &mut Vec<Item>, identical: &dyn Fn(Side, &str, &str) -> bool) {
    type Key = (u64, i64);
    for side in [Side::Left, Side::Right] {
        let key = |e: &Entry| (e.kind == Kind::File && e.size > 0).then_some((e.size, e.mtime / 1_000_000_000));
        // More than one candidate either way is ambiguous, so those are copied as usual.
        let index = |f: &dyn Fn(&Item) -> Option<Key>| {
            let mut map: BTreeMap<Key, Option<usize>> = BTreeMap::new();
            for (n, i) in items.iter().enumerate() {
                if let Some(k) = f(i) {
                    map.entry(k).and_modify(|v| *v = None).or_insert(Some(n));
                }
            }
            map
        };
        let gone = index(&|i| if i.action == Action::Delete(side) { key(i.on(side)?) } else { None });
        let new = index(&|i| if i.action == Action::Copy(side) && i.on(side).is_none() { key(i.on(side.other())?) } else { None });
        let mut drop = HashSet::new();
        for (k, new) in new {
            let (Some(new), Some(Some(old))) = (new, gone.get(&k)) else { continue };
            let (from, to) = (items[*old].path.clone(), items[new].path.clone());
            if identical(side, &from, &to) {
                let i = &mut items[new];
                (i.action, i.planned, i.why, i.from) = (Action::Move(side), Action::Move(side), "Moved or renamed", Some(from));
                drop.insert(*old);
            }
        }
        let mut n = 0;
        items.retain(|_| {
            n += 1;
            !drop.contains(&(n - 1))
        });
    }
}

pub fn within(path: &str, set: &BTreeSet<String>) -> bool {
    !set.is_empty() && (set.contains("") || set.contains(path) || path.match_indices('/').any(|(i, _)| set.contains(&path[..i])))
}

pub fn make(inp: &Input, filter: &Filter) -> Plan {
    let no_mtime = inp.left.no_mtime || inp.right.no_mtime;
    let mut blocked: BTreeSet<String> = inp.left.blocked.union(&inp.right.blocked).cloned().collect();
    let mut plan = Plan { items: vec![], same: vec![], notes: vec![] };
    let mut too_big = 0;
    let paths: BTreeSet<&String> = inp.left.entries.keys().chain(inp.right.entries.keys()).collect();
    for path in paths {
        if within(path, &blocked) {
            continue;
        }
        let (l, r) = (inp.left.entries.get(path), inp.right.entries.get(path));
        if (inp.left.no_folders || inp.right.no_folders) && l.into_iter().chain(r).all(Entry::is_dir) {
            continue;
        }
        // Judged on both sides together, so a file that grew past the limit doesn't look deleted.
        if filter.max_size > 0 && l.into_iter().chain(r).any(|e| e.size > filter.max_size) {
            too_big += 1;
            continue;
        }
        if let (Some(a), Some(b)) = (l, r) {
            if a.is_dir() != b.is_dir() {
                blocked.insert(path.clone());
                push(&mut plan, path, l, r, Action::Conflict, "A folder on one side and a file on the other");
                continue;
            }
            if inp.content.get(path).copied().unwrap_or_else(|| same_meta(a, b, no_mtime)) {
                plan.same.push(path.clone());
                continue;
            }
        }
        let (action, why) = if inp.restore {
            one_way(l, r, Side::Left, false)
        } else {
            match inp.profile.mode {
                Mode::Backup | Mode::Archive => one_way(l, r, Side::Right, false),
                Mode::Mirror => one_way(l, r, Side::Right, true),
                Mode::Sync => two_way(l, r, inp.state.get(path), inp.profile.conflict, no_mtime),
            }
        };
        if why.is_empty() {
            continue;
        }
        push(&mut plan, path, l, r, action, why);
    }
    keep_needed_folders(&mut plan, inp, &blocked);
    if too_big > 0 {
        plan.notes.push(format!("{too_big} files over the size limit were left out"));
    }
    plan
}

fn push(plan: &mut Plan, path: &str, l: Option<&Entry>, r: Option<&Entry>, action: Action, why: &'static str) {
    plan.items.push(Item { path: path.to_owned(), left: l.cloned(), right: r.cloned(), action, planned: action, why, from: None });
}

/// An empty reason means there's nothing to do.
fn one_way(l: Option<&Entry>, r: Option<&Entry>, to: Side, delete: bool) -> (Action, &'static str) {
    let (from, dest) = if to == Side::Right { (l, r) } else { (r, l) };
    match (from, dest) {
        (Some(_), None) => (Action::Copy(to), "New"),
        (Some(a), Some(b)) if b.mtime > a.mtime && a.kind == Kind::File => (Action::Copy(to), "Different, and the copy being replaced is newer"),
        (Some(_), Some(_)) => (Action::Copy(to), "Changed"),
        (None, Some(_)) if delete => (Action::Delete(to), "Deleted from the source"),
        _ => (Action::Skip, ""),
    }
}

fn two_way(l: Option<&Entry>, r: Option<&Entry>, old: Option<&(Entry, Entry)>, policy: Conflict, no_mtime: bool) -> (Action, &'static str) {
    use Side::{Left, Right};
    let changed = |now: &Entry, then: &Entry| !same_meta(now, then, no_mtime);
    match (l, r, old) {
        (Some(_), None, None) => (Action::Copy(Right), "New on the left"),
        (None, Some(_), None) => (Action::Copy(Left), "New on the right"),
        (Some(l), None, Some((ol, _))) if changed(l, ol) => (Action::Copy(Right), "Deleted on the right, but changed on the left since"),
        (None, Some(r), Some((_, or))) if changed(r, or) => (Action::Copy(Left), "Deleted on the left, but changed on the right since"),
        (Some(_), None, Some(_)) => (Action::Delete(Left), "Deleted on the right"),
        (None, Some(_), Some(_)) => (Action::Delete(Right), "Deleted on the left"),
        (Some(l), Some(r), old) => {
            let (cl, cr) = old.map_or((true, true), |(ol, or)| (changed(l, ol), changed(r, or)));
            match (cl, cr) {
                (true, false) => (Action::Copy(Right), "Changed on the left"),
                (false, true) => (Action::Copy(Left), "Changed on the right"),
                _ => (
                    match policy {
                        Conflict::KeepBoth => Action::KeepBoth,
                        Conflict::Newer if l.mtime > r.mtime => Action::Copy(Right),
                        Conflict::Newer if r.mtime > l.mtime => Action::Copy(Left),
                        Conflict::Newer | Conflict::Skip => Action::Conflict,
                        Conflict::Left => Action::Copy(Right),
                        Conflict::Right => Action::Copy(Left),
                    },
                    if old.is_some() { "Changed on both sides" } else { "Different on each side" },
                ),
            }
        }
        (None, None, _) => (Action::Skip, ""),
    }
}

/// A folder deleted on one side may still hold files that stay, such as ones changed since. Then
/// the folder has to come back rather than go.
fn keep_needed_folders(plan: &mut Plan, inp: &Input, blocked: &BTreeSet<String>) {
    let deleted: HashSet<String> = plan.items.iter().filter(|i| matches!(i.action, Action::Delete(_))).map(|i| i.path.clone()).collect();
    if deleted.is_empty() {
        return;
    }
    let mut needed: HashSet<&str> = HashSet::new();
    for path in inp.left.entries.keys().chain(inp.right.entries.keys()).chain(blocked).filter(|p| !deleted.contains(*p)) {
        needed.extend(path.match_indices('/').map(|(i, _)| &path[..i]));
    }
    for item in &mut plan.items {
        if let Action::Delete(side) = item.action
            && item.is_dir()
            && needed.contains(item.path.as_str())
        {
            let (action, why) = if inp.profile.mode == Mode::Sync {
                (Action::Copy(side.other()), "Still holds files that are kept")
            } else {
                (Action::Skip, "Deleted from the source, but still holds files that are kept")
            };
            (item.action, item.planned, item.why) = (action, action, why);
        }
    }
}

/// Why a run looks dangerous enough to stop and ask, if it does.
pub fn alarm(items: &[Item], left: &Scan, right: &Scan, percent: u8) -> Option<String> {
    if percent == 0 {
        return None;
    }
    for (side, scan, name) in [(Side::Left, left, "left"), (Side::Right, right, "right")] {
        let total = scan.entries.values().filter(|e| !e.is_dir()).count();
        let lost = items.iter().filter(|i| i.loses() == Some(side)).count();
        // A handful of files is normal in a small folder, but emptying one never is.
        if lost > 0 && (lost >= 10 || lost == total && total > 1) && lost * 100 > total * usize::from(percent) {
            return Some(format!(
                "{lost} of the {total} files on the {name} side would be replaced or deleted, more than this profile's limit of {percent}%. \
                 This can mean a drive is missing files or something has encrypted them."
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: i64 = 1_700_000_000_000_000_123;

    fn f(size: u64, t: i64) -> Entry {
        Entry { kind: Kind::File, size, mtime: T + t * 1_000_000_000, mode: 0o644 }
    }
    fn d() -> Entry {
        Entry { kind: Kind::Dir, size: 0, mtime: 0, mode: 0o755 }
    }
    fn scan(e: &[(&str, Entry)]) -> Scan {
        Scan { entries: e.iter().map(|(p, e)| ((*p).to_owned(), e.clone())).collect(), ..Default::default() }
    }
    fn run(p: &Profile, l: &Scan, r: &Scan, state: &State) -> BTreeMap<String, Action> {
        let filter = Filter::new(p).unwrap();
        make(&Input { profile: p, left: l, right: r, state, content: &BTreeMap::new(), restore: false }, &filter)
            .items
            .into_iter()
            .map(|i| (i.path, i.action))
            .collect()
    }
    fn p(mode: Mode) -> Profile {
        Profile { mode, ..Default::default() }
    }
    fn st(e: &[(&str, Entry)]) -> State {
        e.iter().map(|(p, e)| ((*p).to_owned(), (e.clone(), e.clone()))).collect()
    }
    use Action::{Copy, Delete, KeepBoth, Move};
    use Side::*;

    #[test]
    fn backup_never_deletes_and_mirror_does() {
        let (l, r) = (scan(&[("new", f(1, 0)), ("chg", f(2, 9)), ("same", f(1, 0))]), scan(&[("chg", f(1, 0)), ("old", f(1, 0)), ("same", f(1, 0))]));
        let b = run(&p(Mode::Backup), &l, &r, &State::new());
        assert_eq!(b, [("chg".into(), Copy(Right)), ("new".into(), Copy(Right))].into());
        let m = run(&p(Mode::Mirror), &l, &r, &State::new());
        assert_eq!(m["old"], Delete(Right));
        assert_eq!(m.len(), 3);
    }

    #[test]
    fn unreadable_folder_is_never_treated_as_deleted() {
        let mut l = scan(&[("a", d())]);
        l.blocked.insert("a/secret".into());
        let r = scan(&[("a", d()), ("a/secret", d()), ("a/secret/x", f(1, 0)), ("a/y", f(1, 0))]);
        let m = run(&p(Mode::Mirror), &l, &r, &State::new());
        assert_eq!(m, [("a/y".into(), Delete(Right))].into());
    }

    #[test]
    fn sync_carries_changes_and_deletions_both_ways() {
        let old = st(&[("dl", f(1, 0)), ("dr", f(1, 0)), ("cl", f(1, 0)), ("cr", f(1, 0)), ("gone", f(1, 0))]);
        let l = scan(&[("dr", f(1, 0)), ("cl", f(2, 5)), ("cr", f(1, 0)), ("nl", f(1, 0))]);
        let r = scan(&[("dl", f(1, 0)), ("cl", f(1, 0)), ("cr", f(2, 5)), ("nr", f(1, 0))]);
        let s = run(&p(Mode::Sync), &l, &r, &old);
        let want = [("dl", Delete(Right)), ("dr", Delete(Left)), ("cl", Copy(Right)), ("cr", Copy(Left)), ("nl", Copy(Right)), ("nr", Copy(Left))];
        assert_eq!(s, want.map(|(p, a)| (p.to_owned(), a)).into());
    }

    #[test]
    fn sync_prefers_keeping_data() {
        let old = st(&[("x", f(1, 0)), ("dir", d()), ("dir/kept", f(1, 0)), ("dir/gone", f(1, 0))]);
        let l = scan(&[("x", f(3, 9)), ("dir", d()), ("dir/kept", f(5, 9)), ("dir/gone", f(1, 0))]);
        let s = run(&p(Mode::Sync), &l, &scan(&[]), &old);
        assert_eq!(s["x"], Copy(Right), "changed beats deleted");
        assert_eq!(s["dir/kept"], Copy(Right));
        assert_eq!(s["dir/gone"], Delete(Left));
        assert_eq!(s["dir"], Copy(Right), "the folder comes back for the kept file");
    }

    #[test]
    fn renames_are_moves_only_when_certain() {
        let (l, r) = (scan(&[("b", f(5, 0)), ("x1", f(9, 0)), ("x2", f(9, 0))]), scan(&[("a", f(5, 0)), ("x", f(9, 0))]));
        let prof = p(Mode::Mirror);
        let filter = Filter::new(&prof).unwrap();
        let items =
            || make(&Input { profile: &prof, left: &l, right: &r, state: &State::new(), content: &BTreeMap::new(), restore: false }, &filter).items;
        let mut v = items();
        find_moves(&mut v, &|_, _, _| true);
        let got: Vec<_> = v.iter().map(|i| (i.path.as_str(), i.action, i.from.as_deref())).collect();
        assert_eq!(got, [("b", Move(Right), Some("a")), ("x", Delete(Right), None), ("x1", Copy(Right), None), ("x2", Copy(Right), None)]);
        let mut v = items();
        find_moves(&mut v, &|_, _, _| false);
        assert_eq!(v.len(), 5);
    }

    #[test]
    fn bucket_storage_never_deletes_empty_folders() {
        let l = scan(&[("inbox", d()), ("new", d()), ("new/x", f(1, 0))]);
        let r = Scan { no_folders: true, ..Default::default() };
        assert_eq!(run(&p(Mode::Sync), &l, &r, &st(&[("inbox", d())])), [("new/x".into(), Copy(Right))].into());
    }

    #[test]
    fn conflicts_follow_the_policy() {
        let (l, r) = (scan(&[("x", f(1, 5))]), scan(&[("x", f(2, 0))]));
        for (policy, want) in [
            (Conflict::KeepBoth, KeepBoth),
            (Conflict::Newer, Copy(Right)),
            (Conflict::Left, Copy(Right)),
            (Conflict::Right, Copy(Left)),
            (Conflict::Skip, Action::Conflict),
        ] {
            let prof = Profile { conflict: policy, ..p(Mode::Sync) };
            assert_eq!(run(&prof, &l, &r, &State::new())["x"], want, "{policy:?}");
        }
    }

    #[test]
    fn file_against_folder_is_left_alone() {
        let (l, r) = (scan(&[("x", f(1, 0))]), scan(&[("x", d()), ("x/y", f(1, 0))]));
        assert_eq!(run(&p(Mode::Mirror), &l, &r, &State::new()), [("x".into(), Action::Conflict)].into());
    }

    #[test]
    fn growing_past_the_size_limit_is_not_a_deletion() {
        let prof = Profile { max_size_mb: 1, ..p(Mode::Mirror) };
        assert!(run(&prof, &scan(&[("x", f(2_000_000, 1))]), &scan(&[("x", f(10, 0))]), &State::new()).is_empty());
    }

    #[test]
    fn alarm_catches_an_emptied_source() {
        let many: Vec<(String, Entry)> = (0..20).map(|i| (format!("f{i:02}"), f(1, 0))).collect();
        let r = Scan { entries: many.into_iter().collect(), ..Default::default() };
        let (l, prof) = (scan(&[]), p(Mode::Mirror));
        let filter = Filter::new(&prof).unwrap();
        let items =
            make(&Input { profile: &prof, left: &l, right: &r, state: &State::new(), content: &BTreeMap::new(), restore: false }, &filter).items;
        assert!(alarm(&items, &l, &r, 50).is_some());
        assert!(alarm(&items, &l, &r, 0).is_none());
        assert!(alarm(&items[..5], &l, &r, 50).is_none());
    }
}
