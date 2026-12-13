//! Talking to Telegram: login, finding the drive's channel, fetching the index, reading chunks.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use grammers_client::client::PasswordToken;
use grammers_client::media::Media;
use grammers_client::peer::Peer;
use grammers_client::session::types::{PeerAuth, PeerId, PeerRef};
use grammers_client::session::updates::UpdatesLike;
use grammers_client::{Client, InvocationError, SenderPool, SignInError, tl};
use grammers_mtsender::ConnectionParams;
use grammers_session::Session;
use tokio::sync::{Mutex, mpsc};

use crate::config::{ChannelRef, Result, session_file};
use crate::index::{ChatRef, Part};
use crate::session::FileSession;

pub const CHUNK: usize = 1024 * 1024; // the cache works in 1 MiB chunks
const HALF: usize = 512 * 1024; // the most grammers asks Telegram for in one request
const CHANNEL_TITLE: &str = "Tele2Drive";
const CHANNEL_MARK: &str = "#teledisco-v1";
const INDEX_FILE_NAME: &str = "teledisco-indice.json";
const MSG_TTL: Duration = Duration::from_secs(30 * 60); // file references expire; refresh after this

type MsgKey = (Option<ChatRef>, i32);

/// Uploads and reads share one connection, and a read queued behind megabytes of upload pieces
/// waits for all of them (Dolphin froze checking file types). So reads go first: while any read
/// is running, uploads keep only one piece in flight; they go back to full speed after.
struct Traffic {
    reading: std::sync::atomic::AtomicUsize,
    uploads: tokio::sync::Semaphore,
    while_reading: tokio::sync::Semaphore,
}

/// Marks a read as running for as long as it lives.
struct Reading(Arc<Traffic>);

impl Reading {
    fn start(t: &Arc<Traffic>) -> Reading {
        t.reading.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Reading(Arc::clone(t))
    }
}

