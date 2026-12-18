mod app;
mod compare;
mod filter;
mod health;
mod mail;
mod model;
mod notify;
mod plan;
mod rclone;
mod remotes;
mod run;
mod schedule;
mod script;
mod store;
mod system_accent;
mod theme;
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
    for p in &chosen {
        if opt.scheduled && !p.allowed_now() {
            out(&format!("{}: outside its allowed hours, so it was left for later.", p.name));
            continue;
        }
        let r = run::run(dirs, p, opt, &Progress::default());
        print_report(p, &r);
        if opt.scheduled && !(opt.watched && r.message == run::BUSY) {
            announce(p, &r);
        }
        worst = match (exit_code(r.status), worst) {
            (1, _) | (_, 1) => 1,
            (a, b) => a.max(b),
        };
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
