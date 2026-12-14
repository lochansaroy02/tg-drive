//! tg-drive: your Telegram drive (the Tele2Drive channel) as a folder on Linux.
//!
//!   tg-drive login [--phone]   sign in (QR code by default)
//!   tg-drive mount [--dir D]   mount the drive (default ~/TG-Drive), Ctrl+C to unmount
//!   tg-drive logout            sign out and forget the session
//!   tg-drive install           run in the background: mounted at every login (systemd user service)

mod config;
mod drive;
mod fs;
mod heads;
mod index;
mod merge;
mod service;
mod session;
mod tg;
mod tray;
#[cfg(test)]
mod tests_e2e;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use config::{Config, Result};

const USAGE: &str = "tg-drive — your Telegram drive as a folder

Usage:
  tg-drive login [--phone]   sign in (QR code by default, --phone for code by SMS/Telegram)
  tg-drive mount [--dir D]   mount the drive at D (default ~/TG-Drive); Ctrl+C unmounts
  tg-drive logout            sign out and delete the saved session

Background service (mounted at every login, no terminal needed):
  tg-drive install [--dir D] set up and start it (copies itself to ~/.local/bin)
  tg-drive status            is it running, where is it mounted
  tg-drive stop | start      unmount / mount again
  tg-drive logs              follow its log
  tg-drive tray              show the tray icon (install starts it with the desktop)
  tg-drive uninstall         remove the service
";

fn ask(q: &str) -> String {
    print!("{q}");
    let _ = std::io::stdout().flush();
    let mut s = String::new();
    let _ = std::io::stdin().read_line(&mut s);
    s.trim().to_string()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().expect("tokio runtime");
    let r = match args.first().map(String::as_str) {
        Some("login") => rt.block_on(login(args.iter().any(|a| a == "--phone"))),
        Some("mount") => {
            let dir = args.iter().position(|a| a == "--dir").and_then(|i| args.get(i + 1)).map(PathBuf::from);
            mount(&rt, dir.unwrap_or_else(config::default_mount_dir))
        }
        Some("logout") => rt.block_on(logout()),
        Some("install") => {
            let dir = args.iter().position(|a| a == "--dir").and_then(|i| args.get(i + 1)).map(PathBuf::from);
            service::install(&dir.unwrap_or_else(config::default_mount_dir))
        }
        Some("uninstall") => service::uninstall(),
        Some("start") => service::start(),
        Some("stop") => service::stop(),
        Some("status") => service::status(),
        Some("logs") => service::logs(),
        Some("tray") => rt.block_on(tray::run_tray()),
        _ => {
            print!("{USAGE}");
            return;
        }
    };
    if let Err(e) = r {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
    // don't wait for background network tasks
    rt.shutdown_timeout(Duration::from_millis(200));
}

fn api_key(cfg: &mut Config) -> Result<(i32, String)> {
    if let (Some(id), Some(hash)) = (cfg.api_id, cfg.api_hash.clone()) {
        return Ok((id, hash));
    }
    println!("Telegram app key needed. Create one at https://my.telegram.org > API development tools.");
    let id: i32 = ask("api_id: ").parse().map_err(|_| "api_id must be a number")?;
    let hash = ask("api_hash: ");
    if hash.len() != 32 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("api_hash must be 32 hex characters".into());
    }
    cfg.api_id = Some(id);
    cfg.api_hash = Some(hash.clone());
    cfg.save()?;
    Ok((id, hash))
}

async fn login(phone: bool) -> Result<()> {
    let mut cfg = Config::load();
    let (api_id, api_hash) = api_key(&mut cfg)?;
    let tg = tg::connect(api_id).await;
    if tg.is_authorized().await? {
        println!("Already signed in as {}.", tg.me().await?);
    } else if phone {
        let number = ask("Phone number with country code (e.g. +91 98765 43210): ");
        tg.login_phone(&api_hash, &number.replace(' ', ""), ask).await?;
    } else {
        tg.login_qr(&api_hash).await?;
    }
    println!("Signed in as {}.", tg.me().await?);
    print!("Looking for your Tele2Drive channel... ");
    let _ = std::io::stdout().flush();
    let ch = tg.find_channel().await?;
    println!("found \"{}\".", ch.title);
    cfg.channel = Some(ch);
    cfg.save()?;
    println!("Done. Mount it with: tg-drive mount");
    Ok(())
}

async fn logout() -> Result<()> {
    let mut cfg = Config::load();
    if let Some(id) = cfg.api_id {
        let tg = tg::connect(id).await;
        tg.logout().await;
    }
    cfg.channel = None;
    cfg.save()?;
    let _ = std::fs::remove_file(config::index_file());
    println!("Signed out.");
    Ok(())
}

// ---------------- mount ----------------

fn is_mounted(dir: &Path) -> bool {
    // resolve the parent only: stat on a dead mount itself fails
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else { return false };
    let Ok(want) = parent.canonicalize().map(|p| p.join(name)) else { return false };
    let want = want.to_string_lossy().replace(' ', "\\040");
    std::fs::read_to_string("/proc/self/mountinfo").is_ok_and(|t| t.lines().any(|l| l.split(' ').nth(4) == Some(want.as_str())))
}

