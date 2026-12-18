//! Schedules are ordinary systemd user timers, so they run without TwinHold being open.

use crate::model::{Profile, Schedule};
use anyhow::{Context, Result, bail};
use std::path::PathBuf;
use std::process::Command;

fn unit_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| crate::model::home().join(".config")).join("systemd/user")
}

fn systemctl(args: &[&str]) -> Result<()> {
    let out = Command::new("systemctl").arg("--user").args(args).output().context("Schedules need systemd")?;
    if !out.status.success() {
        bail!("systemctl: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Makes the timer match the profile, removing it if there's no schedule.
pub fn apply(p: &Profile) -> Result<()> {
    let Some(timer) = timer(p) else { return remove(&p.id) };
    let exe = std::env::current_exe()?;
    let exe = exe.to_str().context("TwinHold's own path isn't valid UTF-8")?;
    let dir = unit_dir();
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(format!("twinhold-{}.service", p.id)), service(p, exe))?;
    std::fs::write(dir.join(format!("twinhold-{}.timer", p.id)), timer)?;
    systemctl(&["daemon-reload"])?;
    let name = format!("twinhold-{}.timer", p.id);
    systemctl(&["enable", &name])?;
    systemctl(&["restart", &name])
}

pub fn remove(id: &str) -> Result<()> {
    let files = ["timer", "service"].map(|x| unit_dir().join(format!("twinhold-{id}.{x}")));
    if !files.iter().any(|f| f.exists()) {
        return Ok(());
    }
    let stopped = systemctl(&["disable", "--now", &format!("twinhold-{id}.timer")]);
    for f in files.iter().filter(|f| f.exists()) {
        std::fs::remove_file(f)?;
    }
    systemctl(&["daemon-reload"])?;
    stopped
}

/// Unit files treat % and line breaks specially, and names are free text.
fn plain(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>().replace('%', "%%")
}

fn service(p: &Profile, exe: &str) -> String {
    let exe = plain(exe).replace('\\', "\\\\").replace('"', "\\\"").replace('$', "$$");
    format!(
        "# Written by TwinHold. Changes are overwritten.\n[Unit]\nDescription=TwinHold: {}\n\n[Service]\nType=oneshot\nExecStart=\"{exe}\" run {} --scheduled\n\
         # 2 means it finished but some files need attention, which the log covers.\nSuccessExitStatus=2\nNice=10\nIOSchedulingClass=idle\n",
        plain(&p.name),
        p.id
    )
}

fn timer(p: &Profile) -> Option<String> {
    let when = match p.schedule {
        Schedule::Never => return None,
        Schedule::Minutes { n } => format!("OnActiveSec={0}min\nOnUnitActiveSec={0}min", n.max(1)),
        Schedule::Daily { hour, minute } => format!("OnCalendar=*-*-* {hour:02}:{minute:02}:00\nPersistent=true"),
        Schedule::Weekly { day, hour, minute } => {
            format!("OnCalendar={} *-*-* {hour:02}:{minute:02}:00\nPersistent=true", &crate::model::DAYS[usize::from(day % 7)][..3])
        }
    };
    Some(format!(
        "# Written by TwinHold. Changes are overwritten.\n[Unit]\nDescription=TwinHold: {}\n\n[Timer]\n{when}\n\n[Install]\nWantedBy=timers.target\n",
        plain(&p.name)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_units_systemd_accepts() {
        let mut p = Profile { id: "docs".into(), name: "100% mine\nExecStart=/bin/false".into(), ..Default::default() };
        assert!(timer(&p).is_none());
        p.schedule = Schedule::Weekly { day: 6, hour: 3, minute: 5 };
        let t = timer(&p).unwrap();
        assert!(t.contains("OnCalendar=Sun *-*-* 03:05:00"));
        let s = service(&p, "/opt/my apps/twinhold");
        assert!(s.contains("ExecStart=\"/opt/my apps/twinhold\" run docs --scheduled\n"));
        assert!(!s.contains("\nExecStart=/bin/false"));
        assert!(s.contains("100%% mine"));
    }
}
