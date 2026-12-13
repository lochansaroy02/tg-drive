//! Runs the drive in the background as a systemd user service: mounted at login, no terminal,
//! restarted if it crashes. A second service shows the tray icon while you are logged in to
//! the desktop. `tg-drive install` sets both up, `uninstall` removes them.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::{self, Result};

pub const UNIT: &str = "tg-drive.service";
pub const TRAY_UNIT: &str = "tg-drive-tray.service";

fn unit_file(name: &str) -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    base.join("systemd/user").join(name)
}

fn bin_path() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/bin/tg-drive")
}

fn systemctl(args: &[&str]) -> Result<()> {
    let st = Command::new("systemctl").arg("--user").args(args).status()?;
    if st.success() { Ok(()) } else { Err(format!("systemctl --user {} failed", args.join(" ")).into()) }
}

/// systemd unit lines need quoting for paths with spaces.
fn q(p: &Path) -> String {
    format!("\"{}\"", p.display().to_string().replace('\\', "\\\\").replace('"', "\\\""))
}

pub fn install(dir: &Path) -> Result<()> {
    let cfg = config::Config::load();
    if cfg.channel.is_none() {
        return Err("sign in first: tg-drive login".into());
    }
    // copy this binary to ~/.local/bin so the service doesn't depend on the build folder
    let me = std::env::current_exe()?;
    let bin = bin_path();
    if me.canonicalize().ok() != bin.canonicalize().ok() {
        std::fs::create_dir_all(bin.parent().unwrap())?;
        let tmp = bin.with_extension("new");
        std::fs::copy(&me, &tmp)?;
        std::fs::rename(&tmp, &bin)?; // atomic: a running copy keeps its old file
    }
    let unit = format!(
        "[Unit]
Description=TG Drive: Telegram drive mounted at {dir}
After=network-online.target

[Service]
Type=simple
ExecStart={bin} mount --dir {dirq}
ExecStopPost=-/usr/bin/fusermount3 -uz {dirq}
Restart=on-failure
RestartSec=10
TimeoutStopSec=20

[Install]
WantedBy=default.target
",
        dir = dir.display(),
        bin = q(&bin),
        dirq = q(dir),
    );
    // the tray icon: started with the desktop session (needs it for D-Bus), stopped with it
    let tray = format!(
        "[Unit]
Description=TG Drive tray icon
PartOf=graphical-session.target
After=graphical-session.target

[Service]
Type=simple
ExecStart={bin} tray
Restart=on-failure
RestartSec=5

[Install]
WantedBy=graphical-session.target
",
        bin = q(&bin),
    );
    let f = unit_file(UNIT);
    std::fs::create_dir_all(f.parent().unwrap())?;
    std::fs::write(&f, unit)?;
    std::fs::write(unit_file(TRAY_UNIT), tray)?;
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", "--now", UNIT])?;
    // a running service picks up a newer binary only on restart
    systemctl(&["restart", UNIT])?;
    systemctl(&["enable", TRAY_UNIT])?;
    if systemctl(&["restart", TRAY_UNIT]).is_err() {
        println!("(The tray icon starts the next time you log in to the desktop.)");
    }
    println!("Installed. The drive mounts at {} now and every time you log in.", dir.display());
    println!("Binary: {}   Service: {}", bin.display(), f.display());
    println!("Commands: tg-drive status | stop | start | logs | uninstall   (and the tray icon)");
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let _ = systemctl(&["disable", "--now", TRAY_UNIT]);
    let _ = std::fs::remove_file(unit_file(TRAY_UNIT));
    let _ = systemctl(&["disable", "--now", UNIT]);
    let _ = std::fs::remove_file(unit_file(UNIT));
    let _ = systemctl(&["daemon-reload"]);
    println!("Service removed (your login and the binary in ~/.local/bin are kept).");
    Ok(())
}

pub fn start() -> Result<()> {
    systemctl(&["start", UNIT])
}

pub fn stop() -> Result<()> {
    systemctl(&["stop", UNIT])
}

pub fn logs() -> Result<()> {
    Command::new("journalctl").args(["--user", "-u", UNIT, "-n", "50", "-f"]).status()?;
    Ok(())
}

pub fn status() -> Result<()> {
    let active = Command::new("systemctl").args(["--user", "is-active", UNIT]).output()?;
    let enabled = Command::new("systemctl").args(["--user", "is-enabled", UNIT]).output()?;
    let s = |o: &std::process::Output| String::from_utf8_lossy(&o.stdout).trim().to_string();
    let tray = Command::new("systemctl").args(["--user", "is-active", TRAY_UNIT]).output()?;
    let cfg = config::Config::load();
    println!("service:  {} ({})", s(&active), if s(&enabled).is_empty() { "not installed".into() } else { s(&enabled) });
    println!("tray:     {}", s(&tray));
    println!("account:  {}", if cfg.channel.is_some() { "signed in" } else { "not signed in (tg-drive login)" });
    if let Some(ch) = &cfg.channel {
        println!("channel:  {}", ch.title);
    }
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let ours: Vec<&str> = mounts.lines().filter(|l| l.contains(" fuse.rclone tg-drive ") || l.contains(" fuse.tg-drive tg-drive ")).filter_map(|l| l.split(' ').nth(4)).collect();
    if ours.is_empty() {
        println!("mounted:  no");
    } else {
        for m in ours {
            println!("mounted:  {}", m.replace("\\040", " "));
        }
    }
    Ok(())
}
