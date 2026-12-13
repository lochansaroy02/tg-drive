# tg-drive (Linux)

Mounts your Telegram drive (the channel the Tele2Drive Windows app uses) as a folder (default `~/TG-Drive`) that opens in
Dolphin or any file manager. It uses the same channel and index as the Windows app, so both can
be used on the same account.

A Rust rewrite for Linux of Tele2Drive, an English fork of "Xerife TeleDisco" created by
Xerife Tech (youtube.com/@xerifetech). See `LICENSE`. The original Windows/Electron code is in
this repository's git history (before the switch to Rust).

You can browse, open and stream files, and copy, create, edit, rename and delete them. Changes made
here show up in the Windows app and the other way round.

## Build

Needs Rust and `fuse3` (`sudo pacman -S rust fuse3`).

```bash
cargo build --release          # -> target/release/tg-drive (about 3.5 MB)
```

## Use

```bash
tg-drive login               # QR code: Telegram > Settings > Devices > Link Desktop Device
tg-drive login --phone       # or sign in with a code instead
tg-drive mount               # mounts at ~/TG-Drive; Ctrl+C unmounts
tg-drive mount --dir ~/TG    # somewhere else
tg-drive logout
```

## Run in the background (recommended)

```bash
tg-drive install             # mounts ~/TG-Drive now and at every login; no terminal needed
tg-drive status              # running? where is it mounted?
tg-drive stop / start        # unmount / mount again
tg-drive logs                # follow the log
tg-drive uninstall           # remove the services (drive and tray icon)
```

`install` copies the binary to `~/.local/bin/tg-drive` and creates a systemd user service
(`~/.config/systemd/user/tg-drive.service`). It restarts itself 10 s after a crash, and if
Telegram is unreachable at startup it mounts from the saved index and connects later.
After rebuilding, run `install` again to update the installed copy.

## Tray icon

`install` also adds a tray icon (`tg-drive-tray.service`, started with the desktop session).
Left click opens the drive. The icon shows the state: cloud folder = mounted, sync arrows =
uploading, offline = Telegram unreachable, grey = stopped. Right click:

- status: files and size, files uploading, last sync, the last problem if any
- Open drive / Open Saved Messages
- Sync now (check Telegram and save right away instead of within a minute)
- Stop / Restart / Start the drive
- Mount at login (on/off)
- Show log (in a terminal)
- Hide tray icon (it comes back at the next login; `systemctl --user start tg-drive-tray` brings it back now)

The first `login` asks for your own `api_id` / `api_hash` from <https://my.telegram.org>
(*API development tools*).

Files on disk:

| | |
|---|---|
| `~/.config/tg-drive/config.json` | api key and the channel found at login |
| `~/.local/share/tg-drive/session.json` | Telegram login (mode 0600: treat it like a password) |
| `~/.local/share/tg-drive/index.json` | last copy of the index, so mounting is instant |
| `~/.local/share/tg-drive/pending.json` | files written but not uploaded yet |
| `~/.cache/tg-drive/staging/` | their contents, deleted once uploaded |
| `~/.cache/tg-drive/status.json` | what the tray icon shows |

## How it reads fast

- Folder listings and file sizes come from the index in memory: no network.
- Files are fetched in 1 MiB chunks, 8 at a time, with 8 MiB read-ahead on sequential reads
  (copying, video). Recent chunks stay in a 64 MiB memory cache.
- Files you already read stay in the Linux page cache and reopen at RAM speed.
- The index is re-checked every 60 s, so changes from other computers show up on their own.

## Saved Messages

`~/TG-Drive/Saved Messages` shows the photos, videos, documents and music in your Telegram
Saved Messages (stickers, GIFs, voice notes and round videos are left out). New ones appear
within a minute. Nothing is copied: the drive points at the original messages.

- Deleting a file there removes it from the drive only; the message stays in Saved Messages.
- A file copied into that folder is sent to your Saved Messages.
- Files with the same name get ` (2)`, ` (3)`, ... added.

## How it writes fast

- A new or changed file is written to local disk first, so copying in runs at disk speed.
  It uploads in the background once the program writing it closes it (2 files at a time,
  8 pieces each). Until then it is read from disk.
- Rename and move only change the index: nothing is uploaded again.
- The index is saved to Telegram 3 s after the last change, merged with any changes another
  computer made in the meantime (same 3-way merge as the Windows app).
- Messages of deleted or overwritten files are removed from Telegram after the new index is saved.
- If Telegram is unreachable, uploads retry every 30 s. Files still waiting survive a restart
  or reboot (`tg-drive status` / `logs` show progress).

## Not yet

- Files encrypted by the Windows app open with "Permission denied" (stage 4).
- New uploads are not encrypted, and a new top folder does not get its own channel (stage 4).
  Files put in a folder that already has a channel go to that channel.
- Cutting an uploaded file to a size other than 0 (`truncate -s 100 file`) is not supported.
- Messages are only deleted from the main channel, not from folder channels or Saved Messages.

## Tests

```bash
cargo test                                            # index, merge, and real FUSE mounts on a fake Telegram
cargo test --release -- --ignored --nocapture throughput   # read speed with simulated latency
```

## Upload marks in Dolphin

`dolphin-plugin/` adds marks to the files in the drive: a green check when a file is on
Telegram, sync arrows while it is still uploading (a folder shows arrows while anything in it
is). Install it once with `dolphin-plugin/install.sh`, then restart Dolphin. The marks update
by themselves within a few seconds of an upload finishing.

It reads the extended attribute `user.tgdrive.state` (`uploaded` or `pending`), which you can
also check by hand: `getfattr -n user.tgdrive.state ~/TG-Drive/some/file`.
