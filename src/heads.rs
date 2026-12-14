//! The first 1 MiB of every file, kept on this disk (`~/.cache/tg-drive/heads/`).
//!
//! File managers read the start of files to find their type and draw thumbnails. Fetched from
//! Telegram that takes seconds per file and Dolphin waits for it; from this cache it is instant.
//! Filled when a file is uploaded (copied from the local file), when a file is first read, and in
//! the background for files already on Telegram (see `Drive::start`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::index::{ChatRef, Part};
use crate::tg::CHUNK;

pub struct Heads {
    dir: PathBuf,
}

/// File name for a part's head: "<chat kind>_<chat id>_<message id>", "c_<message id>" for the drive channel.
fn name_of(chat: &Option<ChatRef>, msg_id: i32) -> String {
    match chat {
        Some(c) => format!("{}_{}_{msg_id}", c.kind, c.id),
        None => format!("c_{msg_id}"),
    }
}

/// How many bytes a part's head holds: its first chunk.
pub fn head_len(part: &Part) -> usize {
    (part.size as usize).min(CHUNK)
}

impl Heads {
    pub fn new(dir: PathBuf) -> Self {
        std::fs::create_dir_all(&dir).ok();
        Heads { dir }
    }

    fn path(&self, part: &Part) -> PathBuf {
        self.dir.join(name_of(&part.chat, part.msg_id))
    }

    pub fn has(&self, part: &Part) -> bool {
        std::fs::metadata(self.path(part)).is_ok_and(|m| m.len() as usize == head_len(part))
    }

    /// The head of a part, if kept and complete.
    pub fn get(&self, part: &Part) -> Option<Vec<u8>> {
        let b = std::fs::read(self.path(part)).ok()?;
        (b.len() == head_len(part)).then_some(b)
    }

    /// Keeps the head of a part (`bytes` is its first chunk). Encrypted parts are left out.
    pub fn put(&self, part: &Part, bytes: &[u8]) {
        if part.cx.is_some() || bytes.len() != head_len(part) {
            return;
        }
        let path = self.path(part);
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, bytes).is_ok() && std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    /// Keeps the head of a part just uploaded from `file`, where the part starts at `offset`.
    pub fn put_from_file(&self, part: &Part, file: &Path, offset: u64) {
        use std::os::unix::fs::FileExt;
        let mut b = vec![0u8; head_len(part)];
        if std::fs::File::open(file).and_then(|f| f.read_exact_at(&mut b, offset)).is_ok() {
            self.put(part, &b);
        }
    }

    /// Deletes the heads of messages no file uses any more.
    pub fn prune(&self, used: &HashSet<(Option<ChatRef>, i32)>) -> usize {
        let keep: HashSet<String> = used.iter().map(|(c, m)| name_of(c, *m)).collect();
        let mut removed = 0;
        for e in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !keep.contains(&name) && std::fs::remove_file(e.path()).is_ok() {
                removed += 1;
            }
        }
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(msg_id: i32, size: u64) -> Part {
        Part { msg_id, size, chat: None, cx: None }
    }

    #[test]
    fn keeps_complete_heads_and_prunes_unused() {
        let dir = std::env::temp_dir().join(format!("tgd-heads-{}", std::process::id()));
        let h = Heads::new(dir.clone());
        let small = part(1, 10);
        let big = part(2, 5 * CHUNK as u64);
        h.put(&small, b"0123456789");
        h.put(&big, &vec![7u8; 100]); // wrong length: ignored
        assert_eq!(h.get(&small).as_deref(), Some(&b"0123456789"[..]));
        assert!(h.get(&big).is_none());
        h.put(&big, &vec![7u8; CHUNK]);
        assert!(h.has(&big));
        let used: HashSet<_> = [small.tag()].into_iter().collect();
        assert_eq!(h.prune(&used), 1);
        assert!(h.has(&small) && !h.has(&big));
        std::fs::remove_dir_all(dir).ok();
    }
}
