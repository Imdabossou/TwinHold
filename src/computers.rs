//! Looks after the profiles on other computers, through the TwinHold installed there and SSH.

use crate::model::{Dirs, write_private};
use crate::store::Meter;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::process::{Command, Stdio};

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Computer {
    /// Anything `ssh` takes: a name from ~/.ssh/config, or user@server.
    pub host: String,
    /// How TwinHold is started there.
    pub command: String,
}

/// One line of `twinhold list --json`.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Summary {
    pub id: String,
    pub name: String,
    pub left: String,
    pub right: String,
    pub schedule: String,
    pub running: bool,
    /// None if it has never run.
    pub last: Option<Last>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Last {
    pub started: i64,
    pub status: crate::run::Status,
    pub summary: String,
}

pub fn load(dirs: &Dirs) -> Vec<Computer> {
    std::fs::read(dirs.config.join("computers.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub fn save(dirs: &Dirs, all: &[Computer]) -> Result<()> {
    write_private(&dirs.config.join("computers.json"), &serde_json::to_vec_pretty(all)?)
}

pub fn validate(c: &Computer) -> Result<()> {
    if c.host.is_empty() || c.host.starts_with('-') || c.host.contains(char::is_whitespace) {
        bail!("Type the computer as you would for ssh, such as anna@laptop.");
    }
    Ok(())
}

pub fn profiles(c: &Computer, meter: &Meter) -> Result<Vec<Summary>> {
    let (code, out, err) = call(c, "list --json", None, meter)?;
    serde_json::from_str(&out).with_context(|| format!("TwinHold didn't answer there (exit code {code}). {}", err.trim()))
}

/// Runs a profile there and waits for it. Gives what it printed last. Stopping only ends the waiting.
pub fn run(c: &Computer, id: &str, meter: &Meter) -> Result<String> {
    let (code, out, err) = call(c, &format!("run {}", quoted(id)), None, meter)?;
    match (code, out.lines().last()) {
        (0 | 2, Some(l)) => Ok(l.to_owned()),
        (_, l) => bail!("{}", l.unwrap_or(err.trim())),
    }
}

/// Puts a profile there, with its schedule. One with the same id is replaced.
pub fn send(c: &Computer, exported: &str, meter: &Meter) -> Result<()> {
    let (code, _, err) = call(c, "import --replace --keep-schedule -", Some(exported), meter)?;
    if code != 0 {
        bail!("{}", err.trim());
    }
    Ok(())
}

fn quoted(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn call(c: &Computer, args: &str, input: Option<&str>, meter: &Meter) -> Result<(i32, String, String)> {
    validate(c)?;
    let command = if c.command.trim().is_empty() { "twinhold" } else { c.command.trim() };
    let mut child = Command::new("ssh")
        // Never wait for a password nobody can type.
        .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "--", &c.host, &format!("{command} {args}")])
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Couldn't start ssh")?;
    if let (Some(text), Some(mut to)) = (input, child.stdin.take()) {
        // If this fails the exit code and message say more.
        let _ = to.write_all(text.as_bytes());
    }
    let (out, err) = (reader(child.stdout.take()), reader(child.stderr.take()));
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if meter.check().is_err() {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Stopped waiting for {}. A run that started there goes on.", c.host);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let (out, err) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
    let code = status.code().unwrap_or(255);
    if code == 255 {
        bail!("Couldn't connect. {}", err.trim());
    }
    Ok((code, out, err))
}

/// Reads in the background, so neither output can fill up and hold the other one.
fn reader(from: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut all = vec![];
        from.map(|mut f| f.read_to_end(&mut all));
        String::from_utf8_lossy(&all).into_owned()
    })
}
