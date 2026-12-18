//! Keeps TwinHold Link running without its window, from signing in on.
//!
//! The running service notices by itself when this is turned off, which works the same everywhere.

use crate::config::Home;
use anyhow::{Context, Result, bail};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Runs the service for as long as it's wanted.
pub fn serve(home: &Home) -> Result<()> {
    // The window may still be letting go of the port.
    let start = Instant::now();
    let _server = loop {
        match crate::server::Server::start(home) {
            Ok(s) => break s,
            Err(e) if start.elapsed() > Duration::from_secs(15) => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(500)),
        }
    };
    loop {
        std::thread::sleep(Duration::from_secs(1));
        if home.load().is_ok_and(|c| !c.background) {
            return Ok(());
        }
    }
}

/// Whether something answers on the port.
pub fn running(port: u16) -> bool {
    TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_millis(300)).is_ok()
}

pub fn set(home: &Home, on: bool) -> Result<()> {
    if on {
        home.update(|c| {
            c.background = true;
            Ok(())
        })?;
        return install().inspect_err(|_| {
            let _ = home.update(|c| {
                c.background = false;
                Ok(())
            });
        });
    }
    home.update(|c| {
        c.background = false;
        Ok(())
    })?;
    uninstall()
}

fn exe() -> Result<String> {
    let mut exe = std::env::current_exe()?;
    // The one for the console would open a window of its own at every start.
    if cfg!(windows) && exe.file_stem().is_some_and(|s| s == "twinhold-link-cli") {
        exe.set_file_name("twinhold-link.exe");
    }
    Ok(exe.to_str().context("TwinHold Link's own path isn't valid UTF-8")?.to_owned())
}

fn run(program: &str, args: &[&str]) -> Result<()> {
    let mut c = Command::new(program);
    quiet(&mut c);
    let out = c.args(args).stdin(Stdio::null()).output().with_context(|| format!("Couldn't start {program}"))?;
    if !out.status.success() {
        bail!("{program}: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Keeps Windows from flashing a console up.
pub fn quiet(c: &mut Command) {
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(c, 0x0800_0000);
    let _ = c;
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

const UNIT: &str = "twinhold-link.service";
const AGENT: &str = "io.github.imdabossou.twinhold-link";

fn unit() -> PathBuf {
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home_dir().join(".config"));
    config.join("systemd/user").join(UNIT)
}

fn agent() -> PathBuf {
    home_dir().join("Library/LaunchAgents").join(format!("{AGENT}.plist"))
}

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

fn write(path: &Path, text: &str) -> Result<()> {
    std::fs::create_dir_all(path.parent().context("no folder")?)?;
    std::fs::write(path, text).with_context(|| format!("Couldn't write {}", path.display()))
}

fn install() -> Result<()> {
    let exe = exe()?;
    if cfg!(windows) {
        run("reg", &["add", RUN_KEY, "/v", "TwinHold Link", "/t", "REG_SZ", "/d", &format!("\"{exe}\" serve --background"), "/f"])?;
        Command::new(&exe).args(["serve", "--background"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
        return Ok(());
    }
    if cfg!(target_os = "macos") {
        write(&agent(), &plist(&exe))?;
        let path = agent().display().to_string();
        let _ = run("launchctl", &["unload", &path]);
        return run("launchctl", &["load", "-w", &path]);
    }
    write(&unit(), &service(&exe))?;
    run("systemctl", &["--user", "daemon-reload"])?;
    run("systemctl", &["--user", "enable", UNIT])?;
    run("systemctl", &["--user", "restart", UNIT])
}

fn uninstall() -> Result<()> {
    if cfg!(windows) {
        // Fails if it was never added, which is just as well.
        let _ = run("reg", &["delete", RUN_KEY, "/v", "TwinHold Link", "/f"]);
        return Ok(());
    }
    if cfg!(target_os = "macos") {
        if agent().exists() {
            let _ = run("launchctl", &["unload", "-w", &agent().display().to_string()]);
            std::fs::remove_file(agent())?;
        }
        return Ok(());
    }
    if unit().exists() {
        let stopped = run("systemctl", &["--user", "disable", "--now", UNIT]);
        std::fs::remove_file(unit())?;
        run("systemctl", &["--user", "daemon-reload"])?;
        return stopped;
    }
    Ok(())
}

fn service(exe: &str) -> String {
    let exe = exe.replace('%', "%%").replace('\\', "\\\\").replace('"', "\\\"").replace('$', "$$");
    format!(
        "# Written by TwinHold Link. Changes are overwritten.\n[Unit]\nDescription=TwinHold Link\n\n\
         [Service]\nExecStart=\"{exe}\" serve --background\nRestart=on-failure\nRestartSec=10\n\n[Install]\nWantedBy=default.target\n"
    )
}

fn plist(exe: &str) -> String {
    let exe = exe.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\"><dict>\n<key>Label</key><string>{AGENT}</string>\n\
         <key>ProgramArguments</key><array><string>{exe}</string><string>serve</string><string>--background</string></array>\n\
         <key>RunAtLoad</key><true/>\n<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>\n</dict></plist>\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn odd_paths_are_quoted() {
        assert!(service("/opt/100% \"x\"/link").contains("ExecStart=\"/opt/100%% \\\"x\\\"/link\" serve"));
        assert!(plist("/a & b/link").contains("<string>/a &amp; b/link</string>"));
    }
}
