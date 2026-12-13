//! Where things live on disk, and the small settings file.
//!
//! - `~/.config/tg-drive/config.json`  api_id, api_hash, the storage channel
//! - `~/.local/share/tg-drive/session.json`  Telegram login (auth keys), mode 0600
//! - `~/.local/share/tg-drive/index.json`  this computer's copy of the index (+ merge base, pending list)
//! - `~/.cache/tg-drive/staging/`  files written to the drive that are not uploaded yet
//! - `~/TG-Drive`  where the drive is mounted (change with `--dir`)

use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"))
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    match std::env::var_os(var) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => home().join(fallback),
    }
}

pub fn config_dir() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join("tg-drive")
}
pub fn data_dir() -> PathBuf {
    xdg("XDG_DATA_HOME", ".local/share").join("tg-drive")
}
/// Files waiting to upload live here (`staging/`).
pub fn cache_dir() -> PathBuf {
    xdg("XDG_CACHE_HOME", ".cache").join("tg-drive")
}
pub fn config_file() -> PathBuf {
    config_dir().join("config.json")
}
pub fn session_file() -> PathBuf {
    data_dir().join("session.json")
}
pub fn index_file() -> PathBuf {
    data_dir().join("index.json")
}
pub fn default_mount_dir() -> PathBuf {
    home().join("TG-Drive")
}

/// The private channel that stores the drive (same one the Windows app uses).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ChannelRef {
    pub id: i64,
    pub hash: i64,
    pub title: String,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct Config {
    pub api_id: Option<i32>,
    pub api_hash: Option<String>,
    pub channel: Option<ChannelRef>,
}

impl Config {
    pub fn load() -> Config {
        fs::read(config_file())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        write_private(&config_file(), &serde_json::to_vec_pretty(self)?)
    }
}

/// Writes a file only this user can read (0600), atomically (temp file + rename).
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().ok_or("bad path")?;
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    let tmp = path.with_extension("tmp");
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    fs::rename(&tmp, path)?;
    Ok(())
}
