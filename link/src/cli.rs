//! The command line, for computers without a screen and for scripts.

use crate::background;
use crate::config::{Home, shown};
use anyhow::{Result, bail};
use std::io::Write;
use std::process::ExitCode;
use std::time::Duration;

const HELP: &str = "\
TwinHold Link lets TwinHold on another computer reach folders you choose on this one.

Usage:
  twinhold-link                              open the window
  twinhold-link status                       show what's shared, and with whom
  twinhold-link share <folder> [--read-only]
  twinhold-link unshare <name>
  twinhold-link pair                         show a code for adding this device in TwinHold
  twinhold-link unpair <computer>
  twinhold-link serve                        answer paired computers until stopped
  twinhold-link background on|off            keep running, from signing in on

On Windows, use twinhold-link-cli for everything except the window.";

pub fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match run(&Home::user(), &words) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "{e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Printing mustn't end the program when nobody is there to read it.
fn say(line: &str) {
    let _ = writeln!(std::io::stdout(), "{line}");
}

fn run(home: &Home, words: &[&str]) -> Result<()> {
    match words {
        ["-h" | "--help" | "help"] => say(HELP),
        ["-V" | "--version"] => say(&format!("TwinHold Link {}", env!("CARGO_PKG_VERSION"))),
        ["status"] => status(home)?,
        ["share", path] | ["share", path, "--read-only"] | ["share", "--read-only", path] => {
            let name = home.add_folder(std::path::Path::new(path), words.len() == 3)?;
            say(&format!("Shared as {name}."));
        }
        ["unshare", name] => home.remove_folder(name)?,
        ["unpair", name] => home.remove_computer(name)?,
        ["pair"] => pair(home)?,
        ["serve"] => {
            let s = crate::server::Server::start(home)?;
            say(&format!("TwinHold Link is running at {}.", address(s.port)));
            loop {
                std::thread::park();
            }
        }
        ["serve", "--background"] => background::serve(home)?,
        ["background", "on"] => background::set(home, true)?,
        ["background", "off"] => background::set(home, false)?,
        #[cfg(feature = "gui")]
        [] => crate::window::run(words)?,
        #[cfg(feature = "gui")]
        [first, ..] if first.starts_with("--") => crate::window::run(words)?,
        _ => bail!("{HELP}"),
    }
    Ok(())
}

fn status(home: &Home) -> Result<()> {
    let c = home.load()?;
    let state = if background::running(c.port) { format!("running at {}", address(c.port)) } else { "not running".into() };
    say(&format!("{}: {state}", c.name));
    for f in &c.folders {
        say(&format!("  shares {} as {}{}", shown(&f.path), f.name, if f.read_only { ", read-only" } else { "" }));
    }
    c.computers.iter().for_each(|x| say(&format!("  paired with {}", x.name)));
    Ok(())
}

fn pair(home: &Home) -> Result<()> {
    let c = home.load()?;
    if !background::running(c.port) {
        say("TwinHold Link isn't running here yet. Start it with: twinhold-link serve");
    }
    let code = home.start_pairing()?;
    say(&format!("In TwinHold, add a device with\n\n  Address  {}\n  Code     {code}\n\nThe code works once, for ten minutes.", address(c.port)));
    while home.pairing().is_some_and(|p| p.0 == code) {
        std::thread::sleep(Duration::from_millis(500));
    }
    let added = home.load()?.computers.into_iter().find(|x| !c.computers.contains(x));
    match added {
        Some(x) => say(&format!("Paired with {}.", x.name)),
        None => bail!("The code ran out before it was used."),
    }
    Ok(())
}

/// Where other computers on the network find this one.
pub fn address(port: u16) -> String {
    // Connecting a UDP socket sends nothing. It only picks the address that would be used.
    let ip =
        std::net::UdpSocket::bind("0.0.0.0:0").and_then(|s| s.connect(("192.0.2.1", 9)).and_then(|()| s.local_addr())).map(|a| a.ip().to_string());
    let host = ip.unwrap_or_else(|_| crate::config::computer_name());
    if port == crate::wire::PORT { host } else { format!("{host}:{port}") }
}
