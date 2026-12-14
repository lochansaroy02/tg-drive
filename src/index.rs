//! The drive index: the folder tree and, for each file, the Telegram messages holding its bytes.
//!
//! Same JSON as the Windows app (`teledisco-indice.json`), so both see one drive:
//! `{ app, version, rev, savedAt, nodes: [{ path, type, size, mtime, ctime, parts }], meta }`.
//! Every node keeps its original JSON (`raw`), so fields this app doesn't know survive a round trip.
//! Paths are matched without case, like the Windows app does.
//!
//! The tree is inode based (what FUSE needs). Inodes stay the same across renames and reloads.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{Map, Value, json};

pub const ROOT: u64 = 1;
/// Top folder showing the files of Telegram's Saved Messages.
pub const SAVED_DIR: &str = "Saved Messages";

impl ChatRef {
    pub fn saved() -> ChatRef {
        ChatRef { kind: "self".into(), id: 0, hash: 0 }
    }
}

/// Where a part's message lives. `None` = the main Tele2Drive channel.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ChatRef {
    pub kind: String, // "channel" | "chat" | "user" | "self"
    pub id: i64,
    pub hash: i64,
}

#[derive(Clone, Debug)]
pub struct Part {
    pub msg_id: i32,
    pub size: u64,
    pub chat: Option<ChatRef>,
    /// Present when the part was encrypted by the Windows app (AES-256-CTR IV, base64).
    pub cx: Option<String>,
}

