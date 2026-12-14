//! The FUSE filesystem Dolphin sees.
//!
//! Speed:
//! - folder listings and file info come from the in-memory index: no network at all;
//! - writes go to a local file (disk speed) and are uploaded in the background after close;
//! - reads of uploaded files fetch 1 MiB chunks, several in parallel, with read-ahead on
//!   sequential reads and a memory cache; the kernel page cache is kept between opens.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, KernelConfig, LockOwner, OpenAccMode,
    OpenFlags, RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs,
    ReplyWrite, ReplyXattr, Request, TimeOrNow, WriteFlags,
};
use tokio::sync::{OnceCell, Semaphore};

use crate::config::Result;
use crate::drive::{Drive, Remote};
use crate::index::{FsError, Node, Part};
use crate::tg::CHUNK;

/// Extended attribute that tells whether a file is on Telegram yet (see getxattr).
pub const STATE_XATTR: &str = "user.tgdrive.state";
const TTL: Duration = Duration::from_secs(1);
const CACHE_CHUNKS: usize = 64; // 64 MiB of recently read data in memory
const PARALLEL: usize = 8; // chunk downloads at the same time
const READ_AHEAD: u64 = 8; // chunks fetched ahead on sequential reads (8 MiB)

type Key = (Option<crate::index::ChatRef>, i32, u64);
type Cell = Arc<OnceCell<Arc<Vec<u8>>>>;

struct ChunkCache {
    map: HashMap<Key, Cell>,
    order: VecDeque<Key>,
}

/// Reads uploaded files from Telegram, chunk by chunk, with a cache and read-ahead.
pub struct Reader<R: Remote> {
    remote: Arc<R>,
    heads: Arc<crate::heads::Heads>,
    cache: Mutex<ChunkCache>,
    sem: Semaphore,
}

impl<R: Remote> Reader<R> {
    pub fn new(remote: Arc<R>, heads: Arc<crate::heads::Heads>) -> Arc<Self> {
        Arc::new(Reader { remote, heads, cache: Mutex::new(ChunkCache { map: HashMap::new(), order: VecDeque::new() }), sem: Semaphore::new(PARALLEL) })
    }

    /// One chunk, from the cache or downloaded once even if many readers ask at the same time.
    async fn chunk(&self, part: &Part, idx: u64) -> Result<Arc<Vec<u8>>> {
        let key: Key = (part.chat.clone(), part.msg_id, idx);
        let cell = {
            let mut c = self.cache.lock().unwrap();
            if let Some(cell) = c.map.get(&key) {
                cell.clone()
            } else {
                let cell: Cell = Arc::new(OnceCell::new());
                c.map.insert(key.clone(), cell.clone());
                c.order.push_back(key.clone());
                while c.order.len() > CACHE_CHUNKS {
                    if let Some(old) = c.order.pop_front() {
                        c.map.remove(&old);
                    }
                }
                cell
            }
        };
        let r = cell
            .get_or_try_init(|| async {
                // the first chunk of a file is kept on disk (file type checks, thumbnails)
                if idx == 0 && let Some(b) = self.heads.get(part) {
                    return Ok(Arc::new(b));
                }
                let _permit = self.sem.acquire().await.map_err(|e| e.to_string())?;
                let b = self.remote.chunk(part, idx).await?;
                if idx == 0 {
                    self.heads.put(part, &b);
                }
                Ok(Arc::new(b))
            })
            .await
            .cloned();
        if r.is_err() {
            let mut c = self.cache.lock().unwrap();
            if c.map.get(&key).is_some_and(|x| Arc::ptr_eq(x, &cell)) {
                c.map.remove(&key);
            }
        }
        r
    }

