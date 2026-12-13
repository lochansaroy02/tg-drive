//! The tray icon (freedesktop StatusNotifierItem, as KDE Plasma and most desktops show it).
//! It does not touch Telegram: it reads the status file the drive service writes every 2 s,
//! asks systemd whether the service runs, and drives it with `systemctl --user`.

use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use ksni::menu::{CheckmarkItem, StandardItem, SubMenu};
use ksni::{MenuItem, ToolTip, TrayMethods};
use serde_json::Value;

use crate::config::{self, Result};
use crate::service::UNIT;

#[derive(Clone, Default, PartialEq)]
struct State {
    /// systemd ActiveState: active, activating, deactivating, inactive, failed
    active: String,
    /// starts at login
    enabled: bool,
    /// the drive's status.json (Null when it never ran)
    status: Value,
}

impl State {
    fn read() -> State {
        let out = Command::new("systemctl").args(["--user", "show", UNIT, "-p", "ActiveState", "-p", "UnitFileState", "--value"]).output();
        let text = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        let mut lines = text.lines();
        let active = lines.next().unwrap_or("").trim().to_string();
        let enabled = lines.next().unwrap_or("").trim() == "enabled";
        let status = std::fs::read(config::cache_dir().join("status.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
        State { active, enabled, status }
    }

    fn running(&self) -> bool {
        self.active == "active"
    }

    fn dir(&self) -> PathBuf {
        self.status["dir"].as_str().map(PathBuf::from).unwrap_or_else(config::default_mount_dir)
    }

    fn pending(&self) -> u64 {
        if self.running() { self.status["pending"].as_u64().unwrap_or(0) } else { 0 }
    }

    fn error(&self) -> Option<&str> {
        if self.running() { self.status["error"].as_str() } else { None }
    }

    /// One line for the menu header and the tooltip.
    fn summary(&self) -> String {
        match self.active.as_str() {
            "active" => {
                let files = self.status["files"].as_u64().unwrap_or(0);
                let gb = self.status["bytes"].as_u64().unwrap_or(0) as f64 / 1e9;
                format!("Mounted · {files} files · {gb:.1} GB")
            }
            "activating" => "Starting...".into(),
            "deactivating" => "Stopping...".into(),
            "failed" => "Stopped after an error (see the log)".into(),
            "" => "Not installed (run: tg-drive install)".into(),
            _ => "Stopped".into(),
        }
    }
}

struct Tray {
    s: State,
}

/// Runs a command without blocking the tray (and reaps it when it ends).
fn run(cmd: &str, args: &[&str]) {
    let mut c = Command::new(cmd);
    c.args(args);
    std::thread::spawn(move || {
        let _ = c.status();
    });
}

fn systemctl(args: &[&str]) {
    let mut all = vec!["--user"];
    all.extend_from_slice(args);
    run("systemctl", &all);
}

fn open(p: PathBuf) {
    let s = p.to_string_lossy().into_owned();
    run("xdg-open", &[&s]);
}

/// The log in a terminal window: the desktop's own terminal if we can find one.
fn show_log() {
    let follow = ["journalctl", "--user", "-u", UNIT, "-n", "200", "-f"];
    for (term, flag) in [("konsole", "-e"), ("gnome-terminal", "--"), ("xfce4-terminal", "-x"), ("kitty", "--"), ("alacritty", "-e"), ("xterm", "-e")] {
        if Command::new("sh").args(["-c", &format!("command -v {term}")]).output().is_ok_and(|o| o.status.success()) {
            let mut args = vec![flag];
            args.extend_from_slice(&follow);
            run(term, &args);
            return;
        }
    }
}

fn item(label: impl Into<String>, icon: &str, enabled: bool, activate: impl Fn(&mut Tray) + Send + Sync + 'static) -> MenuItem<Tray> {
    StandardItem { label: label.into(), icon_name: icon.into(), enabled, activate: Box::new(activate), ..Default::default() }.into()
}

fn info(label: impl Into<String>) -> MenuItem<Tray> {
    StandardItem { label: label.into(), enabled: false, ..Default::default() }.into()
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "tg-drive".into()
    }

    fn title(&self) -> String {
        "TG Drive".into()
    }

    fn icon_name(&self) -> String {
        match self.s.active.as_str() {
            "active" if self.s.pending() > 0 => "folder-sync",
            "active" if self.s.error().is_some() => "state-offline",
            "active" => "folder-cloud",
            "activating" | "deactivating" => "folder-sync",
            "failed" => "dialog-error",
            _ => "folder-grey",
        }
        .into()
    }

    fn tool_tip(&self) -> ToolTip {
        let mut lines = vec![self.s.summary()];
        if self.s.running() {
            lines.push(self.s.dir().display().to_string());
        }
        match self.s.pending() {
            0 => {}
            1 => lines.push("Uploading 1 file".into()),
            n => lines.push(format!("Uploading {n} files")),
        }
        if let Some(e) = self.s.error() {
            lines.push(format!("Problem: {e}"));
        }
        ToolTip { title: "TG Drive".into(), description: lines.join("\n"), icon_name: self.icon_name(), ..Default::default() }
    }

    /// Left click opens the drive.
    fn activate(&mut self, _x: i32, _y: i32) {
        if self.s.running() {
            open(self.s.dir());
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let s = &self.s;
        let running = s.running();
        let mut m = vec![info(s.summary())];
        if let Some(e) = s.error() {
            let short: String = e.chars().take(80).collect();
            m.push(info(format!("Problem: {short}")));
        }
        let pending = s.pending();
        if pending > 0 {
            let mut list: Vec<MenuItem<Self>> = s.status["pending_paths"].as_array().into_iter().flatten().filter_map(|p| p.as_str()).map(info).collect();
            let shown = list.len() as u64;
            if pending > shown {
                list.push(info(format!("...and {} more", pending - shown)));
            }
            m.push(SubMenu { label: format!("Uploading {pending} file(s)"), icon_name: "cloud-upload".into(), submenu: list, ..Default::default() }.into());
        }
        if let Some(ms) = s.status["last_sync_ms"].as_i64().filter(|&ms| running && ms > 0) {
            let ago = (crate::index::now_ms() - ms).max(0) / 1000;
            let when = if ago < 60 { "just now".to_string() } else if ago < 3600 { format!("{} min ago", ago / 60) } else { format!("{} h ago", ago / 3600) };
            m.push(info(format!("Last synced {when}")));
        }
        m.push(MenuItem::Separator);

        let dir = s.dir();
        let saved = dir.join(crate::index::SAVED_DIR);
        m.push(item("Open drive", "folder-open", running, move |_| open(dir.clone())));
        m.push(item("Open Saved Messages", "mail-folder-inbox", running, move |_| open(saved.clone())));
        m.push(item("Sync now", "view-refresh", running, |_| systemctl(&["kill", "--kill-whom=main", "-s", "USR1", UNIT])));
        m.push(MenuItem::Separator);

        if running || s.active == "activating" {
            m.push(item("Stop drive (unmount)", "media-playback-stop", true, |_| systemctl(&["stop", UNIT])));
            m.push(item("Restart drive", "system-reboot", true, |_| systemctl(&["restart", UNIT])));
        } else {
            m.push(item("Start drive (mount)", "media-playback-start", !s.active.is_empty(), |_| systemctl(&["start", UNIT])));
        }
        m.push(
            CheckmarkItem {
                label: "Mount at login".into(),
                checked: s.enabled,
                enabled: !s.active.is_empty(),
                activate: Box::new(|t: &mut Tray| {
                    t.s.enabled = !t.s.enabled;
                    systemctl(&[if t.s.enabled { "enable" } else { "disable" }, UNIT]);
                }),
                ..Default::default()
            }
            .into(),
        );
        m.push(item("Show log", "utilities-terminal", true, |_| show_log()));
        m.push(MenuItem::Separator);
        m.push(item("Hide tray icon", "application-exit", true, |_| std::process::exit(0)));
        m
    }
}

/// `tg-drive tray`: shows the icon until the desktop session ends.
pub async fn run_tray() -> Result<()> {
    let mut last = State::read();
    let handle = Tray { s: last.clone() }.spawn().await.map_err(|e| format!("could not show the tray icon (is a desktop session running?): {e}"))?;
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let now = tokio::task::spawn_blocking(State::read).await.unwrap_or_default();
        if now != last {
            last = now.clone();
            if handle.update(|t| t.s = now).await.is_none() {
                return Ok(()); // the tray service went away
            }
        }
    }
}
