//! Setting up servers and cloud accounts in rclone, so nobody needs its terminal wizard.

use crate::rclone::Rclone;
use crate::store::Meter;
use anyhow::{Context, Result, bail};
use serde_json::{Map, json};
use std::path::Path;
use std::process::{Command, Stdio};

pub struct Field {
    pub key: &'static str,
    pub label: &'static str,
    pub secret: bool,
    pub needed: bool,
}

pub struct Service {
    pub id: &'static str,
    pub label: &'static str,
    /// Empty for accounts that are signed in to through the web browser.
    pub fields: &'static [Field],
}

const fn f(key: &'static str, label: &'static str, secret: bool, needed: bool) -> Field {
    Field { key, label, secret, needed }
}

pub const SERVICES: &[Service] = &[
    Service {
        id: DEVICE,
        label: "Computer with TwinHold Link",
        fields: &[f("address", "Address", false, true), f("code", "Pairing code", false, true)],
    },
    Service {
        id: "sftp",
        label: "SFTP (SSH)",
        fields: &[
            f("host", "Server", false, true),
            f("port", "Port", false, false),
            f("user", "User name", false, false),
            f("pass", "Password", true, false),
            f("key_file", "Key file", false, false),
        ],
    },
    Service {
        id: "smb",
        label: "Network share (SMB)",
        fields: &[
            f("host", "Server", false, true),
            f("user", "User name", false, false),
            f("pass", "Password", true, false),
            f("domain", "Domain", false, false),
        ],
    },
    Service {
        id: "webdav",
        label: "WebDAV (Nextcloud and others)",
        fields: &[f("url", "Address", false, true), f("user", "User name", false, false), f("pass", "Password", true, false)],
    },
    Service {
        id: "ftp",
        label: "FTP",
        fields: &[
            f("host", "Server", false, true),
            f("port", "Port", false, false),
            f("user", "User name", false, false),
            f("pass", "Password", true, false),
        ],
    },
    Service {
        id: "s3",
        label: "Amazon S3 and compatible",
        fields: &[
            f("access_key_id", "Access key", false, true),
            f("secret_access_key", "Secret key", true, true),
            f("region", "Region", false, false),
            f("endpoint", "Endpoint, if not Amazon", false, false),
        ],
    },
    Service { id: "b2", label: "Backblaze B2", fields: &[f("account", "Key ID", false, true), f("key", "Application key", true, true)] },
    Service { id: "azureblob", label: "Azure Blob Storage", fields: &[f("account", "Account", false, true), f("key", "Key", true, true)] },
    Service { id: "drive", label: "Google Drive", fields: &[] },
    Service { id: "onedrive", label: "Microsoft OneDrive", fields: &[] },
    Service { id: "dropbox", label: "Dropbox", fields: &[] },
    Service { id: "box", label: "Box", fields: &[] },
    Service { id: "pcloud", label: "pCloud", fields: &[] },
    Service { id: MAILBOX, label: "Mailbox (IMAP), to back up", fields: MAIL_FIELDS },
    Service { id: POP3, label: "Mailbox (POP3), to back up", fields: MAIL_FIELDS },
];

const MAIL_FIELDS: &[Field] =
    &[f("server", "Server", false, true), f("port", "Port", false, false), f("user", "User name", false, true), f("pass", "Password", true, true)];

/// Not rclone's, but set up in the same place. See `mailbox.rs`.
pub const MAILBOX: &str = "mailbox";
pub const POP3: &str = "pop3";
/// See `devices.rs`.
pub const DEVICE: &str = "device";

pub fn valid_name(name: &str) -> Result<()> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') || name.starts_with('-') {
        bail!("Use only letters, numbers, - and _ in the name.");
    }
    Ok(())
}

