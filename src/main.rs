mod app;
mod archive;
mod compare;
mod computers;
mod conditions;
mod devices;
mod health;
mod mail;
mod mailbox;
mod model;
mod notify;
mod plan;
mod rclone;
mod remotes;
mod run;
mod schedule;
mod script;
mod snapshot;
mod store;
mod watch;

use model::{Dirs, Profile};
use plan::{Action, Side};
use run::{Options, Progress, Report, Status};
use std::io::Write;
use std::process::ExitCode;

const HELP: &str = "\
TwinHold backs up, mirrors and synchronises folders.

Usage:
  twinhold                          open the window
  twinhold list                     list profiles
  twinhold preview <profile>        show what a run would do, changing nothing
  twinhold run <profile>            run a profile
  twinhold run --all                run every profile, one after the other
  twinhold run --group <name>       run every profile in a group
  twinhold check <profile>          look for damaged files at the destination
  twinhold pair <name> <address> <code>
                                    add a computer that runs TwinHold Link
  twinhold export [<profile>...]    print profiles, without passwords, to import elsewhere
  twinhold import <file>            add exported profiles, with their schedules turned off

Options for import:
  --keep-schedule   leave schedules and other automatic runs on
  --replace         overwrite profiles with the same id

Options for run:
  --force    go ahead even if unusually many files would be replaced or deleted

