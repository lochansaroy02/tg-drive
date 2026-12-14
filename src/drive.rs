//! The drive's state and its background work:
//! - new and changed files are kept on this disk (`staging`) and uploaded in the background;
//! - the list of files still to upload is saved, so uploads resume after a restart or crash;
//! - the index is saved to the channel a few seconds after changes, after merging whatever
//!   another computer saved meanwhile (same rules as the Windows app);
//! - messages of deleted files are removed from Telegram once the new index is saved.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};

use crate::config::{Result, write_private};
use crate::index::{ChannelAction, ChatRef, Freed, Part, Pending, Tree};
use crate::merge;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// An index message: its id and its JSON bytes.
pub type IndexMsg = (i32, Vec<u8>);

/// Telegram, as the drive needs it (faked in tests).
pub trait Remote: Send + Sync + 'static {
    fn chunk<'a>(&'a self, part: &'a Part, idx: u64) -> BoxFut<'a, Result<Vec<u8>>>;
    fn upload<'a>(&'a self, file: &'a Path, offset: u64, len: u64, name: &'a str, caption: &'a str, chat: Option<&'a ChatRef>) -> BoxFut<'a, Result<i32>>;
    fn delete<'a>(&'a self, chat: Option<&'a ChatRef>, ids: &'a [i32]) -> BoxFut<'a, Result<()>>;
    fn latest_index(&self, known: Option<i32>) -> BoxFut<'_, Result<Option<IndexMsg>>>;
    fn save_index<'a>(&'a self, json: &'a [u8], rev: u64) -> BoxFut<'a, Result<i32>>;
    fn rename_channel<'a>(&'a self, id: i64, hash: i64, title: &'a str) -> BoxFut<'a, Result<()>>;
    /// Files in Saved Messages newer than message `after`.
    fn saved_files(&self, after: i32) -> BoxFut<'_, Result<Vec<SavedFile>>>;
}

/// A photo, video, document or song found in Saved Messages.
#[derive(Clone, Debug)]
pub struct SavedFile {
    pub msg_id: i32,
    pub name: String,
    pub size: u64,
    pub date_ms: i64,
    /// sent by this app (a file written into the drive's Saved Messages folder)
    pub ours: bool,
}

impl Remote for crate::tg::Tg {
    fn chunk<'a>(&'a self, part: &'a Part, idx: u64) -> BoxFut<'a, Result<Vec<u8>>> {
        Box::pin(crate::tg::Tg::chunk(self, part, idx))
    }
    fn upload<'a>(&'a self, file: &'a Path, offset: u64, len: u64, name: &'a str, caption: &'a str, chat: Option<&'a ChatRef>) -> BoxFut<'a, Result<i32>> {
        Box::pin(crate::tg::Tg::upload(self, file, offset, len, name, caption, chat))
    }
    fn delete<'a>(&'a self, chat: Option<&'a ChatRef>, ids: &'a [i32]) -> BoxFut<'a, Result<()>> {
        Box::pin(crate::tg::Tg::delete(self, chat, ids))
    }
    fn latest_index(&self, known: Option<i32>) -> BoxFut<'_, Result<Option<IndexMsg>>> {
        Box::pin(crate::tg::Tg::latest_index(self, known))
    }
    fn save_index<'a>(&'a self, json: &'a [u8], rev: u64) -> BoxFut<'a, Result<i32>> {
        Box::pin(crate::tg::Tg::save_index(self, json, rev))
    }
    fn rename_channel<'a>(&'a self, id: i64, hash: i64, title: &'a str) -> BoxFut<'a, Result<()>> {
        Box::pin(crate::tg::Tg::rename_channel(self, id, hash, title))
    }
    fn saved_files(&self, after: i32) -> BoxFut<'_, Result<Vec<SavedFile>>> {
        Box::pin(crate::tg::Tg::saved_files(self, after))
    }
}

/// Files above this become several messages (Telegram's limit is 2 GB per file).
pub const PART_SIZE: u64 = 1900 * 1024 * 1024;
const SAVE_DELAY: Duration = Duration::from_secs(3);
const CHECK_EVERY: Duration = Duration::from_secs(60);
const RETRY_AFTER: Duration = Duration::from_secs(30);
const FILES_AT_ONCE: usize = 2;

struct SyncState {
    /// message id of the newest index we know of in the channel
    known: Option<i32>,
    /// that index (the "base" of the 3-way merge)
    base: Option<Value>,
    /// tree.rev when the channel last had our full state
    saved_rev: u64,
}