fn num(v: &Value) -> i64 {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(0),
        Value::String(s) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

impl Part {
    fn from_json(v: &Value) -> Option<Part> {
        let o = v.as_object()?;
        let chat = o.get("chat").and_then(|c| c.as_object()).map(|c| ChatRef {
            kind: c.get("type").and_then(|t| t.as_str()).unwrap_or("").to_string(),
            id: c.get("id").map(num).unwrap_or(0),
            hash: c.get("hash").map(num).unwrap_or(0),
        });
        Some(Part {
            msg_id: o.get("msgId").map(num)? as i32,
            size: o.get("size").map(num).unwrap_or(0).max(0) as u64,
            chat,
            cx: o.get("cx").and_then(|x| x.as_str()).map(String::from),
        })
    }

    /// JSON like the Windows app writes it (ids as strings: JavaScript can't hold 64-bit ints).
    pub fn to_json(&self) -> Value {
        let mut o = Map::new();
        o.insert("msgId".into(), json!(self.msg_id));
        o.insert("size".into(), json!(self.size));
        if let Some(c) = &self.chat {
            if c.kind == "self" {
                o.insert("chat".into(), json!({ "type": "self" }));
            } else {
                o.insert("chat".into(), json!({ "type": c.kind, "id": c.id.to_string(), "hash": c.hash.to_string() }));
                o.insert("dono".into(), json!(true)); // "ours": the app may delete it
            }
        }
        Value::Object(o)
    }

    /// Key used to know whether a message is still referenced.
    pub fn tag(&self) -> (Option<ChatRef>, i32) {
        (self.chat.clone(), self.msg_id)
    }
}

/// A file whose bytes are on this disk and not on Telegram yet.
#[derive(Clone, Debug)]
pub struct Pending {
    pub id: u64,
    pub staging: PathBuf,
    /// bumped on every write: an upload of an older version is thrown away
    pub version: u64,
    /// parts of the version being replaced (deleted once the new one is up)
    pub old_parts: Vec<Part>,
}

pub struct Node {
    pub ino: u64,
    pub parent: u64,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime_ms: i64,
    pub parts: Vec<Part>,
    /// lowercase name -> child inode (dirs only); sorted, so listings are stable
    pub children: BTreeMap<String, u64>,
    pub pending: Option<Pending>,
    /// the node's JSON as loaded (minus path), kept so unknown fields survive
    raw: Map<String, Value>,
}

impl Node {
    pub fn encrypted(&self) -> bool {
        self.parts.iter().any(|p| p.cx.is_some())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum FsError {
    NotFound,
    Exists,
    NotDir,
    IsDir,
    NotEmpty,
    Invalid,
}

/// What a remove or overwrite freed.
#[derive(Default, Debug)]
pub struct Freed {
    pub parts: Vec<Part>,
    pub staging: Vec<PathBuf>,
}

/// A folder-channel change the caller must carry out on Telegram.
#[derive(Debug)]
pub enum ChannelAction {
    Rename { id: i64, hash: i64, title: String },
}

pub struct Tree {
    pub rev: u64,
    pub meta: Map<String, Value>,
    nodes: HashMap<u64, Node>,
    next_ino: u64,
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

pub fn norm(p: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for seg in p.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    format!("/{}", out.join("/"))
}

pub fn key_of(p: &str) -> String {
    norm(p).to_lowercase()
}

fn split(norm_path: &str) -> (&str, &str) {
    let i = norm_path.rfind('/').unwrap_or(0);
    (if i == 0 { "/" } else { &norm_path[..i] }, &norm_path[i + 1..])
}

fn dir_raw(now: i64) -> Map<String, Value> {
    let mut raw = Map::new();
    raw.insert("type".into(), json!("dir"));
    raw.insert("mtime".into(), json!(now));
    raw.insert("ctime".into(), json!(now));
    raw
}

#[derive(Deserialize)]
struct RawIndex {
    #[serde(default)]
    rev: u64,
    #[serde(default)]
    nodes: Vec<Value>,
    #[serde(default)]
    meta: Value,
}

impl Tree {
    fn new_empty() -> Tree {
        let mut t = Tree { rev: 0, meta: Map::new(), nodes: HashMap::new(), next_ino: ROOT + 1 };
        let now = now_ms();
        t.nodes.insert(ROOT, Node { ino: ROOT, parent: ROOT, name: String::new(), is_dir: true, size: 0, mtime_ms: now, parts: vec![], children: BTreeMap::new(), pending: None, raw: dir_raw(now) });
        t
    }

    #[cfg(test)]
    pub fn parse(json: &[u8]) -> Result<Tree, serde_json::Error> {
        let v: Value = serde_json::from_slice(json)?;
        Ok(Tree::from_json(&v, None))
    }

    /// Builds a tree from index JSON. With `prev`, inodes of paths that still exist are kept and
    /// files still waiting to upload are carried over (so a reload never loses local work).
    pub fn from_json(v: &Value, prev: Option<&Tree>) -> Tree {
        let raw: RawIndex = serde_json::from_value(v.clone()).unwrap_or(RawIndex { rev: 0, nodes: vec![], meta: Value::Null });
        let mut t = Tree::new_empty();
        t.rev = raw.rev;
        t.meta = raw.meta.as_object().cloned().unwrap_or_default();
        let old_inos: HashMap<String, u64> = prev.map(|p| p.all_paths().into_iter().map(|(ino, path)| (path.to_lowercase(), ino)).collect()).unwrap_or_default();
        if let Some(p) = prev {
            t.next_ino = p.next_ino;
        }
        let mut list: Vec<(String, Map<String, Value>)> = raw
            .nodes
            .into_iter()
            .filter_map(|n| {
                let mut o = n.as_object()?.clone();
                let path = norm(o.remove("path")?.as_str()?);
                Some((path, o))
            })
            .collect();
        list.sort_by_key(|(p, _)| p.len()); // parents before children
        for (path, o) in list {
            if path == "/" {
                if let Some(r) = t.nodes.get_mut(&ROOT) {
                    r.raw = o;
                }
                continue;
            }
            let is_dir = o.get("type").and_then(|x| x.as_str()) == Some("dir");
            let (parent_path, name) = split(&path);
            let parent = t.mkdirp_quiet(parent_path, &old_inos);
            if t.child(parent, name).is_some() {
                continue; // same path twice (different case): keep the first
            }
            let ino = old_inos.get(&path.to_lowercase()).copied().unwrap_or_else(|| t.alloc_ino());
            let parts = if is_dir { vec![] } else { o.get("parts").and_then(|x| x.as_array()).map(|a| a.iter().filter_map(Part::from_json).collect()).unwrap_or_default() };
            let size = o.get("size").map(num).unwrap_or(0).max(0) as u64;
            let mtime_ms = o.get("mtime").map(num).unwrap_or(0);
            t.insert(Node { ino, parent, name: name.to_string(), is_dir, size, mtime_ms, parts, children: BTreeMap::new(), pending: None, raw: o });
        }
        if let Some(p) = prev {
            t.carry_pending(p, &old_inos);
        }
        t
    }

    fn carry_pending(&mut self, prev: &Tree, old_inos: &HashMap<String, u64>) {
        for (ino, path) in prev.all_paths() {
            let Some(n) = prev.nodes.get(&ino) else { continue };
            let Some(pend) = &n.pending else { continue };
            self.place_pending(&path, Some(ino), pend.clone(), n.size, n.mtime_ms, old_inos);
        }
    }

    /// Puts back a file that was still waiting to upload when the app stopped.
    pub fn restore_pending(&mut self, path: &str, pend: Pending, size: u64) {
        self.place_pending(&norm(path), None, pend, size, now_ms(), &HashMap::new());
    }

    fn place_pending(&mut self, path: &str, ino: Option<u64>, mut pend: Pending, size: u64, mtime_ms: i64, old_inos: &HashMap<String, u64>) {
        let (parent_path, name) = split(path);
        let parent = self.mkdirp_quiet(parent_path, old_inos);
        match self.child(parent, name) {
            Some(existing) if !self.nodes[&existing].is_dir => {
                // the index has a version of this file too: ours is newer (written here, not uploaded yet)
                let e = self.nodes.get_mut(&existing).unwrap();
                if pend.old_parts.is_empty() {
                    pend.old_parts = std::mem::take(&mut e.parts);
                } else {
                    e.parts.clear();
                }
                e.pending = Some(pend);
                e.size = size;
                e.mtime_ms = mtime_ms;
            }
            Some(_) => {} // a folder took that name: the local file can't go there
            None => {
                let ino = ino.filter(|i| !self.nodes.contains_key(i)).unwrap_or_else(|| self.alloc_ino());
                let mut raw = Map::new();
                raw.insert("type".into(), json!("file"));
                self.insert(Node { ino, parent, name: name.to_string(), is_dir: false, size, mtime_ms, parts: vec![], children: BTreeMap::new(), pending: Some(pend), raw });
            }
        }
    }

    fn alloc_ino(&mut self) -> u64 {
        let i = self.next_ino;
        self.next_ino += 1;
        i
    }

    fn insert(&mut self, n: Node) {
        let (ino, parent, key) = (n.ino, n.parent, n.name.to_lowercase());
        self.nodes.insert(ino, n);
        if let Some(p) = self.nodes.get_mut(&parent) {
            p.children.insert(key, ino);
        }
    }

    fn mkdirp_quiet(&mut self, p: &str, old_inos: &HashMap<String, u64>) -> u64 {
        if p == "/" {
            return ROOT;
        }
        let (parent_path, name) = split(p);
        let parent = self.mkdirp_quiet(parent_path, old_inos);
        if let Some(c) = self.child(parent, name) {
            return c;
        }
        let ino = old_inos.get(&p.to_lowercase()).copied().unwrap_or_else(|| self.alloc_ino());
        let now = now_ms();
        self.insert(Node { ino, parent, name: name.to_string(), is_dir: true, size: 0, mtime_ms: now, parts: vec![], children: BTreeMap::new(), pending: None, raw: dir_raw(now) });
        ino
    }

    // ---------------- reading ----------------

    /// Every file and folder, in no particular order.
    pub fn nodes(&self) -> impl Iterator<Item = &Node> {
        self.nodes.values()
    }

    pub fn get(&self, ino: u64) -> Option<&Node> {
        self.nodes.get(&ino)
    }

    fn child(&self, parent: u64, name: &str) -> Option<u64> {
        self.nodes.get(&parent)?.children.get(&name.to_lowercase()).copied()
    }

    pub fn lookup(&self, parent: u64, name: &str) -> Option<&Node> {
        self.child(parent, name).and_then(|i| self.nodes.get(&i))
    }

    pub fn path(&self, ino: u64) -> String {
        let mut segs = Vec::new();
        let mut cur = ino;
        while cur != ROOT {
            let Some(n) = self.nodes.get(&cur) else { break };
            segs.push(n.name.as_str());
            cur = n.parent;
        }
        segs.reverse();
        format!("/{}", segs.join("/"))
    }

    fn all_paths(&self) -> Vec<(u64, String)> {
        let mut out = Vec::with_capacity(self.nodes.len());
        let mut stack = vec![(ROOT, String::new())];
        while let Some((ino, path)) = stack.pop() {
            if ino != ROOT {
                out.push((ino, path.clone()));
            }
            if let Some(n) = self.nodes.get(&ino) {
                for c in n.children.values() {
                    if let Some(cn) = self.nodes.get(c) {
                        stack.push((*c, format!("{path}/{}", cn.name)));
                    }
                }
            }
        }
        out
    }

    /// (files, bytes)
    pub fn stats(&self) -> (u64, u64) {
        self.nodes.values().filter(|n| !n.is_dir).fold((0, 0), |(c, b), n| (c + 1, b + n.size))
    }

    /// Files waiting to upload: (inode, pending info, path).
    pub fn pending(&self) -> Vec<(u64, Pending, String)> {
        self.all_paths().into_iter().filter_map(|(ino, p)| self.nodes[&ino].pending.clone().map(|x| (ino, x, p))).collect()
    }

    pub fn find_pending(&self, id: u64) -> Option<u64> {
        self.nodes.values().find(|n| n.pending.as_ref().is_some_and(|p| p.id == id)).map(|n| n.ino)
    }

    /// Every message still used by some file (copies share messages; old versions count until replaced).
    pub fn used_tags(&self) -> HashSet<(Option<ChatRef>, i32)> {
        let mut s = HashSet::new();
        for n in self.nodes.values() {
            for p in n.parts.iter().chain(n.pending.iter().flat_map(|x| x.old_parts.iter())) {
                s.insert(p.tag());
            }
        }
        s
    }

    /// The index as JSON. Files not uploaded yet are left out (or saved as their previous version).
    pub fn to_json(&self) -> Value {
        let mut nodes = Vec::with_capacity(self.nodes.len());
        let mut root = self.nodes[&ROOT].raw.clone();
        root.insert("path".into(), json!("/"));
        nodes.push(Value::Object(root));
        for (ino, path) in self.all_paths() {
            let n = &self.nodes[&ino];
            if n.pending.is_some() && !n.raw.contains_key("parts") {
                continue; // brand new file, not on Telegram yet
            }
            let mut o = n.raw.clone();
            o.insert("path".into(), json!(path));
            nodes.push(Value::Object(o));
        }
        json!({ "app": "xerife-teledisco", "version": 1, "rev": self.rev, "savedAt": now_ms(), "nodes": nodes, "meta": Value::Object(self.meta.clone()) })
    }

    // ---------------- tombstones (deletions other computers must also apply) ----------------

    fn tomb(&mut self, key: String, at: i64) {
        let t = self.meta.entry("tombstones").or_insert_with(|| json!({}));
        if let Some(o) = t.as_object_mut() {
            o.insert(key, json!(at));
        }
    }

    fn clear_tomb(&mut self, key: &str) {
        if let Some(o) = self.meta.get_mut("tombstones").and_then(|t| t.as_object_mut()) {
            o.remove(key);
            if o.is_empty() {
                self.meta.remove("tombstones");
            }
        }
    }

    fn subtree(&self, ino: u64) -> Vec<u64> {
        let mut out = vec![];
        let mut stack = vec![ino];
        while let Some(i) = stack.pop() {
            out.push(i);
            if let Some(n) = self.nodes.get(&i) {
                stack.extend(n.children.values());
            }
        }
        out
    }

    // ---------------- folder channels (meta.pastas, shared with the Windows app) ----------------

    fn pasta_mut(&mut self, top_key: &str) -> Option<&mut Map<String, Value>> {
        self.meta.get_mut("pastas")?.as_object_mut()?.get_mut(top_key)?.as_object_mut()
    }

    /// The channel new files under `path` go to: the folder's channel, if its top folder is one.
    pub fn channel_for(&self, path: &str) -> Option<ChatRef> {
        let n = norm(path);
        if n.matches('/').count() < 2 {
            return None; // files right in the root go to the main channel
        }
        let top = n.split('/').nth(1)?.to_lowercase();
        if top == SAVED_DIR.to_lowercase() {
            return Some(ChatRef::saved());
        }
        let e = self.meta.get("pastas")?.as_object()?.get(&format!("/{top}"))?.as_object()?;
        if e.get("off").and_then(|x| x.as_bool()) == Some(true) {
            return None;
        }
        let r = e.get("ref")?.as_object()?;
        Some(ChatRef { kind: "channel".into(), id: r.get("id").map(num)?, hash: r.get("hash").map(num).unwrap_or(0) })
    }

    // ---------------- Saved Messages (meta.sync.chats.self, shared with the Windows app) ----------------

    /// Newest Saved Messages message already looked at.
    pub fn saved_last_id(&self) -> i32 {
        self.meta.get("sync").and_then(|s| s.get("chats")).and_then(|c| c.get("self")).and_then(|e| e.get("lastId")).map(num).unwrap_or(0) as i32
    }

    pub fn set_saved_last_id(&mut self, id: i32) {
        let sync = self.meta.entry("sync").or_insert_with(|| json!({}));
        let Some(sync) = sync.as_object_mut() else { return };
        let chats = sync.entry("chats").or_insert_with(|| json!({}));
        let Some(chats) = chats.as_object_mut() else { return };
        let e = chats.entry("self").or_insert_with(|| json!({ "key": "self", "title": "Saved Messages", "kind": "salvas", "ref": { "type": "self" }, "on": false, "at": now_ms() }));
        if let Some(e) = e.as_object_mut() {
            e.insert("lastId".into(), json!(id));
        }
        self.changed();
    }

    /// Adds a file from Saved Messages to /Saved Messages (another name if that one is taken).
    /// Returns false if the user deleted that file from the drive since it was sent.
    pub fn add_saved(&mut self, name: &str, size: u64, mtime_ms: i64, msg_id: i32) -> bool {
        let mut path = format!("/{SAVED_DIR}/{name}");
        let tomb_at = self.meta.get("tombstones").and_then(|t| t.get(key_of(&path))).map(num).unwrap_or(0);
        if tomb_at >= mtime_ms {
            return false;
        }
        let dir = self.mkdirp_quiet(&format!("/{SAVED_DIR}"), &HashMap::new());
        let (stem, ext) = match name.rfind('.') {
            Some(i) if i > 0 => (&name[..i], &name[i..]),
            _ => (name, ""),
        };
        let mut file = name.to_string();
        let mut i = 2;
        while self.child(dir, &file).is_some() {
            file = format!("{stem} ({i}){ext}");
            i += 1;
        }
        path = format!("/{SAVED_DIR}/{file}");
        self.clear_tomb(&key_of(&path));
        let part = Part { msg_id, size, chat: Some(ChatRef::saved()), cx: None };
        let mut raw = Map::new();
        raw.insert("type".into(), json!("file"));
        raw.insert("size".into(), json!(size));
        raw.insert("mtime".into(), json!(mtime_ms));
        raw.insert("ctime".into(), json!(mtime_ms));
        raw.insert("parts".into(), json!([part.to_json()]));
        let ino = self.alloc_ino();
        self.insert(Node { ino, parent: dir, name: file, is_dir: false, size, mtime_ms, parts: vec![part], children: BTreeMap::new(), pending: None, raw });
        self.changed();
        true
    }

    // ---------------- changes ----------------

    fn changed(&mut self) {
        self.rev += 1;
    }

    fn check_new(&self, parent: u64, name: &str) -> Result<(), FsError> {
        if !self.nodes.get(&parent).ok_or(FsError::NotFound)?.is_dir {
            return Err(FsError::NotDir);
        }
        if self.child(parent, name).is_some() {
            return Err(FsError::Exists);
        }
        Ok(())
    }

    pub fn mkdir(&mut self, parent: u64, name: &str) -> Result<u64, FsError> {
        self.check_new(parent, name)?;
        let ino = self.alloc_ino();
        let now = now_ms();
        self.insert(Node { ino, parent, name: name.to_string(), is_dir: true, size: 0, mtime_ms: now, parts: vec![], children: BTreeMap::new(), pending: None, raw: dir_raw(now) });
        let k = key_of(&self.path(ino));
        self.clear_tomb(&k);
        self.changed();
        Ok(ino)
    }

    /// New empty file whose bytes will live in `staging` until uploaded.
    pub fn create_file(&mut self, parent: u64, name: &str, pend: Pending) -> Result<u64, FsError> {
        self.check_new(parent, name)?;
        let ino = self.alloc_ino();
        let now = now_ms();
        let mut raw = Map::new();
        raw.insert("type".into(), json!("file"));
        raw.insert("ctime".into(), json!(now));
        self.insert(Node { ino, parent, name: name.to_string(), is_dir: false, size: 0, mtime_ms: now, parts: vec![], children: BTreeMap::new(), pending: Some(pend), raw });
        Ok(ino)
    }

    /// An uploaded file is about to be rewritten: its bytes now live in `staging`.
    pub fn start_rewrite(&mut self, ino: u64, mut pend: Pending, size: u64) {
        if let Some(n) = self.nodes.get_mut(&ino) {
            pend.old_parts = std::mem::take(&mut n.parts);
            n.pending = Some(pend);
            n.size = size;
            n.mtime_ms = now_ms();
        }
    }

    /// A write landed on a pending file.
    pub fn wrote(&mut self, ino: u64, end: u64) {
        if let Some(n) = self.nodes.get_mut(&ino) {
            n.size = n.size.max(end);
            n.mtime_ms = now_ms();
            if let Some(p) = &mut n.pending {
                p.version += 1;
            }
        }
    }

    pub fn truncated(&mut self, ino: u64, size: u64) {
        if let Some(n) = self.nodes.get_mut(&ino) {
            n.size = size;
            n.mtime_ms = now_ms();
            if let Some(p) = &mut n.pending {
                p.version += 1;
            }
        }
    }

    pub fn set_mtime(&mut self, ino: u64, ms: i64) {
        let Some(n) = self.nodes.get_mut(&ino) else { return };
        n.mtime_ms = ms;
        if n.pending.is_none() {
            n.raw.insert("mtime".into(), json!(ms));
            self.changed();
        }
    }

    /// The upload of pending file `id` finished. Returns the parts it replaced, or None if the
    /// file is gone or changed meanwhile (the caller then throws the upload away).
    pub fn finish_upload(&mut self, id: u64, version: u64, parts: Vec<Part>) -> Option<Vec<Part>> {
        let ino = self.find_pending(id)?;
        let n = self.nodes.get_mut(&ino)?;
        if n.pending.as_ref()?.version != version {
            return None;
        }
        let pend = n.pending.take()?;
        let size: u64 = parts.iter().map(|p| p.size).sum();
        n.size = size;
        n.parts = parts;
        n.raw.insert("type".into(), json!("file"));
        n.raw.insert("size".into(), json!(size));
        n.raw.insert("parts".into(), Value::Array(n.parts.iter().map(Part::to_json).collect()));
        n.raw.insert("mtime".into(), json!(n.mtime_ms));
        n.raw.entry("ctime").or_insert(json!(now_ms()));
        let k = key_of(&self.path(ino));
        self.clear_tomb(&k);
        self.changed();
        Some(pend.old_parts)
    }

    /// Removes a file, or an empty folder with `dir`.
    pub fn remove(&mut self, parent: u64, name: &str, dir: bool) -> Result<Freed, FsError> {
        let ino = self.child(parent, name).ok_or(FsError::NotFound)?;
        let n = &self.nodes[&ino];
        match (dir, n.is_dir) {
            (true, false) => return Err(FsError::NotDir),
            (false, true) => return Err(FsError::IsDir),
            (true, true) if !n.children.is_empty() => return Err(FsError::NotEmpty),
            _ => {}
        }
        if dir && parent == ROOT {
            // a folder that is a channel: the channel and its files stay on Telegram (as on Windows)
            let k = key_of(&self.path(ino));
            if let Some(e) = self.pasta_mut(&k) {
                e.insert("off".into(), json!(true));
                e.insert("at".into(), json!(now_ms()));
            }
        }
        Ok(self.detach(ino))
    }

    fn detach(&mut self, ino: u64) -> Freed {
        let now = now_ms();
        let mut freed = Freed::default();
        let keys: Vec<(u64, String)> = self.subtree(ino).into_iter().map(|i| (i, key_of(&self.path(i)))).collect();
        if let Some(n) = self.nodes.get(&ino) {
            let (parent, key) = (n.parent, n.name.to_lowercase());
            if let Some(p) = self.nodes.get_mut(&parent) {
                p.children.remove(&key);
            }
        }
        for (i, k) in keys {
            if let Some(n) = self.nodes.remove(&i) {
                freed.parts.extend(n.parts);
                if let Some(p) = n.pending {
                    freed.parts.extend(p.old_parts);
                    freed.staging.push(p.staging);
                }
            }
            self.tomb(k, now);
        }
        self.changed();
        freed
    }

    /// Rename/move. Only the index changes: nothing is uploaded again.
    pub fn rename(&mut self, parent: u64, name: &str, new_parent: u64, new_name: &str, no_replace: bool) -> Result<(Freed, Option<ChannelAction>), FsError> {
        let ino = self.child(parent, name).ok_or(FsError::NotFound)?;
        if !self.nodes.get(&new_parent).ok_or(FsError::NotFound)?.is_dir {
            return Err(FsError::NotDir);
        }
        // a folder can't go inside itself
        let mut cur = new_parent;
        loop {
            if cur == ino {
                return Err(FsError::Invalid);
            }
            if cur == ROOT {
                break;
            }
            cur = self.nodes[&cur].parent;
        }
        let mut freed = Freed::default();
        if let Some(dst) = self.child(new_parent, new_name)
            && dst != ino {
                if no_replace {
                    return Err(FsError::Exists);
                }
                let (src_dir, d) = (self.nodes[&ino].is_dir, &self.nodes[&dst]);
                match (src_dir, d.is_dir) {
                    (false, true) => return Err(FsError::IsDir),
                    (true, false) => return Err(FsError::NotDir),
                    (true, true) if !d.children.is_empty() => return Err(FsError::NotEmpty),
                    _ => {}
                }
                freed = self.detach(dst);
            }
        let old_path = self.path(ino);
        let now = now_ms();
        for i in self.subtree(ino) {
            let k = key_of(&self.path(i));
            self.tomb(k, now);
        }
        let n = self.nodes.get_mut(&ino).unwrap();
        let old_key = n.name.to_lowercase();
        n.name = new_name.to_string();
        n.parent = new_parent;
        if let Some(p) = self.nodes.get_mut(&parent) {
            p.children.remove(&old_key);
        }
        self.nodes.get_mut(&new_parent).unwrap().children.insert(new_name.to_lowercase(), ino);
        for i in self.subtree(ino) {
            let k = key_of(&self.path(i));
            self.clear_tomb(&k);
        }
        let new_path = self.path(ino);
        let action = self.pasta_moved(&old_path, &new_path);
        self.changed();
        Ok((freed, action))
    }

    /// A top folder that is a channel was renamed or moved (mirrors the Windows app).
    fn pasta_moved(&mut self, from: &str, to: &str) -> Option<ChannelAction> {
        if from.matches('/').count() != 1 {
            return None;
        }
        let k = key_of(from);
        let pastas = self.meta.get_mut("pastas")?.as_object_mut()?;
        let mut e = pastas.remove(&k)?;
        let o = e.as_object_mut()?;
        o.insert("at".into(), json!(now_ms()));
        let mut action = None;
        if to.matches('/').count() == 1 {
            let title = to.trim_start_matches('/').to_string();
            o.insert("path".into(), json!(to));
            o.insert("title".into(), json!(title));
            if o.get("off").and_then(|x| x.as_bool()) != Some(true)
                && let Some(r) = o.get("ref").and_then(|r| r.as_object()) {
                    action = Some(ChannelAction::Rename { id: r.get("id").map(num).unwrap_or(0), hash: r.get("hash").map(num).unwrap_or(0), title });
                }
            pastas.insert(key_of(to), e);
        } else {
            // no longer a top folder: the channel is kept, switched off
            o.insert("off".into(), json!(true));
            pastas.insert(k, e);
        }
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const J: &[u8] = br#"{"app":"xerife-teledisco","version":1,"rev":7,"nodes":[
        {"path":"/","type":"dir","mtime":1},
        {"path":"/Photos/a.jpg","type":"file","size":10,"mtime":1700000000000,"parts":[{"msgId":5,"size":10}],"extra":"kept"},
        {"path":"/Photos","type":"dir","mtime":2},
        {"path":"/Big.bin","type":"file","size":3,"parts":[{"msgId":1,"size":2},{"msgId":2,"size":1,"chat":{"type":"channel","id":"123","hash":"-456"}}]}
    ],"meta":{"pastas":{"/photos":{"path":"/Photos","title":"Photos","ref":{"type":"channel","id":"99","hash":"7"},"at":1}}}}"#;

    #[test]
    fn parses_windows_index() {
        let t = Tree::parse(J).unwrap();
        assert_eq!(t.rev, 7);
        assert_eq!(t.stats(), (2, 13));
        let photos = t.lookup(ROOT, "photos").unwrap();
        assert!(photos.is_dir);
        let a = t.lookup(photos.ino, "A.JPG").unwrap();
        assert_eq!(a.parts[0].msg_id, 5);
        let big = t.lookup(ROOT, "Big.bin").unwrap();
        let c = big.parts[1].chat.as_ref().unwrap();
        assert_eq!((c.kind.as_str(), c.id, c.hash), ("channel", 123, -456));
        assert_eq!(t.path(a.ino), "/Photos/a.jpg");
        assert_eq!(t.channel_for("/Photos/x/y.txt").unwrap().id, 99);
        assert!(t.channel_for("/Photos").is_none());
        assert!(t.channel_for("/Big.bin").is_none());
    }

    #[test]
    fn round_trip_keeps_unknown_fields() {
        let t = Tree::parse(J).unwrap();
        let v = t.to_json();
        let a = v["nodes"].as_array().unwrap().iter().find(|n| n["path"] == "/Photos/a.jpg").unwrap();
        assert_eq!(a["extra"], "kept");
        assert_eq!(a["parts"][0]["msgId"], 5);
        let t2 = Tree::from_json(&v, Some(&t));
        assert_eq!(t2.lookup(ROOT, "Photos").unwrap().ino, t.lookup(ROOT, "Photos").unwrap().ino, "inodes kept");
    }

    #[test]
    fn write_rename_delete() {
        let mut t = Tree::parse(J).unwrap();
        let photos = t.lookup(ROOT, "Photos").unwrap().ino;
        let pend = Pending { id: 1, staging: "/tmp/s1".into(), version: 0, old_parts: vec![] };
        let f = t.create_file(photos, "new.txt", pend).unwrap();
        t.wrote(f, 5);
        // not uploaded yet: not in the saved index, but survives a reload
        assert!(!t.to_json()["nodes"].as_array().unwrap().iter().any(|n| n["path"] == "/Photos/new.txt"));
        let reloaded = Tree::from_json(&t.to_json(), Some(&t));
        assert_eq!(reloaded.lookup(photos, "new.txt").unwrap().ino, f);
        assert!(t.finish_upload(1, 0, vec![]).is_none(), "stale version is refused");
        let old = t.finish_upload(1, 1, vec![Part { msg_id: 50, size: 5, chat: None, cx: None }]).unwrap();
        assert!(old.is_empty());
        assert!(t.to_json()["nodes"].as_array().unwrap().iter().any(|n| n["path"] == "/Photos/new.txt" && n["size"] == 5));

        // rename keeps the inode and leaves a tombstone for the old path
        let (_, act) = t.rename(photos, "new.txt", ROOT, "moved.txt", false).unwrap();
        assert!(act.is_none());
        assert_eq!(t.lookup(ROOT, "moved.txt").unwrap().ino, f);
        assert!(t.meta["tombstones"].get("/photos/new.txt").is_some());
        assert!(t.meta["tombstones"].get("/moved.txt").is_none());

        // renaming a channel folder renames the channel
        let (_, act) = t.rename(ROOT, "Photos", ROOT, "Pics", false).unwrap();
        assert!(matches!(act, Some(ChannelAction::Rename { id: 99, ref title, .. }) if title == "Pics"));
        assert!(t.meta["pastas"].get("/pics").is_some());

        // overwrite frees the replaced file's parts
        let (freed, _) = t.rename(ROOT, "moved.txt", ROOT, "Big.bin", false).unwrap();
        assert_eq!(freed.parts.len(), 2);
        assert_eq!(t.remove(ROOT, "Pics", true).unwrap_err(), FsError::NotEmpty);
        let freed = t.remove(ROOT, "Big.bin", false).unwrap();
        assert_eq!(freed.parts[0].msg_id, 50);
        assert!(!t.used_tags().contains(&(None, 50)));
        assert!(t.used_tags().contains(&(None, 5)));
    }
}