impl Drop for Reading {
    fn drop(&mut self) {
        self.0.reading.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

pub struct Tg {
    pub client: Client,
    session: Arc<FileSession>,
    api_id: i32,
    updates: Mutex<Option<mpsc::Receiver<UpdatesLike>>>,
    msgs: Mutex<HashMap<MsgKey, (Media, Instant)>>,
    pub channel: std::sync::RwLock<Option<ChannelRef>>,
    /// this account's user id, looked up once (Saved Messages = the chat with yourself)
    my_id: Mutex<Option<PeerId>>,
    traffic: Arc<Traffic>,
}

pub async fn connect(api_id: i32) -> Tg {
    let session = Arc::new(FileSession::open(session_file()));
    let params = ConnectionParams {
        device_model: "TG Drive (Linux)".into(),
        system_version: "Linux".into(),
        app_version: env!("CARGO_PKG_VERSION").into(),
        ..Default::default()
    };
    let SenderPool { runner, handle, updates } = SenderPool::with_configuration(Arc::clone(&session), api_id, params);
    let client = Client::new(handle);
    tokio::spawn(runner.run());
    Tg { client, session, api_id, updates: Mutex::new(Some(updates)), msgs: Mutex::new(HashMap::new()), channel: std::sync::RwLock::new(None), my_id: Mutex::new(None),
        traffic: Arc::new(Traffic {
            reading: std::sync::atomic::AtomicUsize::new(0),
            uploads: tokio::sync::Semaphore::new(UP_IN_FLIGHT),
            while_reading: tokio::sync::Semaphore::new(1),
        }),
    }
}

fn rpc_name(e: &InvocationError) -> Option<&str> {
    match e {
        InvocationError::Rpc(r) => Some(r.name.as_str()),
        _ => None,
    }
}

impl Tg {
    /// We read nothing from the update stream while mounted, but it must be emptied or it fills up.
    pub async fn drain_updates(&self) {
        if let Some(mut rx) = self.updates.lock().await.take() {
            tokio::spawn(async move { while rx.recv().await.is_some() {} });
        }
    }

    pub async fn is_authorized(&self) -> Result<bool> {
        Ok(self.client.is_authorized().await?)
    }

    pub fn forget_session(&self) {
        self.session.delete();
    }

    // ---------------- login ----------------

    pub async fn login_phone(&self, api_hash: &str, phone: &str, ask: impl Fn(&str) -> String) -> Result<()> {
        let token = self.client.request_login_code(phone, api_hash).await?;
        let code = ask("Code from Telegram: ");
        match self.client.sign_in(&token, code.trim()).await {
            Ok(_) => Ok(()),
            Err(SignInError::PasswordRequired(pt)) => self.finish_password(pt).await,
            Err(SignInError::SignUpRequired) => Err("This number has no Telegram account.".into()),
            Err(e) => Err(e.to_string().into()),
        }
    }

    async fn ask_password_and_check(&self) -> Result<()> {
        let tl::enums::account::Password::Password(pw) = self.client.invoke(&tl::functions::account::GetPassword {}).await?;
        self.finish_password(PasswordToken::new(pw)).await
    }

    async fn finish_password(&self, mut pt: PasswordToken) -> Result<()> {
        for _ in 0..3 {
            let hint = pt.hint().unwrap_or("none").to_string();
            let pass = rpassword::prompt_password(format!("Two-step verification password (hint: {hint}): "))?;
            match self.client.check_password(pt, pass.trim()).await {
                Ok(_) => return Ok(()),
                Err(SignInError::InvalidPassword(next)) => {
                    eprintln!("Wrong password, try again.");
                    pt = next;
                }
                Err(e) => return Err(e.to_string().into()),
            }
        }
        Err("Too many wrong passwords.".into())
    }

    /// QR login: Telegram app > Settings > Devices > Link Desktop Device, then scan.
    pub async fn login_qr(&self, api_hash: &str) -> Result<()> {
        use tl::enums::auth::LoginToken as L;
        let mut updates = self.updates.lock().await.take().ok_or("updates already taken")?;
        let export = tl::functions::auth::ExportLoginToken { api_id: self.api_id, api_hash: api_hash.to_string(), except_ids: vec![] };
        let result = async {
            loop {
                let r = match self.client.invoke(&export).await {
                    Err(e) if rpc_name(&e) == Some("SESSION_PASSWORD_NEEDED") => return self.ask_password_and_check().await,
                    r => r?,
                };
                let r = match r {
                    L::MigrateTo(m) => {
                        // the account lives on another datacenter: move there and finish the login
                        self.session.set_home_dc_id(m.dc_id).await?;
                        match self.client.invoke_in_dc(m.dc_id, &tl::functions::auth::ImportLoginToken { token: m.token }).await {
                            Err(e) if rpc_name(&e) == Some("SESSION_PASSWORD_NEEDED") => return self.ask_password_and_check().await,
                            r => r?,
                        }
                    }
                    other => other,
                };
                match r {
                    L::Success(_) => return Ok(()),
                    L::MigrateTo(_) => continue,
                    L::Token(t) => {
                        show_qr(&format!("tg://login?token={}", b64url(&t.token)));
                        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs() as i64;
                        let wait = Duration::from_secs((t.expires as i64 - now).clamp(5, 30) as u64);
                        // wait for "code scanned" (UpdateLoginToken) or expiry; ignore every other update
                        let deadline = tokio::time::Instant::now() + wait;
                        loop {
                            match tokio::time::timeout_at(deadline, updates.recv()).await {
                                Ok(Some(u)) if is_login_token(&u) => break,
                                Ok(Some(_)) => continue,
                                _ => break,
                            }
                        }
                    }
                }
            }
        }
        .await;
        *self.updates.lock().await = Some(updates);
        result
    }

    pub async fn me(&self) -> Result<String> {
        let me = self.client.get_me().await?;
        Ok(me.full_name())
    }

    async fn my_id(&self) -> Result<PeerId> {
        let mut g = self.my_id.lock().await;
        if let Some(id) = *g {
            return Ok(id);
        }
        let id = self.client.get_me().await?.id();
        *g = Some(id);
        Ok(id)
    }

    pub async fn logout(&self) {
        let _ = self.client.sign_out().await;
        self.forget_session();
    }

    // ---------------- channel ----------------

    /// Finds the private channel the Windows app created (marked `#teledisco-v1` in its description).
    pub async fn find_channel(&self) -> Result<ChannelRef> {
        let mut candidates = Vec::new();
        let mut dialogs = self.client.iter_dialogs();
        while let Some(d) = dialogs.next().await? {
            if let Peer::Channel(ch) = d.peer() {
                let raw = &ch.raw;
                if raw.creator && !raw.left {
                    candidates.push((raw.id, raw.access_hash.unwrap_or(0), raw.title.clone()));
                }
            }
        }
        // channels named like the app first, then any other channel you created
        candidates.sort_by_key(|(_, _, t)| if t == CHANNEL_TITLE || t.to_lowercase().contains("teledisco") { 0 } else { 1 });
        for (id, hash, title) in candidates.into_iter().take(60) {
            let input = tl::enums::InputChannel::Channel(tl::types::InputChannel { channel_id: id, access_hash: hash });
            let full = match self.client.invoke(&tl::functions::channels::GetFullChannel { channel: input }).await {
                Ok(f) => f,
                Err(_) => continue,
            };
            let tl::enums::messages::ChatFull::Full(f) = full;
            if let tl::enums::ChatFull::ChannelFull(cf) = f.full_chat
                && cf.about.contains(CHANNEL_MARK) {
                    return Ok(ChannelRef { id, hash, title });
                }
        }
        Err("No Tele2Drive channel found in this account. Sign in once with the Windows app (or wait for stage 2, which creates it).".into())
    }

    fn channel_peer(&self) -> Result<PeerRef> {
        let ch = self.channel.read().unwrap().clone().ok_or("channel not set")?;
        Ok(PeerRef { id: PeerId::channel_unchecked(ch.id), auth: PeerAuth::from_hash(ch.hash) })
    }

    fn peer_of(&self, chat: &Option<ChatRef>) -> Result<PeerRef> {
        let Some(c) = chat else { return self.channel_peer() };
        Ok(match c.kind.as_str() {
            "channel" => PeerRef { id: PeerId::channel_unchecked(c.id), auth: PeerAuth::from_hash(c.hash) },
            "user" => PeerRef { id: PeerId::user_unchecked(c.id), auth: PeerAuth::from_hash(c.hash) },
            "chat" => PeerId::chat_unchecked(c.id).to_ambient_ref(),
            "self" => PeerId::self_user().to_ambient_ref(),
            other => return Err(format!("unknown chat type {other}").into()),
        })
    }

    // ---------------- index ----------------

    /// Newest index backup in the channel. Returns None if `known` is already the newest.
    pub async fn latest_index(&self, known: Option<i32>) -> Result<Option<(i32, Vec<u8>)>> {
        let peer = self.channel_peer()?;
        let mut best: Option<(i32, Media)> = None;
        fn consider(best: &mut Option<(i32, Media)>, m: &grammers_client::message::Message) {
            if let Some(Media::Document(d)) = m.media()
                && d.name() == Some(INDEX_FILE_NAME) && best.as_ref().is_none_or(|(id, _)| m.id() > *id) {
                    *best = Some((m.id(), Media::Document(d)));
                }
        }
        // recent timeline first (search lags right after an upload), then search
        let mut it = self.client.iter_messages(peer).limit(30);
        while let Some(m) = it.next().await? {
            consider(&mut best, &m);
        }
        if best.is_none() {
            let mut s = self.client.search_messages(peer).query(INDEX_FILE_NAME).limit(30);
            while let Some(m) = s.next().await? {
                consider(&mut best, &m);
            }
        }
        let Some((id, media)) = best else { return Ok(None) }; // a new, empty drive
        if known.is_some_and(|k| id <= k) {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        let mut dl = self.client.iter_download(&media);
        while let Some(c) = dl.next().await? {
            bytes.extend(c);
        }
        Ok(Some((id, bytes)))
    }

    // ---------------- reading ----------------

    async fn media(&self, part: &Part, fresh: bool) -> Result<Media> {
        let key = (part.chat.clone(), part.msg_id);
        if !fresh
            && let Some((m, at)) = self.msgs.lock().await.get(&key)
                && at.elapsed() < MSG_TTL {
                    return Ok(m.clone());
                }
        let peer = if part.chat.as_ref().is_some_and(|c| c.kind == "self") {
            // grammers only returns messages whose chat equals the one asked for, and the
            // "self" placeholder never equals the real chat id: ask with the real user id
            PeerRef { id: self.my_id().await?, auth: PeerAuth::from_hash(0) }
        } else {
            self.peer_of(&part.chat)?
        };
        let msg = self.client.get_messages_by_id(peer, &[part.msg_id]).await?.into_iter().next().flatten();
        let media = msg.and_then(|m| m.media()).ok_or("message not found (was it deleted on Telegram?)")?;
        self.msgs.lock().await.insert(key, (media.clone(), Instant::now()));
        Ok(media)
    }

    /// One grammers request: piece number `n` (HALF bytes each) of the media.
    async fn piece(&self, media: &Media, n: u64) -> std::result::Result<Vec<u8>, InvocationError> {
        let mut dl = self.client.iter_download(media).chunk_size(HALF as i32).skip_chunks(n as i32);
        Ok(dl.next().await?.unwrap_or_default())
    }

    /// Chunk number `idx` (1 MiB each) of a part. grammers asks for at most 512 KiB at a time,
    /// so the two halves are requested together: one round trip per chunk.
    pub async fn chunk(&self, part: &Part, idx: u64) -> Result<Vec<u8>> {
        let mut fresh = false;
        let mut last: Option<InvocationError> = None;
        let second_half = part.size > idx * CHUNK as u64 + HALF as u64;
        let _reading = Reading::start(&self.traffic);
        for attempt in 0..5u64 {
            let media = self.media(part, fresh).await?;
            let got = if second_half {
                let (a, b) = tokio::join!(self.piece(&media, idx * 2), self.piece(&media, idx * 2 + 1));
                a.and_then(|mut a| b.map(|b| { a.extend(b); a }))
            } else {
                self.piece(&media, idx * 2).await
            };
            match got {
                Ok(b) => return Ok(b),
                Err(e) if rpc_name(&e).is_some_and(|n| n.starts_with("FILE_REFERENCE")) => fresh = true,
                Err(e) => {
                    tokio::time::sleep(Duration::from_millis(500 * (attempt + 1))).await;
                    last = Some(e);
                }
            }
        }
        Err(last.map(|e| e.to_string()).unwrap_or_else(|| "download failed".into()).into())
    }
}

// ---------------- Saved Messages ----------------

/// File extension for a mime type, for files sent without a name.
fn ext_for(mime: &str) -> &'static str {
    match mime {
        "image/jpeg" => ".jpg",
        "image/png" => ".png",
        "image/webp" => ".webp",
        "image/gif" => ".gif",
        "video/mp4" => ".mp4",
        "video/quicktime" => ".mov",
        "video/x-matroska" => ".mkv",
        "video/webm" => ".webm",
        "audio/mpeg" => ".mp3",
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => ".m4a",
        "audio/ogg" => ".ogg",
        "audio/flac" | "audio/x-flac" => ".flac",
        "application/pdf" => ".pdf",
        "application/zip" => ".zip",
        _ => "",
    }
}

/// A name that is valid on Windows and Linux (like the Windows app's `nomeSeguro`).
fn safe_name(s: &str, fallback: &str) -> String {
    let mut n: String = s.chars().map(|c| if "<>:\"/\\|?*".contains(c) || c.is_control() { '_' } else { c }).collect();
    n = n.split_whitespace().collect::<Vec<_>>().join(" ");
    let n = n.trim_end_matches(['.', ' ']).to_string();
    let n = if n.is_empty() { fallback.to_string() } else { n };
    if n.chars().count() > 150 {
        let ext: String = n.rfind('.').map(|i| n[i..].chars().take(12).collect()).unwrap_or_default();
        let keep = 150 - ext.chars().count();
        return n.chars().take(keep).collect::<String>() + &ext;
    }
    n
}

/// What the drive shows for a message's media (None: not a file, or a sticker/GIF/voice/round video).
fn saved_file(m: &grammers_client::message::Message) -> Option<crate::drive::SavedFile> {
    let date = m.date();
    let stamp = date.strftime("%Y-%m-%d_%H%M%S").to_string();
    let (name, size) = match m.media()? {
        Media::Photo(p) => (format!("photo_{stamp}_{}.jpg", m.id()), p.size()? as u64),
        Media::Document(d) => {
            let tl::enums::Document::Document(doc) = d.raw.document.as_ref()? else { return None };
            let mut audio = None;
            let mut video = false;
            for a in &doc.attributes {
                match a {
                    tl::enums::DocumentAttribute::Sticker(_) | tl::enums::DocumentAttribute::Animated => return None,
                    tl::enums::DocumentAttribute::Audio(x) if x.voice => return None,
                    tl::enums::DocumentAttribute::Audio(x) => audio = Some(x),
                    tl::enums::DocumentAttribute::Video(x) if x.round_message => return None,
                    tl::enums::DocumentAttribute::Video(_) => video = true,
                    _ => {}
                }
            }
            let mime = doc.mime_type.split(';').next().unwrap_or("").trim().to_lowercase();
            let ext = ext_for(&mime);
            let name = match d.name().filter(|n| !n.is_empty()) {
                Some(n) => n.to_string(),
                None => match audio.map(|a| [a.performer.clone(), a.title.clone()].into_iter().flatten().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" - ")).filter(|x| !x.is_empty()) {
                    Some(t) => format!("{t}{}", if ext.is_empty() { ".mp3" } else { ext }),
                    None => format!("{}_{stamp}_{}{ext}", if video { "video" } else if audio.is_some() { "audio" } else { "file" }, m.id()),
                },
            };
            (name, doc.size.max(0) as u64)
        }
        _ => return None,
    };
    if size == 0 {
        return None;
    }
    Some(crate::drive::SavedFile {
        msg_id: m.id(),
        name: safe_name(&name, &format!("file_{}", m.id())),
        size,
        date_ms: date.as_millisecond(),
        ours: m.text().starts_with("📁 "),
    })
}

impl Tg {
    /// Photos, videos, documents and music in Saved Messages newer than message `after`.
    pub async fn saved_files(&self, after: i32) -> Result<Vec<crate::drive::SavedFile>> {
        use tl::enums::MessagesFilter as F;
        let mut out: HashMap<i32, crate::drive::SavedFile> = HashMap::new();
        for filter in [F::InputMessagesFilterPhotoVideo, F::InputMessagesFilterDocument, F::InputMessagesFilterMusic] {
            let mut it = self.client.search_messages(PeerId::self_user().to_ambient_ref()).filter(filter);
            while let Some(m) = it.next().await? {
                if m.id() <= after {
                    break; // newest first: everything after this was seen before
                }
                if let Some(f) = saved_file(&m) {
                    out.insert(f.msg_id, f);
                }
            }
        }
        Ok(out.into_values().collect())
    }
}

// ---------------- writing ----------------

const UP_PIECE: u64 = 512 * 1024; // Telegram's largest upload piece
const UP_BIG: u64 = 10 * 1024 * 1024; // above this Telegram wants the "big file" calls
const UP_PARALLEL: usize = 8; // pieces of one file in flight
const UP_IN_FLIGHT: usize = 12; // pieces of all files in flight (when nothing is being read)

fn random_i64() -> i64 {
    let mut b = [0u8; 8];
    if std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b)).is_err() {
        b = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() as u64).to_le_bytes();
    }
    i64::from_le_bytes(b) & i64::MAX
}

