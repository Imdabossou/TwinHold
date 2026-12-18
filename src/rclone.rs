//! Talks to a private `rclone rcd` over a Unix socket, so one process and its open connections
//! serve a whole run. Nothing secret appears on a command line.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

pub struct Rclone {
    child: Child,
    dir: PathBuf,
}

impl Rclone {
    pub fn start() -> Result<Rclone> {
        Rclone::start_with(None)
    }

    pub fn start_with(config: Option<&std::path::Path>) -> Result<Rclone> {
        static N: AtomicU32 = AtomicU32::new(0);
        let base = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
        let dir = base.join(format!("twinhold-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        // Only this user may reach the socket. Fails if someone else made the folder first.
        std::fs::DirBuilder::new().mode(0o700).create(&dir).with_context(|| format!("Couldn't create {}", dir.display()))?;
        let log = std::fs::File::create(dir.join("log"))?;
        let child = Command::new("rclone")
            .args(["rcd", "--rc-no-auth", "--rc-server-read-timeout=720h", "--rc-server-write-timeout=720h", "--ask-password=false", "--rc-addr"])
            .arg(format!("unix://{}", dir.join("s").display()))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .args(config.map(|c| format!("--config={}", c.display())))
            .spawn();
        let child = match child {
            Ok(c) => c,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                if e.kind() == std::io::ErrorKind::NotFound {
                    bail!("This profile needs rclone for remote or encrypted folders. Install the \"rclone\" package and try again.");
                }
                return Err(e).context("Couldn't start rclone");
            }
        };
        let mut rc = Rclone { child, dir };
        let start = Instant::now();
        while UnixStream::connect(rc.dir.join("s")).is_err() {
            if rc.child.try_wait()?.is_some() || start.elapsed() > Duration::from_secs(20) {
                let log = std::fs::read_to_string(rc.dir.join("log")).unwrap_or_default();
                bail!("rclone didn't start: {}", log.trim());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(rc)
    }

    pub fn call(&self, method: &str, args: Value) -> Result<Value> {
        let body = serde_json::to_vec(&args)?;
        let mut s = UnixStream::connect(self.dir.join("s")).context("rclone stopped unexpectedly")?;
        // HTTP/1.0 keeps the reply free of chunked encoding.
        write!(s, "POST /{method} HTTP/1.0\r\nHost: twinhold\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len())?;
        s.write_all(&body)?;
        let mut reply = vec![];
        s.read_to_end(&mut reply).context("Lost the connection to rclone")?;
        let split = reply.windows(4).position(|w| w == b"\r\n\r\n").context("rclone stopped unexpectedly")?;
        let ok = reply.starts_with(b"HTTP/1.0 200") || reply.starts_with(b"HTTP/1.1 200");
        let value: Value = serde_json::from_slice(&reply[split + 4..]).context("rclone sent an unreadable reply")?;
        if !ok {
            bail!("{}", value["error"].as_str().unwrap_or("rclone reported an unknown error"));
        }
        Ok(value)
    }

    /// The form rclone expects passwords in. This is not encryption.
    pub fn obscure(&self, clear: &str) -> Result<String> {
        Ok(self.call("core/obscure", json!({ "clear": clear }))?["obscured"].as_str().context("no password returned")?.to_owned())
    }
}

impl Drop for Rclone {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The remotes set up in rclone, like `nas:`. None if rclone isn't installed.
pub fn remotes() -> Option<Vec<String>> {
    let out = Command::new("rclone").args(["listremotes", "--ask-password=false"]).stdin(Stdio::null()).output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).lines().map(str::to_owned).collect())
}
