<p align="center">
  <img src="docs/logo.svg" width="112" alt="TG Drive logo">
</p>

<h1 align="center">TG Drive</h1>

<p align="center">
  <b>Your Telegram cloud storage, as a normal folder on Linux.</b><br>
  Open, stream, copy and organize files stored in Telegram from Dolphin or any file manager.
</p>

<p align="center">
  <img alt="Platform: Linux" src="https://img.shields.io/badge/platform-Linux-1E88D6">
  <img alt="Written in Rust" src="https://img.shields.io/badge/written%20in-Rust-B7410E">
  <img alt="FUSE 3" src="https://img.shields.io/badge/FUSE-3-555">
  <img alt="Works with KDE Dolphin" src="https://img.shields.io/badge/KDE-Dolphin-3BB4F2">
  <img alt="Free for personal use" src="https://img.shields.io/badge/license-free%2C%20non--commercial-2E7D32">
</p>

---

TG Drive mounts your Telegram drive at `~/TG-Drive`. Folders list instantly, files open and
stream on demand, and anything you copy in is uploaded in the background. A small tray icon shows
what is happening, and Dolphin marks each file as uploaded or still uploading.

It uses the same channel and index as the **Tele2Drive** Windows app, so you can use both on
the same account: changes made on one show up on the other.

> TG Drive is an unofficial, independent project. It is **not affiliated with Telegram**.
> Your files stay in your own Telegram account.

## Contents