pub struct Drive<R: Remote> {
    pub tree: Mutex<Tree>,
    pub remote: Arc<R>,
    /// the first 1 MiB of each file, on this disk (src/heads.rs)
    pub heads: Arc<crate::heads::Heads>,
    data_dir: PathBuf,
    staging_dir: PathBuf,
    next_pending: AtomicU64,
    sync: tokio::sync::Mutex<SyncState>,
    dirty: Notify,
    upload_tx: mpsc::UnboundedSender<u64>,
    upload_rx: Mutex<Option<mpsc::UnboundedReceiver<u64>>>,
    queued: Mutex<HashSet<u64>>,
    /// inode -> number of open write handles (an upload waits until the file is closed)
    writers: Mutex<HashMap<u64, u32>>,
    orphans: Mutex<Vec<Part>>,
    /// when the index was last checked/saved without error (ms), and the last problem since
    last_sync_ms: AtomicI64,
    last_error: Mutex<Option<String>>,
    pub log: Box<dyn Fn(String) + Send + Sync>,
}

fn read_json(p: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(p).ok()?).ok()
}

impl<R: Remote> Drive<R> {
    /// Loads the local state: last index, merge base, files still to upload.
    pub fn open(remote: Arc<R>, data_dir: PathBuf, staging_dir: PathBuf) -> Arc<Self> {
        std::fs::create_dir_all(&staging_dir).ok();
        let local = read_json(&data_dir.join("index.json"));
        let known = std::fs::read_to_string(data_dir.join("index.id")).ok().and_then(|s| s.trim().parse().ok());
        // stage 1 kept only the channel's index: that is also the merge base
        let base = read_json(&data_dir.join("index-base.json")).or_else(|| local.clone());
        let mut tree = local.as_ref().map(|v| Tree::from_json(v, None)).unwrap_or_else(|| Tree::from_json(&json!({}), None));
        let saved_rev = if local == base { tree.rev } else { 0 };
        let mut max_id = 0;
        for e in read_json(&data_dir.join("pending.json")).and_then(|v| v.as_array().cloned()).unwrap_or_default() {
            let (Some(id), Some(path), Some(staging)) = (e["id"].as_u64(), e["path"].as_str(), e["staging"].as_str()) else { continue };
            let staging = PathBuf::from(staging);
            let Ok(meta) = std::fs::metadata(&staging) else { continue };
            let old_parts = e["old_parts"].as_array().map(|a| a.iter().filter_map(part_from_json).collect()).unwrap_or_default();
            tree.restore_pending(path, Pending { id, staging, version: 0, old_parts }, meta.len());
            max_id = max_id.max(id);
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let d = Arc::new(Drive {
            tree: Mutex::new(tree),
            remote,
            heads: Arc::new(crate::heads::Heads::new(staging_dir.with_file_name("heads"))),
            data_dir,
            staging_dir,
            next_pending: AtomicU64::new(max_id + 1),
            sync: tokio::sync::Mutex::new(SyncState { known, base, saved_rev }),
            dirty: Notify::new(),
            upload_tx: tx,
            upload_rx: Mutex::new(Some(rx)),
            queued: Mutex::new(HashSet::new()),
            writers: Mutex::new(HashMap::new()),
            orphans: Mutex::new(vec![]),
            last_sync_ms: AtomicI64::new(0),
            last_error: Mutex::new(None),
            log: Box::new(|s| println!("{s}")),
        });
        let ids: Vec<u64> = d.tree.lock().unwrap().pending().into_iter().map(|(_, p, _)| p.id).collect();
        for id in ids {
            d.queue_upload(id);
        }
        d
    }

    /// Fetches the first 1 MiB of files that are on Telegram but not in the head cache yet, one
    /// at a time, and deletes heads no file uses. Stops while files are uploading, so it never
    /// slows an upload down (reads go before uploads, see tg.rs).
    async fn fill_heads(self: &Arc<Self>) {
        let (todo, used) = {
            let t = self.tree.lock().unwrap();
            let todo: Vec<Part> = t
                .nodes()
                .filter(|n| !n.is_dir && n.pending.is_none() && !n.encrypted())
                .filter_map(|n| n.parts.first().cloned())
                .filter(|p| !self.heads.has(p))
                .collect();
            (todo, t.used_tags())
        };
        let removed = self.heads.prune(&used);
        let mut got = 0;
        for p in todo {
            if self.pending_count() > 0 {
                break;
            }
            if let Ok(b) = self.remote.chunk(&p, 0).await {
                self.heads.put(&p, &b);
                got += 1;
            }
        }
        if got > 0 || removed > 0 {
            (self.log)(format!("Head cache: {got} file start(s) fetched, {removed} removed."));
        }
    }

    /// Starts the uploader and the index saver. Needs a tokio runtime.
    pub fn start(self: &Arc<Self>) {
        let me = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(20)).await;
            loop {
                me.fill_heads().await;
                tokio::time::sleep(Duration::from_secs(300)).await;
            }
        });
        let rx = self.upload_rx.lock().unwrap().take();
        if let Some(mut rx) = rx {
            let me = Arc::clone(self);
            tokio::spawn(async move {
                let slots = Arc::new(tokio::sync::Semaphore::new(FILES_AT_ONCE));
                while let Some(id) = rx.recv().await {
                    let (me, slots) = (Arc::clone(&me), Arc::clone(&slots));
                    tokio::spawn(async move {
                        let _slot = slots.acquire().await;
                        me.upload_one(id).await;
                    });
                }
            });
        }
        let me = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                let woke = tokio::time::timeout(CHECK_EVERY, me.dirty.notified()).await.is_ok();
                if woke {
                    tokio::time::sleep(SAVE_DELAY).await; // gather a burst of changes into one save
                }
                me.save_local();
                if let Err(e) = me.sync_now().await {
                    (me.log)(format!("Index sync failed (will retry): {e}"));
                    *me.last_error.lock().unwrap() = Some(e.to_string());
                }
            }
        });
    }

    pub fn new_pending(&self) -> Result<Pending> {
        let id = self.next_pending.fetch_add(1, Ordering::Relaxed);
        let staging = self.staging_dir.join(format!("{id}"));
        std::fs::File::create(&staging)?;
        Ok(Pending { id, staging, version: 0, old_parts: vec![] })
    }

    /// Something changed: save locally and to the channel soon.
    pub fn changed(&self) {
        self.dirty.notify_one();
    }

    pub fn queue_upload(&self, id: u64) {
        if self.queued.lock().unwrap().insert(id) {
            let _ = self.upload_tx.send(id);
        }
    }

    pub fn writer_opened(&self, ino: u64) {
        *self.writers.lock().unwrap().entry(ino).or_default() += 1;
    }

    /// A write handle closed: once nobody writes the file any more, upload it.
    pub fn writer_closed(&self, ino: u64) {
        let last = {
            let mut w = self.writers.lock().unwrap();
            let c = w.entry(ino).or_default();
            *c = c.saturating_sub(1);
            let last = *c == 0;
            if last {
                w.remove(&ino);
            }
            last
        };
        if last {
            let id = self.tree.lock().unwrap().get(ino).and_then(|n| n.pending.as_ref().map(|p| p.id));
            if let Some(id) = id {
                self.save_pending_list();
                self.queue_upload(id);
            }
        }
    }

    /// Handles what a remove/rename freed, and channel renames.
    pub fn after_change(self: &Arc<Self>, freed: Freed, action: Option<ChannelAction>) {
        for s in &freed.staging {
            let _ = std::fs::remove_file(s);
        }
        self.orphans.lock().unwrap().extend(freed.parts);
        if let Some(ChannelAction::Rename { id, hash, title }) = action {
            let me = Arc::clone(self);
            tokio::spawn(async move {
                match me.remote.rename_channel(id, hash, &title).await {
                    Ok(()) => (me.log)(format!("Channel renamed to \"{title}\".")),
                    Err(e) => (me.log)(format!("Could not rename the channel: {e}")),
                }
            });
        }
        if !freed.staging.is_empty() {
            self.save_pending_list();
        }
        self.changed();
    }

    // ---------------- uploads ----------------

    async fn upload_one(self: &Arc<Self>, id: u64) {
        // wait until nobody has the file open for writing, then a moment more for late writes
        loop {
            let ino = self.tree.lock().unwrap().find_pending(id);
            let Some(ino) = ino else {
                self.queued.lock().unwrap().remove(&id);
                return;
            };
            if !self.writers.lock().unwrap().contains_key(&ino) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        self.queued.lock().unwrap().remove(&id);
        let snap = {
            let t = self.tree.lock().unwrap();
            t.find_pending(id).and_then(|ino| {
                let n = t.get(ino)?;
                let path = t.path(ino);
                Some((n.pending.clone()?, n.size, path.clone(), t.channel_for(&path)))
            })
        };
        let Some((pend, size, path, chat)) = snap else { return };
        let name = path.rsplit('/').next().unwrap_or("file").to_string();
        let started = std::time::Instant::now();
        let mut parts: Vec<Part> = vec![];
        let n = size.div_ceil(PART_SIZE);
        let mut failed = None;
        for i in 0..n {
            let (off, len) = (i * PART_SIZE, PART_SIZE.min(size - i * PART_SIZE));
            let (tg_name, caption) = if n > 1 { (format!("{name}.parte{:03}", i + 1), format!("📁 {path} (part {}/{n})", i + 1)) } else { (name.clone(), format!("📁 {path}")) };
            match self.remote.upload(&pend.staging, off, len, &tg_name, &caption, chat.as_ref()).await {
                Ok(msg_id) => parts.push(Part { msg_id, size: len, chat: chat.clone(), cx: None }),
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        if let Some(e) = failed {
            (self.log)(format!("Upload of {path} failed, retrying in {}s: {e}", RETRY_AFTER.as_secs()));
            *self.last_error.lock().unwrap() = Some(format!("upload of {path} failed: {e}"));
            self.discard_parts(&parts).await;
            let me = Arc::clone(self);
            tokio::spawn(async move {
                tokio::time::sleep(RETRY_AFTER).await;
                me.queue_upload(id);
            });
            return;
        }
        // keep each part's first 1 MiB from the local copy (unused heads are pruned later)
        for (i, p) in parts.iter().enumerate() {
            self.heads.put_from_file(p, &pend.staging, i as u64 * PART_SIZE);
        }
        let done = self.tree.lock().unwrap().finish_upload(id, pend.version, parts.clone());
        match done {
            Some(old) => {
                let secs = started.elapsed().as_secs_f64().max(0.001);
                (self.log)(format!("Uploaded {path} ({:.1} MB, {:.1} MB/s)", size as f64 / 1e6, size as f64 / 1e6 / secs));
                let _ = std::fs::remove_file(&pend.staging);
                self.orphans.lock().unwrap().extend(old);
                self.save_pending_list();
                self.changed();
            }
            None => {
                // deleted or changed while uploading: this upload is not needed
                self.discard_parts(&parts).await;
                let still = self.tree.lock().unwrap().find_pending(id).is_some();
                if still {
                    self.queue_upload(id);
                }
            }
        }
    }

    async fn discard_parts(&self, parts: &[Part]) {
        let mut by_chat: HashMap<Option<ChatRef>, Vec<i32>> = HashMap::new();
        for p in parts {
            by_chat.entry(p.chat.clone()).or_default().push(p.msg_id);
        }
        for (chat, ids) in by_chat {
            let _ = self.remote.delete(chat.as_ref(), &ids).await;
        }
    }

    // ---------------- index: local copy, channel copy, merge ----------------

    fn save_local(&self) {
        let json = self.tree.lock().unwrap().to_json();
        if let Ok(b) = serde_json::to_vec(&json) {
            let _ = write_private(&self.data_dir.join("index.json"), &b);
        }
    }

    pub fn save_pending_list(&self) {
        let list: Vec<Value> = self
            .tree
            .lock()
            .unwrap()
            .pending()
            .into_iter()
            .map(|(_, p, path)| json!({ "id": p.id, "path": path, "staging": p.staging, "old_parts": p.old_parts.iter().map(Part::to_json).collect::<Vec<_>>() }))
            .collect();
        if let Ok(b) = serde_json::to_vec(&list) {
            let _ = write_private(&self.data_dir.join("pending.json"), &b);
        }
    }

    /// Joins in what another computer saved (if anything), then saves ours if it differs.
    pub async fn sync_now(&self) -> Result<()> {
        let mut st = self.sync.lock().await;
        self.pull(&mut st).await?;
        if let Err(e) = self.import_saved().await {
            (self.log)(format!("Could not check Saved Messages (will retry): {e}"));
        }
        let (json, rev) = {
            let t = self.tree.lock().unwrap();
            (t.to_json(), t.rev)
        };
        if rev != st.saved_rev {
            let bytes = serde_json::to_vec(&json)?;
            let id = self.remote.save_index(&bytes, rev).await?;
            let old = st.known.replace(id);
            st.base = Some(json);
            st.saved_rev = rev;
            self.persist_sync(&st);
            if let Some(old) = old.filter(|o| *o != id) {
                let _ = self.remote.delete(None, &[old]).await;
            }
            (self.log)(format!("Index saved to Telegram (rev {rev})."));
        }
        self.delete_orphans().await;
        self.last_sync_ms.store(crate::index::now_ms(), Ordering::Relaxed);
        *self.last_error.lock().unwrap() = None;
        Ok(())
    }

    /// Check Telegram and save now instead of waiting for the next minute.
    pub fn sync_soon(&self) {
        self.dirty.notify_one();
    }

    /// What the tray icon shows (written to a file by the mount command).
    pub fn status_json(&self, dir: &Path) -> Value {
        let t = self.tree.lock().unwrap();
        let (files, bytes) = t.stats();
        let pending: Vec<String> = t.pending().into_iter().map(|(_, _, p)| p).collect();
        json!({
            "dir": dir,
            "files": files,
            "bytes": bytes,
            "pending": pending.len(),
            "pending_paths": pending.into_iter().take(15).collect::<Vec<_>>(),
            "last_sync_ms": self.last_sync_ms.load(Ordering::Relaxed),
            "error": *self.last_error.lock().unwrap(),
        })
    }

    async fn pull(&self, st: &mut SyncState) -> Result<()> {
        let Some((id, raw)) = self.remote.latest_index(st.known).await? else { return Ok(()) };
        let remote: Value = serde_json::from_slice(&raw)?;
        let mut t = self.tree.lock().unwrap();
        let local = t.to_json();
        let (merged, equal) = merge::merge(st.base.as_ref(), &local, &remote);
        let (files_before, _) = t.stats();
        let new_tree = Tree::from_json(&merged, Some(&t));
        *t = new_tree;
        let (files_after, _) = t.stats();
        if equal {
            st.saved_rev = t.rev;
        }
        st.known = Some(id);
        st.base = Some(remote);
        drop(t);
        self.persist_sync(st);
        self.save_local();
        if files_after != files_before || !equal {
            (self.log)(format!("Changes from another computer merged ({files_after} files)."));
        }
        Ok(())
    }

    /// Adds new files from Telegram's Saved Messages to the drive's Saved Messages folder.
    /// Nothing is uploaded: the drive points at the original messages.
    async fn import_saved(&self) -> Result<()> {
        let after = self.tree.lock().unwrap().saved_last_id();
        let found = self.remote.saved_files(after).await?;
        let Some(newest) = found.iter().map(|f| f.msg_id).max() else { return Ok(()) };
        let mut t = self.tree.lock().unwrap();
        let used = t.used_tags();
        let mut added = 0;
        let mut list = found;
        list.sort_by_key(|f| f.msg_id); // oldest first: a later copy gets the "(2)" name
        for f in list {
            if f.ours || used.contains(&(Some(ChatRef::saved()), f.msg_id)) {
                continue;
            }
            if t.add_saved(&f.name, f.size, f.date_ms, f.msg_id) {
                added += 1;
            }
        }
        t.set_saved_last_id(newest.max(after));
        drop(t);
        self.save_local();
        if added > 0 {
            (self.log)(format!("Saved Messages: {added} new file(s)."));
        }
        Ok(())
    }

    fn persist_sync(&self, st: &SyncState) {
        if let Some(b) = st.base.as_ref().and_then(|b| serde_json::to_vec(b).ok()) {
            let _ = write_private(&self.data_dir.join("index-base.json"), &b);
        }
        if let Some(id) = st.known {
            let _ = write_private(&self.data_dir.join("index.id"), id.to_string().as_bytes());
        }
    }

    /// Deletes messages no file uses any more. Only in the main channel: messages in other
    /// chats (imported from Saved Messages, groups, folder channels) are never deleted.
    async fn delete_orphans(&self) {
        let list = std::mem::take(&mut *self.orphans.lock().unwrap());
        if list.is_empty() {
            return;
        }
        let used = self.tree.lock().unwrap().used_tags();
        let ids: Vec<i32> = list.iter().filter(|p| p.chat.is_none() && !used.contains(&p.tag())).map(|p| p.msg_id).collect::<HashSet<_>>().into_iter().collect();
        if ids.is_empty() {
            return;
        }
        match self.remote.delete(None, &ids).await {
            Ok(()) => (self.log)(format!("Deleted {} message(s) of removed files from Telegram.", ids.len())),
            Err(e) => {
                (self.log)(format!("Could not delete old messages (will retry): {e}"));
                self.orphans.lock().unwrap().extend(list);
            }
        }
    }

    /// Files still waiting to upload (for `status`).
    pub fn pending_count(&self) -> usize {
        self.tree.lock().unwrap().pending().len()
    }
}

fn part_from_json(v: &Value) -> Option<Part> {
    let o = v.as_object()?;
    let chat = o.get("chat").and_then(|c| c.as_object()).map(|c| ChatRef {
        kind: c.get("type").and_then(|t| t.as_str()).unwrap_or("").into(),
        id: c.get("id").and_then(|x| x.as_str()).and_then(|s| s.parse().ok()).unwrap_or(0),
        hash: c.get("hash").and_then(|x| x.as_str()).and_then(|s| s.parse().ok()).unwrap_or(0),
    });
    Some(Part { msg_id: o.get("msgId")?.as_i64()? as i32, size: o.get("size")?.as_u64()?, chat, cx: None })
}