impl Tg {
    pub fn peer_for(&self, chat: Option<&ChatRef>) -> Result<PeerRef> {
        self.peer_of(&chat.cloned())
    }

    /// Uploads bytes [offset, offset+len) of a local file as a document; returns the message id.
    pub async fn upload(&self, file: &std::path::Path, offset: u64, len: u64, name: &str, caption: &str, chat: Option<&ChatRef>) -> Result<i32> {
        use std::os::unix::fs::FileExt;
        use std::sync::atomic::{AtomicU64, Ordering};
        let peer = self.peer_for(chat)?;
        let file_id = random_i64();
        let big = len > UP_BIG;
        let pieces = len.div_ceil(UP_PIECE).max(1);
        let f = Arc::new(std::fs::File::open(file)?);
        let next = Arc::new(AtomicU64::new(0));
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..UP_PARALLEL {
            let (f, next, client, traffic) = (Arc::clone(&f), Arc::clone(&next), self.client.clone(), Arc::clone(&self.traffic));
            set.spawn(async move {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= pieces {
                        return Ok::<(), String>(());
                    }
                    let n = UP_PIECE.min(len - i * UP_PIECE) as usize;
                    let mut bytes = vec![0u8; n];
                    f.read_exact_at(&mut bytes, offset + i * UP_PIECE).map_err(|e| e.to_string())?;
                    let _slot = traffic.uploads.acquire().await.map_err(|e| e.to_string())?;
                    let _behind_reads = if traffic.reading.load(Ordering::SeqCst) > 0 {
                        Some(traffic.while_reading.acquire().await.map_err(|e| e.to_string())?)
                    } else {
                        None
                    };
                    let mut tries = 0;
                    loop {
                        let r = if big {
                            client.invoke(&tl::functions::upload::SaveBigFilePart { file_id, file_part: i as i32, file_total_parts: pieces as i32, bytes: bytes.clone() }).await
                        } else {
                            client.invoke(&tl::functions::upload::SaveFilePart { file_id, file_part: i as i32, bytes: bytes.clone() }).await
                        };
                        match r {
                            Ok(true) => break,
                            _ if tries < 6 => {
                                tries += 1;
                                tokio::time::sleep(Duration::from_secs(tries)).await;
                            }
                            Ok(false) => return Err("Telegram refused a piece of the file".into()),
                            Err(e) => return Err(e.to_string()),
                        }
                    }
                }
            });
        }
        while let Some(r) = set.join_next().await {
            r.map_err(|e| e.to_string())??;
        }
        let input: tl::enums::InputFile = if big {
            tl::types::InputFileBig { id: file_id, parts: pieces as i32, name: name.to_string() }.into()
        } else {
            tl::types::InputFile { id: file_id, parts: pieces as i32, name: name.to_string(), md5_checksum: String::new() }.into()
        };
        let media: tl::enums::InputMedia = tl::types::InputMediaUploadedDocument {
            nosound_video: false,
            force_file: true,
            spoiler: false,
            file: input,
            thumb: None,
            mime_type: "application/octet-stream".into(),
            attributes: vec![tl::types::DocumentAttributeFilename { file_name: name.to_string() }.into()],
            stickers: None,
            ttl_seconds: None,
            video_cover: None,
            video_timestamp: None,
        }
        .into();
        let msg = self.client.send_message(peer, grammers_client::message::InputMessage::new().text(caption).media(media)).await?;
        Ok(msg.id())
    }

    pub async fn delete(&self, chat: Option<&ChatRef>, ids: &[i32]) -> Result<()> {
        let peer = self.peer_for(chat)?;
        for batch in ids.chunks(100) {
            self.client.delete_messages(peer, batch).await?;
        }
        Ok(())
    }

    /// Saves the index to the channel (like the Windows app: a pinned `teledisco-indice.json`).
    pub async fn save_index(&self, json: &[u8], rev: u64) -> Result<i32> {
        let tmp = crate::config::data_dir().join("index-upload.tmp");
        crate::config::write_private(&tmp, json)?;
        let id = self.upload(&tmp, 0, json.len() as u64, INDEX_FILE_NAME, &format!("{CHANNEL_MARK} index rev {rev}"), None).await;
        let _ = std::fs::remove_file(&tmp);
        let id = id?;
        let peer: tl::enums::InputPeer = self.channel_peer()?.into();
        let _ = self.client.invoke(&tl::functions::messages::UpdatePinnedMessage { silent: true, unpin: false, pm_oneside: false, peer, id }).await;
        Ok(id)
    }

    pub async fn rename_channel(&self, id: i64, hash: i64, title: &str) -> Result<()> {
        let channel = tl::enums::InputChannel::Channel(tl::types::InputChannel { channel_id: id, access_hash: hash });
        self.client.invoke(&tl::functions::channels::EditTitle { channel, title: title.chars().take(128).collect() }).await?;
        Ok(())
    }
}