fn fusermount_unmount(dir: &Path) {
    for bin in ["fusermount3", "fusermount"] {
        if std::process::Command::new(bin).arg("-uz").arg(dir).status().is_ok_and(|s| s.success()) {
            return;
        }
    }
}

fn mount(rt: &tokio::runtime::Runtime, dir: PathBuf) -> Result<()> {
    let cfg = Config::load();
    let (Some(api_id), Some(_)) = (cfg.api_id, cfg.api_hash.as_ref()) else { return Err("not set up yet: run `tg-drive login` first".into()) };
    let channel = cfg.channel.clone().ok_or("no channel yet: run `tg-drive login` first")?;

    let tg = Arc::new(rt.block_on(tg::connect(api_id)));
    *tg.channel.write().unwrap() = Some(channel);
    // offline (e.g. at boot before Wi-Fi): mount from the saved index and connect later
    let online = match rt.block_on(async { tokio::time::timeout(Duration::from_secs(15), tg.is_authorized()).await }) {
        Ok(Ok(true)) => true,
        Ok(Ok(false)) => return Err("signed out: run `tg-drive login` again".into()),
        Ok(Err(e)) => { eprintln!("Telegram not reachable ({e}); mounting from the saved index."); false }
        Err(_) => { eprintln!("Telegram not reachable (timeout); mounting from the saved index."); false }
    };
    rt.block_on(tg.drain_updates());

    let drive = drive::Drive::open(Arc::clone(&tg), config::data_dir(), config::cache_dir().join("staging"));
    if online {
        // bring in what changed elsewhere before showing the drive
        if let Err(e) = rt.block_on(drive.sync_now()) {
            eprintln!("Could not read the index from Telegram: {e}");
        }
    }
    {
        let t = drive.tree.lock().unwrap();
        let (files, bytes) = t.stats();
        println!("Index rev {}: {files} files, {:.1} GB", t.rev, bytes as f64 / 1e9);
    }
    let pending = drive.pending_count();
    if pending > 0 {
        println!("{pending} file(s) still to upload: resuming.");
    }
    {
        let _g = rt.enter();
        drive.start();
    }

    if is_mounted(&dir) {
        // a dead mount left by a crash answers "Transport endpoint is not connected": clear it.
        // A live one belongs to someone else (e.g. the Electron app): leave it alone.
        match std::fs::metadata(&dir) {
            Err(e) if e.raw_os_error() == Some(libc::ENOTCONN) => fusermount_unmount(&dir),
            _ => return Err(format!("{} is already mounted (is another tg-drive running?). Unmount it first: fusermount3 -u {}", dir.display(), dir.display()).into()),
        }
    }
    std::fs::create_dir_all(&dir)?;
    let mut fcfg = fuser::Config::default();
    fcfg.mount_options = vec![
        fuser::MountOption::FSName("tg-drive".into()),
        // KDE (Solid) lists only known FUSE types under Dolphin's "Devices"; "rclone" is the one
        // that fits a cloud drive. The source name "tg-drive" is what identifies our mount.
        fuser::MountOption::Subtype("rclone".into()),
        fuser::MountOption::DefaultPermissions,
        fuser::MountOption::NoAtime,
    ];
    fcfg.n_threads = Some(4);
    let fs = fs::DriveFs::new(Arc::clone(&drive), rt.handle().clone());
    let session = fuser::spawn_mount(fs, &dir, &fcfg)?;
    println!("Mounted at {}. Press Ctrl+C to unmount.", dir.display());

    rt.block_on(async {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        let mut usr1 = signal(SignalKind::user_defined1())?; // "Sync now" from the tray
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.tick().await;
        let status_file = config::cache_dir().join("status.json");
        let mut last_status = String::new();
        loop {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => break,
                _ = term.recv() => break,
                _ = usr1.recv() => drive.sync_soon(),
                _ = tick.tick() => {
                    if !is_mounted(&dir) { println!("Unmounted from outside."); break }
                    let st = drive.status_json(&dir).to_string();
                    if st != last_status {
                        let _ = config::write_private(&status_file, st.as_bytes());
                        last_status = st;
                    }
                }
            }
        }
        Ok::<_, std::io::Error>(())
    })?;
    println!("Unmounting...");
    drop(session); // unmounts
    if is_mounted(&dir) {
        fusermount_unmount(&dir);
    }
    // save the last changes to the channel; files not uploaded yet resume next time
    match rt.block_on(async { tokio::time::timeout(Duration::from_secs(20), drive.sync_now()).await }) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => eprintln!("Could not save the index to Telegram: {e} (it will be saved next time)"),
        Err(_) => eprintln!("Saving the index timed out (it will be saved next time)"),
    }
    let left = drive.pending_count();
    if left > 0 {
        println!("{left} file(s) not uploaded yet: they stay in {} and upload next time.", config::cache_dir().join("staging").display());
    }
    Ok(())
}
