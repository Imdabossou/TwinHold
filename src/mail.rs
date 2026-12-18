//! Email reports through the user's own mail server.

use crate::model::{Dirs, write_private};
use anyhow::{Context, Result, bail};
use lettre::message::{Mailbox, header::ContentType};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{Message, SmtpTransport, Transport};
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum Security {
    #[default]
    Tls,
    StartTls,
    None,
}

impl Security {
    pub const ALL: [Security; 3] = [Security::Tls, Security::StartTls, Security::None];
    pub fn label(self) -> &'static str {
        match self {
            Security::Tls => "TLS",
            Security::StartTls => "STARTTLS",
            Security::None => "None",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct Settings {
    pub server: String,
    pub port: u16,
    pub security: Security,
    pub user: String,
    pub from: String,
    /// One or more addresses, separated by commas.
    pub to: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { server: String::new(), port: 465, security: Security::Tls, user: String::new(), from: String::new(), to: String::new() }
    }
}

/// Where the mail password is kept. `_` can't appear in a profile's id.
const SECRET: &str = "_mail";

pub fn load(dirs: &Dirs) -> Settings {
    std::fs::read(dirs.config.join("mail.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// A password of None keeps the saved one.
pub fn save(dirs: &Dirs, s: &Settings, password: Option<&str>) -> Result<()> {
    write_private(&dirs.config.join("mail.json"), &serde_json::to_vec_pretty(s)?)?;
    if let Some(p) = password {
        dirs.set_password(SECRET, p)?;
    }
    Ok(())
}

pub fn send(dirs: &Dirs, subject: &str, body: &str) -> Result<()> {
    let s = load(dirs);
    if s.server.trim().is_empty() || s.to.trim().is_empty() {
        bail!("Email isn't set up yet. Fill in the mail server under Settings.");
    }
    let from = if s.from.trim().is_empty() { &s.user } else { &s.from };
    let from: Mailbox = from.trim().parse().with_context(|| format!("\"{from}\" isn't an email address"))?;
    let subject: String = subject.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let mut m = Message::builder().from(from).subject(subject).header(ContentType::TEXT_PLAIN);
    for to in s.to.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        m = m.to(to.parse().with_context(|| format!("\"{to}\" isn't an email address"))?);
    }
    let host = s.server.trim();
    let mut t = match s.security {
        Security::Tls => SmtpTransport::relay(host)?,
        Security::StartTls => SmtpTransport::starttls_relay(host)?,
        Security::None => SmtpTransport::builder_dangerous(host),
    }
    .port(s.port)
    .timeout(Some(Duration::from_secs(30)));
    if !s.user.trim().is_empty() {
        if s.security == Security::None {
            bail!("The mail password isn't sent without encryption. Choose TLS or STARTTLS, or leave the user name empty.");
        }
        let password = dirs.password(SECRET).context("The mail password isn't saved. Enter it under Settings.")?;
        t = t.credentials(Credentials::new(s.user.trim().to_owned(), password));
    }
    t.build().send(&m.body(body.to_owned())?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};

    #[test]
    fn sends_through_a_mail_server() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let got = std::thread::spawn(move || {
            let (s, _) = server.accept().unwrap();
            let (mut w, mut text, mut data) = (s.try_clone().unwrap(), String::new(), false);
            write!(w, "220 test\r\n").unwrap();
            for line in BufReader::new(s).lines() {
                let line = line.unwrap();
                text += &line;
                text.push('\n');
                let reply = match line.as_str() {
                    "." => {
                        data = false;
                        "250 ok"
                    }
                    _ if data => continue,
                    "DATA" => {
                        data = true;
                        "354 go"
                    }
                    "QUIT" => return text,
                    _ => "250 ok",
                };
                write!(w, "{reply}\r\n").unwrap();
            }
            text
        });
        let t = tempfile::tempdir().unwrap();
        let dirs = Dirs { config: t.path().into(), state: t.path().into() };
        assert!(send(&dirs, "x", "y").unwrap_err().to_string().contains("set up"));
        let mut s = Settings {
            server: "127.0.0.1".into(),
            port,
            security: Security::None,
            from: "a@example.com".into(),
            to: "b@example.com, c@example.com".into(),
            ..Default::default()
        };
        s.user = "a".into();
        save(&dirs, &s, Some("secret")).unwrap();
        assert!(send(&dirs, "x", "y").unwrap_err().to_string().contains("without encryption"));
        s.user.clear();
        save(&dirs, &s, None).unwrap();
        send(&dirs, "Documents: Finished\r\nBcc: d@example.com", "3 copied").unwrap();
        let text = got.join().unwrap();
        assert!(text.contains("RCPT TO:<c@example.com>") && text.contains("3 copied"), "{text}");
        assert!(!text.contains("\nBcc:") && !text.contains("secret"));
    }
}
