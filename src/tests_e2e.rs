//! End-to-end tests: a real FUSE mount backed by a fake Telegram kept in memory.

use std::collections::HashMap;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::config::Result;
use crate::drive::{BoxFut, Drive, IndexMsg, Remote, SavedFile};
use crate::index::{ChatRef, Part, ROOT};
use crate::tg::CHUNK;

type MsgKey = (Option<ChatRef>, i32);

#[derive(Default)]
pub struct Fake {
    pub msgs: Mutex<HashMap<MsgKey, Vec<u8>>>,
    next: AtomicI32,
    pub index: Mutex<Option<IndexMsg>>,
    pub fail_uploads: AtomicBool,
    pub uploads: AtomicU64,
    pub chunk_calls: AtomicU64,
    pub renamed: Mutex<Vec<String>>,
    pub latency_ms: u64,
    /// Saved Messages: the files in it (bytes in `msgs` under ChatRef::saved())
    pub saved: Mutex<Vec<SavedFile>>,
}

impl Fake {
    fn new() -> Arc<Fake> {
        Arc::new(Fake { next: AtomicI32::new(100), ..Default::default() })
    }
    fn put(&self, chat: Option<ChatRef>, id: i32, data: Vec<u8>) {
        self.msgs.lock().unwrap().insert((chat, id), data);
    }
    fn set_index(&self, v: &Value) {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        *self.index.lock().unwrap() = Some((id, serde_json::to_vec(v).unwrap()));
    }
    fn index_json(&self) -> Value {
        serde_json::from_slice(&self.index.lock().unwrap().as_ref().unwrap().1).unwrap()
    }
    /// The user sends a file to Saved Messages from their phone.
    fn send_to_saved(&self, name: &str, data: &[u8]) -> i32 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.put(Some(ChatRef::saved()), id, data.to_vec());
        self.saved.lock().unwrap().push(SavedFile { msg_id: id, name: name.into(), size: data.len() as u64, date_ms: crate::index::now_ms(), ours: false });
        id
    }
    fn has(&self, id: i32) -> bool {
        self.msgs.lock().unwrap().contains_key(&(None, id))
    }
}

impl Remote for Fake {
    fn chunk<'a>(&'a self, part: &'a Part, idx: u64) -> BoxFut<'a, Result<Vec<u8>>> {
        Box::pin(async move {
            self.chunk_calls.fetch_add(1, Ordering::Relaxed);
            if self.latency_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.latency_ms)).await;
            }
            let m = self.msgs.lock().unwrap();
            let d = m.get(&(part.chat.clone(), part.msg_id)).ok_or("no such message")?;
            let s = (idx as usize * CHUNK).min(d.len());
            Ok(d[s..(s + CHUNK).min(d.len())].to_vec())
        })
    }
    fn upload<'a>(&'a self, file: &'a Path, offset: u64, len: u64, name: &'a str, caption: &'a str, chat: Option<&'a ChatRef>) -> BoxFut<'a, Result<i32>> {
        Box::pin(async move {
            if self.fail_uploads.load(Ordering::Relaxed) {
                return Err("network down".into());
            }
            let mut buf = vec![0u8; len as usize];
            std::fs::File::open(file)?.read_exact_at(&mut buf, offset)?;
            let id = self.next.fetch_add(1, Ordering::Relaxed);
            if chat == Some(&ChatRef::saved()) {
                self.saved.lock().unwrap().push(SavedFile { msg_id: id, name: name.into(), size: len, date_ms: crate::index::now_ms(), ours: caption.starts_with("📁 ") });
            }
            self.put(chat.cloned(), id, buf);
            self.uploads.fetch_add(1, Ordering::Relaxed);
            Ok(id)
        })
    }
    fn delete<'a>(&'a self, chat: Option<&'a ChatRef>, ids: &'a [i32]) -> BoxFut<'a, Result<()>> {
        Box::pin(async move {
            let mut m = self.msgs.lock().unwrap();
            for id in ids {
                m.remove(&(chat.cloned(), *id));
            }
            Ok(())
        })
    }
    fn latest_index(&self, known: Option<i32>) -> BoxFut<'_, Result<Option<IndexMsg>>> {
        Box::pin(async move { Ok(self.index.lock().unwrap().clone().filter(|(id, _)| known.is_none_or(|k| *id > k))) })
    }
    fn save_index<'a>(&'a self, json: &'a [u8], _rev: u64) -> BoxFut<'a, Result<i32>> {
        Box::pin(async move {
            let id = self.next.fetch_add(1, Ordering::Relaxed);
            self.put(None, id, json.to_vec());
            *self.index.lock().unwrap() = Some((id, json.to_vec()));
            Ok(id)
        })
    }
    fn rename_channel<'a>(&'a self, _id: i64, _hash: i64, title: &'a str) -> BoxFut<'a, Result<()>> {
        Box::pin(async move {
            self.renamed.lock().unwrap().push(title.to_string());
            Ok(())
        })
    }
    fn saved_files(&self, after: i32) -> BoxFut<'_, Result<Vec<SavedFile>>> {
        Box::pin(async move { Ok(self.saved.lock().unwrap().iter().filter(|f| f.msg_id > after).cloned().collect()) })
    }
}