    /// Bytes [offset, offset+size) of a file made of `parts`. Chunks are fetched in parallel.
    pub async fn read(self: &Arc<Self>, parts: &[Part], offset: u64, size: u64, read_ahead: bool) -> Result<Vec<u8>> {
        let end = offset + size; // exclusive
        let mut wanted: Vec<(Part, u64, u64, u64)> = Vec::new(); // part, chunk idx, from, to (within chunk)
        let mut part_start = 0u64;
        for p in parts {
            let part_end = part_start + p.size;
            if part_end > offset && part_start < end {
                let s = offset.max(part_start) - part_start;
                let e = end.min(part_end) - part_start;
                let mut idx = s / CHUNK as u64;
                while idx * (CHUNK as u64) < e {
                    let cs = idx * CHUNK as u64;
                    wanted.push((p.clone(), idx, s.max(cs) - cs, e.min(cs + CHUNK as u64) - cs));
                    idx += 1;
                }
            }
            part_start = part_end;
        }
        if read_ahead {
            self.prefetch(parts, end);
        }
        let tasks: Vec<_> = wanted
            .iter()
            .map(|(p, idx, _, _)| {
                let me = Arc::clone(self);
                let (p, idx) = (p.clone(), *idx);
                tokio::spawn(async move { me.chunk(&p, idx).await })
            })
            .collect();
        let mut out = Vec::with_capacity(size as usize);
        for (t, (_, _, from, to)) in tasks.into_iter().zip(wanted) {
            let buf = t.await.map_err(|e| e.to_string())??;
            let to = (to as usize).min(buf.len());
            let from = (from as usize).min(to);
            out.extend_from_slice(&buf[from..to]);
        }
        Ok(out)
    }

    /// Starts downloading the chunks right after `pos` in the background.
    fn prefetch(self: &Arc<Self>, parts: &[Part], pos: u64) {
        let mut part_start = 0u64;
        let mut left = READ_AHEAD;
        for p in parts {
            let part_end = part_start + p.size;
            if part_end > pos && left > 0 {
                let mut idx = pos.saturating_sub(part_start) / CHUNK as u64;
                let last = p.size.saturating_sub(1) / CHUNK as u64;
                while idx <= last && left > 0 {
                    let me = Arc::clone(self);
                    let p = p.clone();
                    tokio::spawn(async move {
                        let _ = me.chunk(&p, idx).await;
                    });
                    idx += 1;
                    left -= 1;
                }
            }
            part_start = part_end;
        }
    }
}

enum Handle {
    /// an uploaded file, read from Telegram
    Remote { parts: Vec<Part>, last: AtomicU64 },
    /// a file whose bytes are on this disk (new, being written, or not uploaded yet)
    Local { ino: u64, file: std::fs::File, write: bool },
}

/// Open files. Shared (Arc) so a request answered later, from a background task, can add one.
struct Handles<R: Remote> {
    drive: Arc<Drive<R>>,
    map: Mutex<HashMap<u64, Arc<Handle>>>,
    next: AtomicU64,
}

impl<R: Remote> Handles<R> {
    fn add(&self, h: Handle) -> FileHandle {
        let fh = self.next.fetch_add(1, Ordering::Relaxed);
        if let Handle::Local { ino, write: true, .. } = &h {
            self.drive.writer_opened(*ino);
        }
        self.map.lock().unwrap().insert(fh, Arc::new(h));
        FileHandle(fh)
    }

    fn get(&self, fh: FileHandle) -> Option<Arc<Handle>> {
        self.map.lock().unwrap().get(&fh.0).cloned()
    }
}

pub struct DriveFs<R: Remote> {
    drive: Arc<Drive<R>>,
    reader: Arc<Reader<R>>,
    handles: Arc<Handles<R>>,
    rt: tokio::runtime::Handle,
    uid: u32,
    gid: u32,
}

fn errno(e: FsError) -> Errno {
    match e {
        FsError::NotFound => Errno::ENOENT,
        FsError::Exists => Errno::EEXIST,
        FsError::NotDir => Errno::ENOTDIR,
        FsError::IsDir => Errno::EISDIR,
        FsError::NotEmpty => Errno::ENOTEMPTY,
        FsError::Invalid => Errno::EINVAL,
    }
}

fn io_errno(e: &std::io::Error) -> Errno {
    e.raw_os_error().map(Errno::from_i32).unwrap_or(Errno::EIO)
}

