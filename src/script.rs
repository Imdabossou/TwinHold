//! Optional per-profile scripts (Rhai) that decide what happens to each file. They only see the
//! plan: they can't open files or start programs.

use crate::plan::{Action, Item, Side};
use anyhow::{Context, Result, anyhow, bail};
use rhai::{AST, Dynamic, Engine, Map, Scope};
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

fn compile(source: &str) -> Result<(Engine, AST)> {
    let mut e = Engine::new();
    e.set_max_operations(5_000_000).set_max_string_size(1_000_000).set_max_array_size(100_000).set_max_map_size(100_000);
    let ast = e.compile(source).map_err(|e| anyhow!("The script has a mistake: {e}"))?;
    Ok((e, ast))
}

pub fn validate(source: &str) -> Result<()> {
    if source.trim().is_empty() {
        return Ok(());
    }
    let (_, ast) = compile(source)?;
    if !ast.iter_functions().any(|f| f.name == "decide" && f.params.len() == 1) {
        bail!("The script needs a function called decide(file).");
    }
    Ok(())
}

/// Lets the script change the plan. Returns what it printed.
pub fn apply(source: &str, items: &mut [Item]) -> Result<Vec<String>> {
    if source.trim().is_empty() {
        return Ok(vec![]);
    }
    validate(source)?;
    let (mut engine, ast) = compile(source)?;
    let printed = Rc::new(RefCell::new(vec![]));
    let to = printed.clone();
    engine.on_print(move |s| {
        if to.borrow().len() < 1000 {
            to.borrow_mut().push(format!("Script: {s}"));
        }
    });
    let mut kept: HashSet<String> = HashSet::new();
    for i in items.iter_mut().filter(|i| !i.is_dir() && !i.clash()) {
        let answer: Dynamic = engine
            .call_fn(&mut Scope::new(), &ast, "decide", (describe(i),))
            .map_err(|e| anyhow!("{e}"))
            .with_context(|| format!("The script failed on {}", i.path))?;
        let answer =
            if answer.is_unit() { String::new() } else { answer.into_string().map_err(|t| anyhow!("decide() must return text, not {t}"))? };
        let action = match answer.as_str() {
            "" => continue,
            "skip" => Action::Skip,
            "right" if i.left.is_some() => Action::Copy(Side::Right),
            "left" if i.right.is_some() => Action::Copy(Side::Left),
            "both" if i.left.is_some() && i.right.is_some() => Action::KeepBoth,
            "right" | "left" | "both" => bail!("The script chose \"{answer}\" for {}, but there's no file to copy that way.", i.path),
            other => bail!("The script returned \"{other}\" for {}. Use \"skip\", \"left\", \"right\", \"both\" or nothing.", i.path),
        };
        for old in [Some(&i.path), i.from.as_ref()].into_iter().flatten() {
            kept.extend(old.match_indices('/').map(|(n, _)| old[..n].to_owned()));
        }
        (i.action, i.planned, i.why) = (action, action, "Decided by the script");
    }
    // A folder can't be deleted while something in it stays.
    for i in items.iter_mut().filter(|i| i.is_dir() && matches!(i.action, Action::Delete(_)) && kept.contains(&i.path)) {
        (i.action, i.planned, i.why) = (Action::Skip, Action::Skip, "Holds files the script kept");
    }
    Ok(printed.take())
}

fn describe(i: &Item) -> Map {
    let mut m = Map::new();
    let name = i.path.rsplit('/').next().unwrap_or_default();
    let action = match i.action {
        Action::Copy(Side::Right) => "right",
        Action::Copy(Side::Left) => "left",
        Action::Delete(Side::Right) => "delete right",
        Action::Delete(Side::Left) => "delete left",
        Action::Move(_) => "move",
        Action::KeepBoth => "both",
        Action::Conflict => "conflict",
        Action::Skip => "skip",
    };
    for (k, v) in [("path", i.path.as_str()), ("name", name), ("action", action), ("why", i.why)] {
        m.insert(k.into(), v.to_owned().into());
    }
    for (k, e) in [("left", &i.left), ("right", &i.right)] {
        let side = e.as_ref().map_or(Dynamic::UNIT, |e| {
            let size = i64::try_from(e.size).unwrap_or(i64::MAX);
            Map::from([("size".into(), size.into()), ("time".into(), (e.mtime / 1_000_000_000).into())]).into()
        });
        m.insert(k.into(), side);
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Entry, Kind};

    fn item(path: &str, dir: bool, action: Action) -> Item {
        let e = Entry { kind: if dir { Kind::Dir } else { Kind::File }, size: 2_000_000, mtime: 0, mode: 0 };
        Item { path: path.into(), left: None, right: Some(e), action, planned: action, why: "", from: None }
    }

    #[test]
    fn scripts_decide_and_folders_follow() {
        let gone = Action::Delete(Side::Right);
        let mut v = vec![item("d", true, gone), item("d/a.iso", false, gone), item("d/b", false, gone)];
        let out = apply(r#"fn decide(f) { if f.name.ends_with(".iso") && f.right.size > 1000000 { print(f.path); "skip" } }"#, &mut v).unwrap();
        assert_eq!(v.iter().map(|i| i.action).collect::<Vec<_>>(), [Action::Skip, Action::Skip, gone]);
        assert_eq!(out, ["Script: d/a.iso"]);
    }

    #[test]
    fn bad_scripts_stop_the_run() {
        let mut v = vec![item("a", false, Action::Delete(Side::Right))];
        for bad in [
            "fn decide(f) {",
            "fn other(f) {}",
            "fn decide(f) { loop {} }",
            "fn decide(f) { \"right\" }",
            "fn decide(f) { \"erase\" }",
            "fn decide(f) { 5 }",
        ] {
            assert!(apply(bad, &mut v).is_err(), "{bad}");
        }
        assert_eq!(v[0].action, Action::Delete(Side::Right));
    }
}
