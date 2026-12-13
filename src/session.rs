//! Telegram session kept in a small JSON file instead of grammers' SQLite storage.
//!
//! Only what matters for staying logged in is saved: the home datacenter and the auth key
//! of each datacenter. Peer cache and update state live in memory (this app reads channels
//! through the ids and access hashes stored in the drive index, so it needs neither).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use grammers_session::storages::MemorySession;
use grammers_session::types::{DcOption, PeerId, PeerInfo, UpdateState, UpdatesState};
use grammers_session::{BoxFuture, Session, SessionData};
use serde::{Deserialize, Serialize};

use crate::config::write_private;

#[derive(Serialize, Deserialize, Default)]
struct Saved {
    home_dc: Option<i32>,
    dc_options: HashMap<i32, DcOption>,
}

pub struct FileSession {
    inner: MemorySession,
    saved: Mutex<Saved>,
    path: PathBuf,
}

impl FileSession {
    pub fn open(path: PathBuf) -> FileSession {
        let saved: Saved = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let mut data = SessionData::default();
        if let Some(dc) = saved.home_dc {
            data.home_dc = dc;
        }
        for (id, opt) in &saved.dc_options {
            data.dc_options.insert(*id, opt.clone());
        }
        FileSession { inner: MemorySession::from(data), saved: Mutex::new(saved), path }
    }

    fn persist(&self) {
        let bytes = {
            let s = self.saved.lock().unwrap();
            serde_json::to_vec(&*s)
        };
        match bytes {
            Ok(b) => {
                if let Err(e) = write_private(&self.path, &b) {
                    eprintln!("warning: could not save the session: {e}");
                }
            }
            Err(e) => eprintln!("warning: could not encode the session: {e}"),
        }
    }

    /// Forget the login (used by `logout`).
    pub fn delete(&self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Session for FileSession {
    type Error = <MemorySession as Session>::Error;

    fn home_dc_id(&self) -> Result<i32, Self::Error> {
        self.inner.home_dc_id()
    }

    fn set_home_dc_id(&self, dc_id: i32) -> BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            self.inner.set_home_dc_id(dc_id).await?;
            self.saved.lock().unwrap().home_dc = Some(dc_id);
            self.persist();
            Ok(())
        })
    }

    fn dc_option(&self, dc_id: i32) -> Result<Option<DcOption>, Self::Error> {
        self.inner.dc_option(dc_id)
    }

    fn set_dc_option(&self, dc_option: &DcOption) -> BoxFuture<'_, Result<(), Self::Error>> {
        let opt = dc_option.clone();
        Box::pin(async move {
            self.inner.set_dc_option(&opt).await?;
            self.saved.lock().unwrap().dc_options.insert(opt.id, opt);
            self.persist();
            Ok(())
        })
    }

    fn peer(&self, peer: PeerId) -> BoxFuture<'_, Result<Option<PeerInfo>, Self::Error>> {
        self.inner.peer(peer)
    }

    fn cache_peer(&self, peer: PeerInfo) -> BoxFuture<'_, Result<(), Self::Error>> {
        self.inner.cache_peer(peer)
    }

    fn updates_state(&self) -> BoxFuture<'_, Result<UpdatesState, Self::Error>> {
        self.inner.updates_state()
    }

    fn set_update_state(&self, update: UpdateState) -> BoxFuture<'_, Result<(), Self::Error>> {
        self.inner.set_update_state(update)
    }
}