fn ms(t: TimeOrNow) -> i64 {
    let t = match t {
        TimeOrNow::SpecificTime(t) => t,
        TimeOrNow::Now => SystemTime::now(),
    };
    t.duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn open_staging(path: &std::path::Path, write: bool) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new().read(true).write(write).open(path)
}

impl<R: Remote> DriveFs<R> {
    pub fn new(drive: Arc<Drive<R>>, rt: tokio::runtime::Handle) -> Self {
        // SAFETY: getuid/getgid have no preconditions and cannot fail.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        let reader = Reader::new(Arc::clone(&drive.remote), Arc::clone(&drive.heads));
        let handles = Arc::new(Handles { drive: Arc::clone(&drive), map: Mutex::new(HashMap::new()), next: AtomicU64::new(1) });
        DriveFs { drive, reader, handles, rt, uid, gid }
    }

    fn attr(&self, n: &Node) -> FileAttr {
        let t = if n.mtime_ms > 0 { UNIX_EPOCH + Duration::from_millis(n.mtime_ms as u64) } else { UNIX_EPOCH };
        FileAttr {
            ino: INodeNo(n.ino),
            size: n.size,
            blocks: n.size.div_ceil(512),
            atime: t,
            mtime: t,
            ctime: t,
            crtime: t,
            kind: if n.is_dir { FileType::Directory } else { FileType::RegularFile },
            perm: if n.is_dir { 0o755 } else { 0o644 },
            nlink: if n.is_dir { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            flags: 0,
            blksize: CHUNK as u32,
        }
    }

    fn attr_of(&self, ino: u64) -> Option<FileAttr> {
        self.drive.tree.lock().unwrap().get(ino).map(|n| self.attr(n))
    }

    fn remove(&self, parent: INodeNo, name: &OsStr, dir: bool, reply: ReplyEmpty) {
        let Some(name) = name.to_str() else { return reply.error(Errno::EINVAL) };
        let r = self.drive.tree.lock().unwrap().remove(parent.0, name, dir);
        match r {
            Ok(freed) => {
                let _g = self.rt.enter();
                self.drive.after_change(freed, None);
                reply.ok()
            }
            Err(e) => reply.error(errno(e)),
        }
    }
}

impl<R: Remote> Filesystem for DriveFs<R> {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> std::io::Result<()> {
        let _ = config.set_max_readahead(1024 * 1024);
        let _ = config.set_max_write(1024 * 1024);
        Ok(())
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let t = self.drive.tree.lock().unwrap();
        match name.to_str().and_then(|n| t.lookup(parent.0, n)) {
            Some(n) => reply.entry(&TTL, &self.attr(n), Generation(0)),
            None => reply.error(Errno::ENOENT),
        }
    }

    /// `user.tgdrive.state`: "uploaded" or "pending" (a folder is pending while anything in it is).
    /// Read by the Dolphin plugin in `dolphin-plugin/` to mark files. It is not listed by
    /// listxattr, so copying a file out of the drive does not carry it along.
    fn getxattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        if name != STATE_XATTR {
            return reply.error(Errno::ENODATA);
        }
        let value: &[u8] = {
            let t = self.drive.tree.lock().unwrap();
            let Some(n) = t.get(ino.0) else { return reply.error(Errno::ENOENT) };
            let pending = if n.is_dir {
                let dir = t.path(ino.0);
                let prefix = if dir.ends_with('/') { dir } else { format!("{dir}/") };
                t.pending().iter().any(|(_, _, p)| p.starts_with(&prefix))
            } else {
                n.pending.is_some()
            };
            if pending { b"pending" } else { b"uploaded" }
        };
        if size == 0 {
            reply.size(value.len() as u32)
        } else if (size as usize) < value.len() {
            reply.error(Errno::ERANGE)
        } else {
            reply.data(value)
        }
    }