struct Env {
    rt: tokio::runtime::Runtime,
    base: PathBuf,
    mnt: PathBuf,
}

impl Env {
    fn new(tag: &str) -> Env {
        let base = std::env::temp_dir().join(format!("t2d-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let mnt = base.join("mnt");
        std::fs::create_dir_all(&mnt).unwrap();
        Env { rt: tokio::runtime::Runtime::new().unwrap(), base, mnt }
    }
    fn drive(&self, fake: &Arc<Fake>) -> Arc<Drive<Fake>> {
        let d = Drive::open(Arc::clone(fake), self.base.join("data"), self.base.join("staging"));
        let _g = self.rt.enter();
        d.start();
        d
    }
    fn mount(&self, d: &Arc<Drive<Fake>>) -> fuser::BackgroundSession {
        let mut cfg = fuser::Config::default();
        cfg.mount_options = vec![fuser::MountOption::FSName("t2d-test".into())];
        cfg.n_threads = Some(4);
        fuser::spawn_mount(crate::fs::DriveFs::new(Arc::clone(d), self.rt.handle().clone()), &self.mnt, &cfg).unwrap()
    }
    fn p(&self, rel: &str) -> PathBuf {
        self.mnt.join(rel)
    }
    fn sync(&self, d: &Arc<Drive<Fake>>) {
        self.rt.block_on(d.sync_now()).unwrap();
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn wait_uploaded(d: &Arc<Drive<Fake>>) {
    let t = Instant::now();
    while d.pending_count() > 0 {
        assert!(t.elapsed() < Duration::from_secs(20), "uploads did not finish");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn data(n: usize, seed: u8) -> Vec<u8> {
    (0..n).map(|i| (i as u32).wrapping_mul(2654435761).wrapping_add(seed as u32).to_le_bytes()[1]).collect()
}

fn paths(v: &Value) -> Vec<String> {
    let mut p: Vec<String> = v["nodes"].as_array().unwrap().iter().map(|n| n["path"].as_str().unwrap().to_string()).filter(|p| p != "/").collect();
    p.sort();
    p
}

fn initial(fake: &Fake) {
    fake.put(None, 1, b"old file".to_vec());
    let chan = ChatRef { kind: "channel".into(), id: 77, hash: 5 };
    fake.put(Some(chan), 2, b"in folder channel".to_vec());
    fake.set_index(&json!({ "rev": 3, "nodes": [
        {"path":"/","type":"dir"},
        {"path":"/Docs","type":"dir","mtime":1},
        {"path":"/Docs/old.txt","type":"file","size":8,"mtime":1,"parts":[{"msgId":1,"size":8}]},
        {"path":"/Photos","type":"dir","mtime":1},
        {"path":"/Photos/p.txt","type":"file","size":17,"mtime":1,"parts":[{"msgId":2,"size":17,"chat":{"type":"channel","id":"77","hash":"5"},"dono":true}]},
        {"path":"/secret.bin","type":"file","size":4,"mtime":1,"parts":[{"msgId":3,"size":4,"cx":"AAAA"}]}
    ], "meta": { "pastas": { "/photos": {"path":"/Photos","title":"Photos","ref":{"type":"channel","id":"77","hash":"5"},"at":1} } } }));
}

#[test]
fn write_rename_overwrite_delete() {
    let env = Env::new("write");
    let fake = Fake::new();
    initial(&fake);
    let d = env.drive(&fake);
    env.sync(&d);
    let _s = env.mount(&d);

    // reading what is already there
    assert_eq!(std::fs::read(env.p("Docs/old.txt")).unwrap(), b"old file");
    assert_eq!(std::fs::read(env.p("photos/P.TXT")).unwrap(), b"in folder channel", "names ignore case");
    assert_eq!(std::fs::read(env.p("secret.bin")).unwrap_err().raw_os_error(), Some(libc::EACCES));

    // a new 3 MiB file: readable at once (from disk), then uploaded in the background
    let big = data(3 * 1024 * 1024 + 7, 1);
    std::fs::write(env.p("Docs/new.bin"), &big).unwrap();
    assert_eq!(std::fs::read(env.p("Docs/new.bin")).unwrap(), big);
    wait_uploaded(&d);
    assert_eq!(std::fs::read_dir(env.base.join("staging")).unwrap().count(), 0, "staging cleaned after upload");
    let head = std::fs::read_dir(env.base.join("heads")).unwrap().flatten().find_map(|e| std::fs::read(e.path()).ok().filter(|b| b.len() == 1024 * 1024));
    assert_eq!(head.as_deref(), Some(&big[..1024 * 1024]), "first 1 MiB kept from the upload");
    let up = fake.uploads.load(Ordering::Relaxed);
    env.sync(&d);
    let idx = fake.index_json();
    let node = idx["nodes"].as_array().unwrap().iter().find(|n| n["path"] == "/Docs/new.bin").unwrap().clone();
    assert_eq!(node["size"], big.len());
    let id = node["parts"][0]["msgId"].as_i64().unwrap() as i32;
    assert_eq!(fake.msgs.lock().unwrap()[&(None, id)], big, "Telegram has the bytes");

    // a file in a folder that is a channel goes to that channel
    std::fs::write(env.p("Photos/new.jpg"), b"jpeg").unwrap();
    wait_uploaded(&d);
    let chan = ChatRef { kind: "channel".into(), id: 77, hash: 5 };
    assert!(fake.msgs.lock().unwrap().iter().any(|((c, _), v)| c.as_ref() == Some(&chan) && v == b"jpeg"));

    // rename/move: index only, nothing uploaded again
    std::fs::rename(env.p("Docs/new.bin"), env.p("moved.bin")).unwrap();
    assert!(!env.p("Docs/new.bin").exists());
    assert_eq!(std::fs::read(env.p("moved.bin")).unwrap(), big);
    std::fs::rename(env.p("Photos"), env.p("Pictures")).unwrap();
    env.sync(&d);
    assert_eq!(fake.uploads.load(Ordering::Relaxed), up + 1, "only the jpeg was uploaded since");
    let idx = fake.index_json();
    assert_eq!(paths(&idx), ["/Docs", "/Docs/old.txt", "/Pictures", "/Pictures/new.jpg", "/Pictures/p.txt", "/moved.bin", "/secret.bin"]);
    assert!(idx["meta"]["tombstones"].get("/docs/new.bin").is_some());
    assert!(idx["meta"]["pastas"].get("/pictures").is_some());
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(*fake.renamed.lock().unwrap(), ["Pictures"], "the folder's channel was renamed");

    // overwrite: the old version's message goes once the new index is saved
    std::fs::write(env.p("moved.bin"), b"short").unwrap();
    wait_uploaded(&d);
    env.sync(&d);
    assert_eq!(std::fs::read(env.p("moved.bin")).unwrap(), b"short");
    assert!(!fake.has(id), "old version deleted from Telegram");

    // edit in place (append): current bytes are fetched first
    {
        let f = std::fs::OpenOptions::new().append(true).open(env.p("Docs/old.txt")).unwrap();
        f.write_all_at(b"+more", 8).unwrap();
    }
    assert_eq!(std::fs::read(env.p("Docs/old.txt")).unwrap(), b"old file+more");
    wait_uploaded(&d);
    env.sync(&d);
    assert!(!fake.has(1), "previous version deleted");

    // delete a file and folders
    std::fs::remove_file(env.p("moved.bin")).unwrap();
    std::fs::create_dir(env.p("Empty")).unwrap();
    assert!(std::fs::remove_dir(env.p("Docs")).is_err(), "not empty");
    std::fs::remove_dir(env.p("Empty")).unwrap();
    let index_msg_before = fake.index.lock().unwrap().as_ref().unwrap().0;
    env.sync(&d);
    let idx = fake.index_json();
    assert_eq!(paths(&idx), ["/Docs", "/Docs/old.txt", "/Pictures", "/Pictures/new.jpg", "/Pictures/p.txt", "/secret.bin"]);
    assert!(!fake.has(index_msg_before), "the previous index message is removed");
    // messages in other chats are never deleted
    assert!(fake.msgs.lock().unwrap().contains_key(&(Some(chan), 2)));
}

#[test]
fn merges_changes_from_another_computer() {
    let env = Env::new("merge");
    let fake = Fake::new();
    initial(&fake);
    let d = env.drive(&fake);
    env.sync(&d);
    let _s = env.mount(&d);
    std::fs::write(env.p("local.txt"), b"from linux").unwrap();
    wait_uploaded(&d);

    // meanwhile the Windows app saved: added remote.txt, deleted Docs/old.txt
    let now = crate::index::now_ms();
    let mut other = fake.index_json();
    let nodes = other["nodes"].as_array_mut().unwrap();
    nodes.retain(|n| n["path"] != "/Docs/old.txt");
    nodes.push(json!({"path":"/remote.txt","type":"file","size":3,"mtime":now,"parts":[{"msgId":9,"size":3}]}));
    other["meta"]["tombstones"] = json!({"/docs/old.txt": now});
    fake.put(None, 9, b"win".to_vec());
    fake.set_index(&other);

    env.sync(&d);
    let idx = fake.index_json();
    let p = paths(&idx);
    assert!(p.contains(&"/local.txt".to_string()), "our file kept");
    assert!(p.contains(&"/remote.txt".to_string()), "their file added");
    assert!(!p.contains(&"/Docs/old.txt".to_string()), "their delete applied");
    assert_eq!(std::fs::read(env.p("remote.txt")).unwrap(), b"win");
    assert!(!env.p("Docs/old.txt").exists());
}

#[test]
fn uploads_resume_after_restart() {
    let env = Env::new("resume");
    let fake = Fake::new();
    initial(&fake);
    fake.fail_uploads.store(true, Ordering::Relaxed);
    {
        let d = env.drive(&fake);
        env.sync(&d);
        let _s = env.mount(&d);
        std::fs::create_dir(env.p("New")).unwrap();
        std::fs::write(env.p("New/a.txt"), b"keep me").unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(d.pending_count(), 1, "upload failed, still waiting");
    } // unmounted, "app stopped"

    fake.fail_uploads.store(false, Ordering::Relaxed);
    let d = env.drive(&fake);
    assert_eq!(d.pending_count(), 1, "found again after restart");
    {
        let t = d.tree.lock().unwrap();
        let new = t.lookup(ROOT, "New").unwrap().ino;
        assert_eq!(t.lookup(new, "a.txt").unwrap().size, 7);
    }
    wait_uploaded(&d);
    env.sync(&d);
    assert!(paths(&fake.index_json()).contains(&"/New/a.txt".to_string()));
}

#[test]
fn saved_messages_folder() {
    let env = Env::new("saved");
    let fake = Fake::new();
    initial(&fake);
    let a = fake.send_to_saved("report.pdf", b"pdf bytes");
    fake.send_to_saved("report.pdf", b"another pdf");
    let d = env.drive(&fake);
    env.sync(&d);
    let _s = env.mount(&d);

    // files sent to Saved Messages show up, same names numbered, nothing uploaded
    assert_eq!(std::fs::read(env.p("Saved Messages/report.pdf")).unwrap(), b"pdf bytes");
    assert_eq!(std::fs::read(env.p("Saved Messages/report (2).pdf")).unwrap(), b"another pdf");
    assert_eq!(fake.uploads.load(Ordering::Relaxed), 0);
    let idx = fake.index_json();
    let node = idx["nodes"].as_array().unwrap().iter().find(|n| n["path"] == "/Saved Messages/report.pdf").unwrap().clone();
    assert_eq!(node["parts"][0], json!({"msgId": a, "size": 9, "chat": {"type": "self"}}), "written like the Windows app");
    assert!(idx["meta"]["sync"]["chats"]["self"]["lastId"].as_i64().unwrap() >= a as i64);

    // a new one arrives later; checking again adds only it
    fake.send_to_saved("song.mp3", b"la la");
    env.sync(&d);
    env.sync(&d);
    let mut names: Vec<String> = std::fs::read_dir(env.p("Saved Messages")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["report (2).pdf", "report.pdf", "song.mp3"]);

    // deleting from the drive keeps the Telegram message and does not bring the file back
    std::fs::remove_file(env.p("Saved Messages/report.pdf")).unwrap();
    env.sync(&d);
    env.sync(&d);
    assert!(!env.p("Saved Messages/report.pdf").exists());
    assert!(fake.msgs.lock().unwrap().contains_key(&(Some(ChatRef::saved()), a)), "message kept in Saved Messages");

    // a file copied into the folder is sent to Saved Messages, and not imported a second time
    std::fs::write(env.p("Saved Messages/from-linux.txt"), b"hi").unwrap();
    wait_uploaded(&d);
    env.sync(&d);
    env.sync(&d);
    assert!(fake.saved.lock().unwrap().iter().any(|f| f.name == "from-linux.txt"));
    let n = std::fs::read_dir(env.p("Saved Messages")).unwrap().count();
    assert_eq!(n, 3, "report (2).pdf, song.mp3, from-linux.txt: nothing doubled");
    assert_eq!(std::fs::read(env.p("Saved Messages/from-linux.txt")).unwrap(), b"hi");
}

/// cargo test --release -- --ignored --nocapture throughput
#[test]
#[ignore]
fn throughput() {
    let env = Env::new("speed");
    let fake = Arc::new(Fake { next: AtomicI32::new(100), latency_ms: 150, ..Default::default() });
    let size = 64 * 1024 * 1024usize;
    fake.put(None, 1, data(size, 3));
    fake.set_index(&json!({"nodes":[{"path":"/big.bin","type":"file","size":size,"parts":[{"msgId":1,"size":size}]}]}));
    let d = env.drive(&fake);
    env.sync(&d);
    let _s = env.mount(&d);
    let t = Instant::now();
    let got = std::fs::read(env.p("big.bin")).unwrap();
    let secs = t.elapsed().as_secs_f64();
    assert_eq!(got.len(), size);
    println!("read 64 MiB with 150 ms per chunk: {:.1} MB/s ({} downloads)", size as f64 / 1e6 / secs, fake.chunk_calls.load(Ordering::Relaxed));
    let t = Instant::now();
    std::fs::write(env.p("copy.bin"), &got).unwrap();
    println!("write 64 MiB into the drive: {:.0} MB/s (local disk, upload continues in background)", size as f64 / 1e6 / t.elapsed().as_secs_f64());
}