- [Screenshots](#screenshots)
- [Features](#features)
- [Setup](#setup)
- [Everyday use](#everyday-use)
- [Dolphin integration](#dolphin-integration)
- [Saved Messages](#saved-messages)
- [How it stays fast](#how-it-stays-fast)
- [Troubleshooting](#troubleshooting)
- [Limitations](#limitations)
- [Development](#development)
- [Credits and license](#credits-and-license)

## Screenshots

![Dolphin showing a folder in TG Drive, with an orange sync arrow on every file that is still uploading](docs/screenshots/dolphin-uploading.png)

*Files and folders still uploading get an orange arrow; once they are safely in Telegram it turns
into a green check.*

<!--
  More screenshots go in docs/screenshots/. Take them from a demo folder with sample files, never
  from a drive with personal files in it.
  - dolphin-uploaded.png: the same folder after upload, with green checks
  - tray-menu.png: the tray icon's right-click menu
-->

## Features

**A real folder, not an app**
- Browse, open, stream, copy, create, edit, rename and delete files in any file manager or program.
- Folder listings are instant: they come from an index kept in memory, with no network.
- Videos and large files stream as you watch or read them; nothing is downloaded in full first.

**Fast, safe uploads**
- Copying in runs at disk speed: files land on your disk first and upload in the background.
- Uploads survive restarts, reboots and lost connections, and pick up where they stopped.
- Renaming and moving never re-upload anything.

**Built for the desktop**
- Starts at login as a background service: no terminal needed.
- A tray icon shows the state (mounted, uploading, offline, stopped) and offers Open, Sync now, Stop, Restart and the log.
- In Dolphin the drive appears in the sidebar, and every file and folder is marked with a green check (**uploaded**) or an orange arrow (**uploading**).

**Works with what you already have**
- Shares the drive with the Tele2Drive Windows app; edits from both sides are merged.
- Your Telegram **Saved Messages** appear as a folder too.
- Mounts even when Telegram is unreachable (from the saved index) and reconnects later.

## Setup

### 1. Install the requirements

You need **Rust 1.88 or newer** and **FUSE 3**.

| Distribution | Command |
|---|---|
| Arch, Manjaro | `sudo pacman -S rust fuse3` |
| Debian, Ubuntu | `sudo apt install fuse3 build-essential` then install Rust from [rustup.rs](https://rustup.rs) |
| Fedora | `sudo dnf install fuse3 gcc` then install Rust from [rustup.rs](https://rustup.rs) |

Package names can differ on other versions of these distributions.

### 2. Get your own Telegram API key

TG Drive signs in with your own key, so it is never shared with anyone else.

1. Open <https://my.telegram.org> and sign in with your phone number.
2. Choose **API development tools** and create an app (any name and short name will do).
3. Keep the page open: the first sign-in asks for the **api_id** and **api_hash** shown there.

### 3. Build

```bash
git clone https://github.com/lochansaroy02/tg-drive.git
cd tg-drive
cargo build --release          # creates target/release/tg-drive (about 3.5 MB)
```

### 4. Sign in

```bash
./target/release/tg-drive login           # shows a QR code in the terminal
./target/release/tg-drive login --phone   # or sign in with a code sent to you
```

To use the QR code, open Telegram on your phone and go to
**Settings > Devices > Link Desktop Device**, then scan it.

### 5. Start the drive

```bash
./target/release/tg-drive install
```

This mounts the drive at `~/TG-Drive` now and at every login, and adds the tray icon.
`install` copies the program to `~/.local/bin/tg-drive` and creates two systemd user services
(`tg-drive.service` and `tg-drive-tray.service`). The drive restarts itself 10 s after a crash.

To mount somewhere else, use `tg-drive install --dir ~/MyFolder`.

### 6. Turn on upload marks in Dolphin (optional, KDE)

Install the build tools for the plugin, then run its install script (it asks for your password once):

| Distribution | Command |
|---|---|
| Arch, Manjaro | `sudo pacman -S cmake extra-cmake-modules kio` |
| Debian, Ubuntu | `sudo apt install cmake extra-cmake-modules libkf6kio-dev qt6-base-dev` |
| Fedora | `sudo dnf install cmake extra-cmake-modules kf6-kio-devel qt6-qtbase-devel` |

```bash
dolphin-plugin/install.sh
killall dolphin        # then open Dolphin again
```

### Updating

```bash
git pull
cargo build --release
./target/release/tg-drive install      # replaces the installed copy and restarts the drive
dolphin-plugin/install.sh               # only if the plugin changed
```

### Uninstalling

```bash
tg-drive uninstall      # stops and removes both services; your files stay in Telegram
tg-drive logout         # optional: signs out and deletes the saved session
```

## Everyday use

| Command | What it does |
|---|---|
| `tg-drive status` | Is it running, is it signed in, where is it mounted |
| `tg-drive stop` / `start` | Unmount / mount again |
| `tg-drive logs` | Follow the log (uploads, syncs, problems) |
| `tg-drive mount [--dir D]` | Run in this terminal instead of in the background; Ctrl+C unmounts |
| `tg-drive tray` | Show the tray icon if you hid it |
| `tg-drive logout` | Sign out and delete the saved session |

### The tray icon

Left click opens the drive. The icon shows the state:

| Icon | Meaning |
|---|---|
| Cloud folder | Mounted and up to date |
| Sync arrows | Files are uploading |
| Offline | Telegram can't be reached; the drive still works from what is saved |
| Grey | Stopped |

Right click shows the number of files and their size, how many are uploading, the last sync and
the last problem, if any. It also has **Open drive**, **Open Saved Messages**, **Sync now**,
**Stop / Restart / Start**, **Mount at login**, **Show log** and **Hide tray icon**. A hidden icon
comes back at the next login, or right away with `systemctl --user start tg-drive-tray`.

## Dolphin integration

- **Sidebar:** the drive is listed in Dolphin's sidebar like any other mounted storage.
- **Upload marks:** with the plugin installed, a green check means a file is safely in Telegram,
  and an orange arrow means it is still uploading. A folder shows the arrow while anything inside
  it is uploading. Marks update on their own a few seconds after each upload finishes.

The marks come from an extended attribute you can also read yourself:

```bash
getfattr -n user.tgdrive.state ~/TG-Drive/some/file     # "uploaded" or "pending"
```

## Saved Messages

`~/TG-Drive/Saved Messages` shows the photos, videos, documents and music in your Telegram Saved
Messages. Stickers, GIFs, voice notes and round videos are left out. New ones appear within a
minute. Nothing is copied: the drive points at the original messages.

- Deleting a file there removes it from the drive only; the message stays in Saved Messages.
- A file copied into that folder is sent to your Saved Messages.
- Files with the same name get ` (2)`, ` (3)` and so on added.

## How it stays fast

**Reading**
- Folder listings and file sizes come from the index in memory: no network.
- The first 1 MiB of every file is kept on disk, so file type checks and thumbnails never wait
  for Telegram. It is filled after each upload and in the background while nothing is uploading.
- Reads go before uploads: while something is being read, uploads keep only one piece in flight.
- Files are fetched in 1 MiB chunks, 8 at a time, with 8 MiB read-ahead on sequential reads
  (copying, video). Recent chunks stay in a 64 MiB memory cache.
- Files you already read stay in the Linux page cache and reopen at memory speed.

**Writing**
- New and changed files are written to local disk first and upload once the program writing
  them closes them (2 files at a time). Until then they are read from disk.
- The index is saved to Telegram 3 s after the last change, merged with any changes made on
  another computer in the meantime (the same 3-way merge as the Windows app).
- The index is checked every 60 s, so changes from other computers show up on their own.
- Messages of deleted or overwritten files are removed from Telegram after the new index is saved.
- If Telegram can't be reached, uploads retry every 30 s.

Upload speed is mostly set by Telegram, which limits how fast one account can upload (free
accounts more than Premium ones). Around 1–2 MB/s per file is normal.

### Files TG Drive keeps on your computer

| Path | Contents |
|---|---|
| `~/.config/tg-drive/config.json` | API key and the channel found at sign-in |
| `~/.local/share/tg-drive/session.json` | Telegram sign-in (mode 0600: treat it like a password) |
| `~/.local/share/tg-drive/index.json` | Last copy of the index, so mounting is instant |
| `~/.local/share/tg-drive/pending.json` | Files written but not uploaded yet |
| `~/.cache/tg-drive/staging/` | Their contents, deleted once uploaded |
| `~/.cache/tg-drive/heads/` | The first 1 MiB of every file (safe to delete; it refills) |
| `~/.cache/tg-drive/status.json` | What the tray icon and the Dolphin plugin show |

## Troubleshooting

**"Transport endpoint is not connected" in `~/TG-Drive`.** The drive stopped without
unmounting. Run `tg-drive start`; it clears the old mount by itself. By hand:
`fusermount3 -uz ~/TG-Drive`.

**The drive is slow to mount after a restart.** If Telegram is slow to answer, mounting can take
up to a minute. `tg-drive logs` shows what it is doing.

**No upload marks in Dolphin.** Check the plugin is installed (run `dolphin-plugin/install.sh`
again), then close every Dolphin window with `killall dolphin` and open it again.

**Uploads look stuck.** `tg-drive status` and `tg-drive logs` show what is uploading. Files still
waiting stay in `~/.cache/tg-drive/staging/` and upload at the next start; don't delete that folder.

## Limitations

- Files encrypted by the Windows app open with "Permission denied" for now.
- New uploads are not encrypted, and a new top-level folder does not get its own channel.
  Files put in a folder that already has a channel go to that channel.
- Cutting an uploaded file to a size other than 0 (`truncate -s 100 file`) is not supported.
- Messages are only deleted from the main channel, not from folder channels or Saved Messages.

## Development

```bash
cargo test                                                   # index, merge, and real FUSE mounts on a fake Telegram
cargo test --release -- --ignored --nocapture throughput     # read speed with simulated latency
```

| Path | What is there |
|---|---|
| `src/fs.rs` | The FUSE filesystem the file manager talks to |
| `src/drive.rs` | Uploads, the index, syncing with Telegram |
| `src/tg.rs` | Telegram connection, sign-in, reading and uploading |
| `src/heads.rs` | The on-disk cache of each file's first 1 MiB |
| `src/tray.rs` | The tray icon |
| `src/service.rs` | `install`, `status` and the systemd services |
| `dolphin-plugin/` | The Dolphin upload-marks plugin (C++, KDE Frameworks 6) |

## Credits and license

TG Drive is a Rust rewrite for Linux of **Tele2Drive**, an English fork of **Xerife TeleDisco**.
**Created by Xerife Tech** ([youtube.com/@xerifetech](https://youtube.com/@xerifetech)).
The original Windows/Electron code is in this repository's git history.

TG Drive is **free to use**, at home or at work, on as many computers as you like. You may not
sell it or charge for it, and modified versions must not be passed off as the original. See
[`LICENSE`](LICENSE) for the full terms; the Portuguese text in [`LICENCA.txt`](LICENCA.txt) is
the authoritative version.

It is provided as is, without warranty. Keep a copy of anything irreplaceable in more than one place.