fn b64url(b: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

fn is_login_token(u: &UpdatesLike) -> bool {
    use tl::enums::{Update, Updates};
    let hit = |list: &[Update]| list.iter().any(|x| matches!(x, Update::LoginToken));
    match u {
        UpdatesLike::Updates(Updates::UpdateShort(s)) => matches!(s.update, Update::LoginToken),
        UpdatesLike::Updates(Updates::Updates(x)) => hit(&x.updates),
        UpdatesLike::Updates(Updates::Combined(x)) => hit(&x.updates),
        _ => false,
    }
}

/// Draws the QR code with explicit black/white colours (works on dark and light terminal themes),
/// two modules per text line using half blocks, so it stays about 22 lines tall.
fn render_qr(url: &str) -> Option<String> {
    let code = qrcode::QrCode::new(url.as_bytes()).ok()?;
    let w = code.width() as isize;
    let colors = code.to_colors();
    let quiet = 2isize;
    let dark = |x: isize, y: isize| x >= 0 && y >= 0 && x < w && y < w && colors[(y * w + x) as usize] == qrcode::Color::Dark;
    let mut out = String::new();
    let mut y = -quiet;
    while y < w + quiet {
        for x in -quiet..w + quiet {
            // upper half = row y (foreground), lower half = row y+1 (background)
            let fg = if dark(x, y) { 30 } else { 97 };
            let bg = if dark(x, y + 1) { 40 } else { 107 };
            out.push_str(&format!("\x1b[{fg};{bg}m\u{2580}"));
        }
        out.push_str("\x1b[0m\n");
        y += 2;
    }
    Some(out)
}

fn show_qr(url: &str) {
    let Some(img) = render_qr(url) else { return };
    print!("\x1b[H\x1b[2J\x1b[3J"); // clear screen and scrollback: only the current code is visible
    println!("Scan with Telegram on your phone: Settings > Devices > Link Desktop Device\n");
    print!("{img}");
    println!("\nThe code refreshes about every 30 s. If it is cut off, make the terminal taller,");
    println!("or use: tg-drive login --phone        (Ctrl+C to cancel)");
}

#[cfg(test)]
mod tests {
    #[test]
    fn qr_fits_a_terminal() {
        let url = format!("tg://login?token={}", super::b64url(&[7u8; 32]));
        let img = super::render_qr(&url).unwrap();
        let lines = img.lines().count();
        assert!(lines <= 24, "QR is {lines} lines tall");
    }
}