A profile can be given by name or id. Exit codes: 0 finished, 1 failed or stopped,
2 finished but some files had problems or need a decision.";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let dirs = Dirs::user();
    let result = match words.as_slice() {
        ["-h" | "--help" | "help"] => {
            println!("{HELP}");
            Ok(0)
        }
        ["-V" | "--version"] => {
            println!("TwinHold {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        ["list"] => Ok(list(&dirs)),
        ["list", "--json"] => list_json(&dirs),
        ["export", keys @ ..] => export(&dirs, keys),
        ["import", rest @ ..] => import(&dirs, rest),
        ["pair", name, address, code] => devices::add(&dirs, name, &[(*address).into(), (*code).into()]).map(|()| {
            devices::places(&dirs).iter().for_each(|p| out(p));
            0
        }),
        ["preview", key] => preview(&dirs, key),
        ["check", key] => dirs.find(key).map(|p| {
            let r = run::check(&dirs, &p, &Progress::default());
            print_report(&p, &r);
            exit_code(r.status)
        }),
        // Started by systemd for profiles that run on changes, drives or login.
        ["watch"] => watch::run(&dirs).map(|()| 0),
        ["run", rest @ ..] => run_command(&dirs, rest),
        [] => return app::run(&args),
        [first, ..] if first.starts_with("--") => return app::run(&args),
        _ => {
            eprintln!("{HELP}");
            Ok(1)
        }
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Ends quietly if the reader has gone, as with `| head`.
fn out(line: &str) {
    if writeln!(std::io::stdout(), "{line}").is_err() {
        std::process::exit(1);
    }
}

fn list(dirs: &Dirs) -> u8 {
    let (profiles, errors) = dirs.load();
    for p in &profiles {
        let last = run::last_report(dirs, &p.id).map_or("never run".into(), |r| format!("{}: {}", r.status.label(), r.summary()));
        out(&format!("{}  {} [{}] {} → {}\n    {}. {last}", p.id, p.name, p.mode.label(), p.left.path, p.right.path, p.schedule.describe()));
    }
    for e in &errors {
        eprintln!("Couldn't read {e}");
    }
    u8::from(!errors.is_empty())
}

/// For TwinHold on another computer, and for scripts.
fn list_json(dirs: &Dirs) -> anyhow::Result<u8> {
    let summary = |p: &Profile| computers::Summary {
        id: p.id.clone(),
        name: p.name.clone(),
        left: p.left.path.clone(),
        right: p.right.path.clone(),
        schedule: p.schedule.describe(),
        running: run::is_running(dirs, &p.id),
        last: run::last_report(dirs, &p.id).map(|r| computers::Last { started: r.started, status: r.status, summary: r.summary() }),
    };
    let (profiles, errors) = dirs.load();
    errors.iter().for_each(|e| eprintln!("Couldn't read {e}"));
    out(&serde_json::to_string(&profiles.iter().map(summary).collect::<Vec<_>>())?);
    Ok(u8::from(!errors.is_empty()))
}

fn export(dirs: &Dirs, keys: &[&str]) -> anyhow::Result<u8> {
    let chosen = if keys.is_empty() { dirs.load().0 } else { keys.iter().map(|k| dirs.find(k)).collect::<anyhow::Result<_>>()? };
    out(&Dirs::export(&chosen)?);
    Ok(0)
}

fn import(dirs: &Dirs, args: &[&str]) -> anyhow::Result<u8> {
    let (flags, files): (Vec<&str>, Vec<&str>) = args.iter().partition(|a| a.starts_with("--"));
    let (keep, replace) = (flags.contains(&"--keep-schedule"), flags.contains(&"--replace"));
    let text = match files.as_slice() {
        ["-"] => std::io::read_to_string(std::io::stdin())?,
        [file] => std::fs::read_to_string(file)?,
        _ => anyhow::bail!("{HELP}"),
    };
    for p in dirs.import(&text, keep, replace)? {
        out(&format!("Added {} as {}", p.name, p.id));
        schedule::apply(&p)?;
    }
    schedule::apply_watcher(&dirs.load().0)?;
    Ok(0)
}

/// Waits until an automatic run may start. None if there's no longer a reason to.
fn wait(dirs: &Dirs, p: &Profile) -> Option<Profile> {
    let mut told = String::new();
    loop {
        // The profile may be changed or deleted in the meantime.
        let now = dirs.load().0.into_iter().find(|x| x.id == p.id)?;
        let Some(why) = conditions::waiting_for(&now) else {
            return (told.is_empty() || watch::drives_there(&now)).then_some(now);
        };
        if told != why {
            out(&format!("{}: waiting for {why}", p.name));
            told = why;
        }
        std::thread::sleep(std::time::Duration::from_secs(15));
    }
}

/// Sleep or shutdown after automatic runs, unless another profile is still running.
fn power(dirs: &Dirs, ran: &[Profile]) {
    let Some(p) = ran.iter().rev().find(|p| p.power != model::Power::Nothing) else { return };
    let verb = if p.power == model::Power::ShutDown { "shuts down" } else { "goes to sleep" };
    notify::send(&p.name, &format!("The computer {verb} in a minute."), false);
    std::thread::sleep(std::time::Duration::from_secs(60));
    if let Some(other) = dirs.load().0.iter().find(|p| run::is_running(dirs, &p.id)) {
        return out(&format!("Staying on, because {} is running.", other.name));
    }
    if let Err(e) = conditions::power(p.power) {
        notify::send(&p.name, &format!("The computer stays on: {e:#}"), true);
        eprintln!("The computer stays on: {e:#}");
    }
}

fn preview(dirs: &Dirs, key: &str) -> anyhow::Result<u8> {
    let p = dirs.find(key)?;
    let pre = run::prepare(dirs, &p, false, &Progress::default())?;
    for i in &pre.items {
        let mark = match i.action {
            Action::Copy(Side::Right) => "→",
            Action::Copy(Side::Left) => "←",
            Action::Move(_) => "⇒",
            Action::Delete(_) => "×",
            Action::KeepBoth => "↔",
            Action::Conflict => "?",
            Action::Skip => "-",
        };
        let from = i.from.as_ref().map(|f| format!(", was {f}")).unwrap_or_default();
        out(&format!("{mark} {}  ({}{from})", i.path, i.why));
    }
    pre.warnings.iter().for_each(|w| eprintln!("Warning: {w}"));
    if let Some(a) = pre.alarm() {
        eprintln!("Warning: {a}");
    }
    let bytes = pre.items.iter().map(plan::Item::bytes).sum();
    out(&format!("{} changes, {} to copy, {} already the same", pre.items.len(), run::size(bytes), pre.same.len()));
    Ok(0)
}

fn run_command(dirs: &Dirs, args: &[&str]) -> anyhow::Result<u8> {
    let mut opt = Options::default();
    let mut rest = vec![];
    for a in args {
        match *a {
            "--force" => opt.force = true,
            "--scheduled" => opt.scheduled = true,
            "--watched" => (opt.scheduled, opt.watched) = (true, true),
            a => rest.push(a),
        }
    }
    let load = || {
        let (profiles, errors) = dirs.load();
        errors.iter().for_each(|e| eprintln!("Couldn't read {e}"));
        profiles
    };
    let chosen: Vec<Profile> = match rest.as_slice() {
        ["--all"] => load(),
        ["--group", g] => load().into_iter().filter(|p| p.group.trim().eq_ignore_ascii_case(g.trim())).collect(),
        [key] if !key.starts_with("--") => vec![dirs.find(key)?],
        _ => anyhow::bail!("{HELP}"),
    };
    if chosen.is_empty() {
        anyhow::bail!("There are no profiles to run.");
    }
    let mut worst = 0;
    let mut ran = vec![];
    let started = chrono::Local::now();
    for p in &chosen {
        let p = &if opt.scheduled {
            let Some(p) = wait(dirs, p) else { continue };
            p
        } else {
            p.clone()
        };
        let r = run::run(dirs, p, opt, &Progress::default());
        print_report(p, &r);
        if opt.scheduled && !(opt.watched && r.message == run::BUSY) {
            announce(p, &r);
        }
        worst = match (exit_code(r.status), worst) {
            (1, _) | (_, 1) => 1,
            (a, b) => a.max(b),
        };
        ran.push(p.clone());
    }
    if opt.scheduled && !opt.watched {
        // Not after catching up at login, when someone has only just started using the computer.
        ran.retain(|p| p.schedule.on_time(started));
        power(dirs, &ran);
    }
    Ok(worst)
}

fn exit_code(s: Status) -> u8 {
    match s {
        Status::Ok => 0,
        Status::Failed | Status::Stopped => 1,
        Status::Problems => 2,
    }
}

fn print_report(p: &Profile, r: &Report) {
    r.actions.iter().for_each(|a| out(a));
    r.warnings.iter().for_each(|w| eprintln!("Warning: {w}"));
    r.errors.iter().for_each(|e| eprintln!("Problem: {e}"));
    out(&format!("{}: {}. {}", p.name, r.status.label(), r.summary()));
}

fn announce(p: &Profile, r: &Report) {
    if r.status != Status::Ok || p.notify_success {
        notify::send(&format!("{}: {}", p.name, r.status.label()), &r.summary(), r.status == Status::Failed);
    }
}