/// Adds a remote and tries it out. One that doesn't work is taken out again.
/// `config` is another rclone configuration file, for tests.
pub fn add(service: &Service, name: &str, values: &[String], config: Option<&Path>, meter: &Meter) -> Result<()> {
    valid_name(name)?;
    for (f, v) in service.fields.iter().zip(values) {
        if f.needed && v.trim().is_empty() {
            bail!("Fill in: {}.", f.label);
        }
    }
    let rc = Rclone::start_with(config)?;
    let taken = rc.call("config/listremotes", json!({}))?["remotes"].as_array().is_some_and(|r| r.iter().any(|n| n == name));
    if taken {
        bail!("There's already a remote called {name}.");
    }
    if service.fields.is_empty() {
        drop(rc);
        if let Err(e) = sign_in(service, name, config, meter) {
            let _ = Rclone::start_with(config).and_then(|rc| rc.call("config/delete", json!({ "name": name })));
            return Err(e);
        }
        return try_out(&Rclone::start_with(config)?, name);
    }
    let mut p = Map::new();
    for (f, v) in service.fields.iter().zip(values).filter(|(_, v)| !v.trim().is_empty()) {
        // Passwords may start or end with a space on purpose.
        p.insert(f.key.into(), json!(if f.secret { v } else { v.trim() }));
    }
    if service.id == "s3" {
        p.insert("provider".into(), json!(if p.contains_key("endpoint") { "Other" } else { "AWS" }));
    }
    rc.call("config/create", json!({ "name": name, "type": service.id, "parameters": p, "opt": { "obscure": true, "nonInteractive": true } }))?;
    try_out(&rc, name)
}

/// Makes rclone forget a remote. What's stored there stays.
pub fn remove(name: &str, config: Option<&Path>) -> Result<()> {
    Rclone::start_with(config)?.call("config/delete", json!({ "name": name })).map(drop)
}

fn try_out(rc: &Rclone, name: &str) -> Result<()> {
    let list = rc.call("operations/list", json!({ "fs": format!("{name}:"), "remote": "", "opt": { "noMimeType": true, "noModTime": true } }));
    if let Err(e) = list {
        let _ = rc.call("config/delete", json!({ "name": name }));
        return Err(e).context("The connection didn't work, so it wasn't saved");
    }
    Ok(())
}

/// rclone opens the browser and waits there for the answer.
fn sign_in(service: &Service, name: &str, config: Option<&Path>, meter: &Meter) -> Result<()> {
    let mut c = Command::new("rclone");
    c.args(["config", "create", name, service.id]);
    if let Some(p) = config {
        c.arg("--config").arg(p);
    }
    let mut child = c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().context("Couldn't start rclone")?;
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                bail!("Signing in didn't finish.");
            }
            return Ok(());
        }
        if let Err(e) = meter.check() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_a_server_and_rejects_a_wrong_password() {
        if Command::new("rclone").arg("version").output().is_err() {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        // Ask the system for a free port; the server takes it over straight away.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let address = format!("127.0.0.1:{port}");
        let mut server = Command::new("rclone")
            .args(["serve", "sftp", "--user", "u", "--pass", "right one ", "--addr", &address])
            .arg(t.path())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let start = std::time::Instant::now();
        while std::net::TcpStream::connect(&address).is_err() && start.elapsed().as_secs() < 20 {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let config = t.path().join("rclone.conf");
        std::fs::write(&config, "").unwrap();
        let sftp = SERVICES.iter().find(|s| s.id == "sftp").unwrap();
        let go = |name: &str, host: &str, pass: &str| {
            add(sftp, name, &[host.into(), port.to_string(), "u".into(), pass.into(), String::new()], Some(&config), &Meter::default())
        };
        let results = (
            go("box", "127.0.0.1", "wrong"),
            go("box", "127.0.0.1", "right one "),
            go("box", "127.0.0.1", "right one "),
            go("a b", "x", ""),
            go("c", " ", ""),
        );
        let saved = std::fs::read_to_string(&config).unwrap();
        remove("box", Some(&config)).unwrap();
        assert!(!std::fs::read_to_string(&config).unwrap().contains("[box]"));
        let _ = server.kill();
        let _ = server.wait();
        assert!(results.0.is_err());
        results.1.unwrap();
        assert!(results.2.unwrap_err().to_string().contains("already"));
        assert!(results.3.is_err() && results.4.is_err());
        assert!(saved.contains("[box]") && !saved.contains("right one"), "{saved}");
    }
}