    fn listxattr(&self, _req: &Request, _ino: INodeNo, size: u32, reply: ReplyXattr) {
        if size == 0 { reply.size(0) } else { reply.data(&[]) }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.attr_of(ino.0) {
            Some(a) => reply.attr(&TTL, &a),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        if let Some(size) = size {
            let mut t = self.drive.tree.lock().unwrap();
            let Some(n) = t.get(ino.0) else { return reply.error(Errno::ENOENT) };
            if n.is_dir {
                return reply.error(Errno::EISDIR);
            }
            match (&n.pending, n.size) {
                (Some(p), _) => {
                    let r = std::fs::OpenOptions::new().write(true).open(&p.staging).and_then(|f| f.set_len(size));
                    if let Err(e) = r {
                        return reply.error(io_errno(&e));
                    }
                    t.truncated(ino.0, size);
                }
                (None, cur) if cur == size => {}
                (None, _) if size == 0 => {
                    // emptied: becomes a new, empty version
                    let Ok(pend) = self.drive.new_pending() else { return reply.error(Errno::EIO) };
                    let id = pend.id;
                    t.start_rewrite(ino.0, pend, 0);
                    drop(t);
                    self.drive.save_pending_list();
                    self.drive.queue_upload(id);
                }
                (None, _) => return reply.error(Errno::ENOTSUP), // cutting an uploaded file to a new length
            }
        }
        if let Some(m) = mtime {
            self.drive.tree.lock().unwrap().set_mtime(ino.0, ms(m));
            self.drive.changed();
        }
        match self.attr_of(ino.0) {
            Some(a) => reply.attr(&TTL, &a),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn readdir(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let t = self.drive.tree.lock().unwrap();
        let Some(dir) = t.get(ino.0).filter(|n| n.is_dir) else { return reply.error(Errno::ENOTDIR) };
        let mut entries: Vec<(u64, FileType, &str)> = vec![(dir.ino, FileType::Directory, "."), (dir.parent, FileType::Directory, "..")];
        for c in dir.children.values() {
            if let Some(n) = t.get(*c) {
                entries.push((n.ino, if n.is_dir { FileType::Directory } else { FileType::RegularFile }, &n.name));
            }
        }
        for (i, (ino, kind, name)) in entries.into_iter().enumerate().skip(offset as usize) {
            if reply.add(INodeNo(ino), (i + 1) as u64, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn mkdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, _mode: u32, _umask: u32, _owner: fuser::Owner, reply: ReplyEntry) {
        let Some(name) = name.to_str() else { return reply.error(Errno::EINVAL) };
        let r = self.drive.tree.lock().unwrap().mkdir(parent.0, name);
        match r {
            Ok(ino) => {
                self.drive.changed();
                reply.entry(&TTL, &self.attr_of(ino).unwrap(), Generation(0))
            }
            Err(e) => reply.error(errno(e)),
        }
    }

    fn create(&self, _req: &Request, parent: INodeNo, name: &OsStr, _mode: u32, _umask: u32, _flags: i32, _kill: bool, _owner: fuser::Owner, reply: ReplyCreate) {
        let Some(name) = name.to_str() else { return reply.error(Errno::EINVAL) };
        let Ok(pend) = self.drive.new_pending() else { return reply.error(Errno::EIO) };
        let staging = pend.staging.clone();
        let r = self.drive.tree.lock().unwrap().create_file(parent.0, name, pend);
        let ino = match r {
            Ok(i) => i,
            Err(e) => {
                let _ = std::fs::remove_file(&staging);
                return reply.error(errno(e));
            }
        };
        match open_staging(&staging, true) {
            Ok(file) => {
                let fh = self.handles.add(Handle::Local { ino, file, write: true });
                self.drive.save_pending_list();
                reply.created(&TTL, &self.attr_of(ino).unwrap(), Generation(0), fh, FopenFlags::empty());
            }
            Err(e) => reply.error(io_errno(&e)),
        }
    }

    fn mknod(&self, _req: &Request, parent: INodeNo, name: &OsStr, mode: u32, _umask: u32, _rdev: u32, _owner: fuser::Owner, reply: ReplyEntry) {
        if mode & libc::S_IFMT != libc::S_IFREG {
            return reply.error(Errno::EPERM); // only regular files
        }
        let Some(name) = name.to_str() else { return reply.error(Errno::EINVAL) };
        let Ok(pend) = self.drive.new_pending() else { return reply.error(Errno::EIO) };
        let id = pend.id;
        let r = self.drive.tree.lock().unwrap().create_file(parent.0, name, pend);
        match r {
            Ok(ino) => {
                self.drive.save_pending_list();
                self.drive.queue_upload(id);
                reply.entry(&TTL, &self.attr_of(ino).unwrap(), Generation(0))
            }
            Err(e) => reply.error(errno(e)),
        }
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, _kill_suid_gid: bool, reply: ReplyOpen) {
        let write = flags.acc_mode() != OpenAccMode::O_RDONLY;
        let trunc = flags.0 & libc::O_TRUNC != 0;
        let mut t = self.drive.tree.lock().unwrap();
        let Some(n) = t.get(ino.0) else { return reply.error(Errno::ENOENT) };
        if n.is_dir {
            return reply.error(Errno::EISDIR);
        }
        if n.encrypted() {
            // encrypted by the Windows app: decryption comes in a later stage
            return reply.error(Errno::EACCES);
        }
        // already on this disk
        if let Some(p) = &n.pending {
            let staging = p.staging.clone();
            drop(t);
            return match open_staging(&staging, write) {
                Ok(file) => {
                    if write && trunc {
                        let _ = file.set_len(0);
                        self.drive.tree.lock().unwrap().truncated(ino.0, 0);
                    }
                    reply.opened(self.handles.add(Handle::Local { ino: ino.0, file, write }), FopenFlags::empty())
                }
                Err(e) => reply.error(io_errno(&e)),
            };
        }
        if !write {
            let parts = n.parts.clone();
            drop(t);
            // uploaded files never change in place (a new version gets new messages): keep the page cache
            return reply.opened(self.handles.add(Handle::Remote { parts, last: AtomicU64::new(u64::MAX) }), FopenFlags::FOPEN_KEEP_CACHE);
        }
        let Ok(pend) = self.drive.new_pending() else { return reply.error(Errno::EIO) };
        if trunc || n.size == 0 {
            // overwritten from scratch: nothing to download
            let staging = pend.staging.clone();
            t.start_rewrite(ino.0, pend, 0);
            drop(t);
            self.drive.save_pending_list();
            return match open_staging(&staging, true) {
                Ok(file) => reply.opened(self.handles.add(Handle::Local { ino: ino.0, file, write: true }), FopenFlags::empty()),
                Err(e) => reply.error(io_errno(&e)),
            };
        }
        // edited in place: fetch the current bytes first
        let (parts, size) = (n.parts.clone(), n.size);
        drop(t);
        let (drive, reader, handles) = (Arc::clone(&self.drive), Arc::clone(&self.reader), Arc::clone(&self.handles));
        self.rt.spawn(async move {
            let file = match open_staging(&pend.staging, true) {
                Ok(f) => f,
                Err(e) => return reply.error(io_errno(&e)),
            };
            let mut off = 0;
            while off < size {
                let n = (8 * CHUNK as u64).min(size - off);
                match reader.read(&parts, off, n, true).await {
                    Ok(b) if file.write_all_at(&b, off).is_ok() => off += n,
                    _ => {
                        let _ = std::fs::remove_file(&pend.staging);
                        return reply.error(Errno::EIO);
                    }
                }
            }
            drive.tree.lock().unwrap().start_rewrite(ino.0, pend, size);
            drive.save_pending_list();
            reply.opened(handles.add(Handle::Local { ino: ino.0, file, write: true }), FopenFlags::empty());
        });
    }

    fn read(&self, _req: &Request, ino: INodeNo, fh: FileHandle, offset: u64, size: u32, _flags: OpenFlags, _lock: Option<LockOwner>, reply: ReplyData) {
        let Some(h) = self.handles.get(fh) else { return reply.error(Errno::EBADF) };
        match &*h {
            Handle::Local { file, .. } => {
                let mut buf = vec![0u8; size as usize];
                match file.read_at(&mut buf, offset) {
                    Ok(n) => reply.data(&buf[..n]),
                    Err(e) => reply.error(io_errno(&e)),
                }
            }
            Handle::Remote { parts, last } => {
                let total: u64 = parts.iter().map(|p| p.size).sum();
                let total = self.drive.tree.lock().unwrap().get(ino.0).map(|n| n.size.min(total)).unwrap_or(total);
                if offset >= total {
                    return reply.data(&[]);
                }
                let size = (size as u64).min(total - offset);
                // sequential if this read starts where the previous one ended (or close to it)
                let prev = last.load(Ordering::Relaxed);
                let sequential = prev != u64::MAX && offset >= prev && offset - prev <= CHUNK as u64;
                last.store(offset + size, Ordering::Relaxed);
                let (parts, reader) = (parts.clone(), Arc::clone(&self.reader));
                self.rt.spawn(async move {
                    match reader.read(&parts, offset, size, sequential).await {
                        Ok(buf) => reply.data(&buf),
                        Err(e) => {
                            eprintln!("read error: {e}");
                            reply.error(Errno::EIO)
                        }
                    }
                });
            }
        }
    }

    fn write(&self, _req: &Request, ino: INodeNo, fh: FileHandle, offset: u64, data: &[u8], _wf: WriteFlags, _flags: OpenFlags, _lock: Option<LockOwner>, reply: ReplyWrite) {
        let Some(h) = self.handles.get(fh) else { return reply.error(Errno::EBADF) };
        let Handle::Local { file, write: true, .. } = &*h else { return reply.error(Errno::EBADF) };
        match file.write_all_at(data, offset) {
            Ok(()) => {
                self.drive.tree.lock().unwrap().wrote(ino.0, offset + data.len() as u64);
                reply.written(data.len() as u32)
            }
            Err(e) => reply.error(io_errno(&e)),
        }
    }

    fn flush(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _lock: LockOwner, reply: ReplyEmpty) {
        reply.ok();
    }

    fn fsync(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _datasync: bool, reply: ReplyEmpty) {
        if let Some(h) = self.handles.get(fh)
            && let Handle::Local { file, .. } = &*h {
                let _ = file.sync_data();
            }
        reply.ok();
    }

    fn release(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _flags: OpenFlags, _lock: Option<LockOwner>, _flush: bool, reply: ReplyEmpty) {
        let h = self.handles.map.lock().unwrap().remove(&fh.0);
        if let Some(h) = h
            && let Handle::Local { ino, write: true, .. } = &*h {
                self.drive.writer_closed(*ino);
            }
        reply.ok();
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.remove(parent, name, false, reply)
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.remove(parent, name, true, reply)
    }

    fn rename(&self, _req: &Request, parent: INodeNo, name: &OsStr, newparent: INodeNo, newname: &OsStr, flags: RenameFlags, _owner: Option<fuser::Owner>, reply: ReplyEmpty) {
        if flags.contains(RenameFlags::RENAME_EXCHANGE) {
            return reply.error(Errno::EINVAL);
        }
        let (Some(name), Some(newname)) = (name.to_str(), newname.to_str()) else { return reply.error(Errno::EINVAL) };
        let r = self.drive.tree.lock().unwrap().rename(parent.0, name, newparent.0, newname, flags.contains(RenameFlags::RENAME_NOREPLACE));
        match r {
            Ok((freed, action)) => {
                let _g = self.rt.enter();
                self.drive.after_change(freed, action);
                self.drive.save_pending_list();
                reply.ok()
            }
            Err(e) => reply.error(errno(e)),
        }
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let (files, bytes) = self.drive.tree.lock().unwrap().stats();
        let bsize = 4096u64;
        let used = bytes.div_ceil(bsize);
        let total = used + (1u64 << 40) / bsize; // "unlimited": always show 1 TiB free
        reply.statfs(total, total - used, total - used, files + 1, u64::MAX / 2, bsize as u32, 255, bsize as u32);
    }
}
