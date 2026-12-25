//! The media manager: requests, approval, and the pipeline that turns an
//! approved request into something playable.
//!
//! ```text
//! request ─> approval ─> online   (online.rs)   a link into the mount
//!                          │ kept on the server?
//!                          v
//!                        acquire  (acquire.rs)  torrent / NZB / save the stream
//!                          v
//!                        process  (process.rs)  convert, subtitles, replace the link
//! ```
//!
//! Each stage is a worker that picks up items by their state in the database
//! (`db.rs`) and leaves them in the next one, so stages don't call each
//! other and a restart resumes anywhere. External services sit behind one
//! module each: `meta`, `indexers`, `clients`, `subtitles`, `notify`.

mod acquire;
mod adopt;
mod api;
mod auth;
mod clients;
mod db;
mod error;
mod indexers;
mod lang;
mod library;
mod media;
mod meta;
mod notify;
mod online;
mod process;
mod release;
mod requests;
mod settings;
mod subtitles;
#[cfg(test)]
mod tests;
mod titles;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::Notify;
use tracing::{error, info, warn};
use url::Url;

use crate::catalog::{FileEntry, unix_now};
use crate::config::{Config, PlexConfig, ServerConfig};
use crate::http::Http;
use crate::reader::Reader;
use crate::stream::{Stored, StreamStore};

use db::{Db, Item, Title};
use notify::Message;
use settings::Settings;

/// Folder at the mount root holding streamed titles.
const MOUNT_DIR: &str = "managed";
/// How long activity is remembered.
const KEEP_EVENTS: u64 = 90 * 86_400;

type Files = Vec<(PathBuf, Arc<FileEntry>)>;

/// What the manager needs from the rest of plexstream.
pub struct Host {
    pub http: Http,
    pub reader: Arc<Reader>,
    /// Call it after the set of mounted files changed.
    pub publish: Box<dyn Fn() + Send + Sync>,
    /// The files the configured sources list.
    pub sources: Box<dyn Fn() -> Files + Send + Sync>,
}

pub struct Manager {
    cfg: ServerConfig,
    db: Db,
    settings: RwLock<Arc<Settings>>,
    host: Host,
    /// `[plex]` of the TOML file, used while none is set in the UI.
    plex_toml: Option<PlexConfig>,
    client: reqwest::Client,
    meta: meta::Meta,
    indexers: indexers::Indexers,
    streams: StreamStore,
    transcoder: media::Transcoder,
    subtitles: subtitles::Providers,
    library: library::Library,
    throttle: auth::Throttle,
    plex_pins: api::PlexPins,
    searches: api::Searches,
    api_key: RwLock<String>,
    /// Names this server to plex.tv.
    client_id: String,
    work_dir: PathBuf,
    /// Held while the settings are changed.
    saving: tokio::sync::Mutex<()>,
    /// Held while files in the library change hands, so that a link and the
    /// file replacing it don't get in each other's way.
    shelf: tokio::sync::Mutex<()>,
    /// Held from checking a request to saving it.
    requesting: Mutex<()>,
    /// Where Plex sees the mount.
    mount_path: PathBuf,
    /// Seconds a stream's probe stays good (0 = forever).
    recheck: u64,
    /// Mounted file per item, kept so a stream found again at playback
    /// survives republishing.
    entries: Mutex<HashMap<i64, (u64, Arc<FileEntry>)>>,
    /// Items and downloads being worked on right now.
    busy: Busy,
    wake: Wake,
}

/// Rung when there may be work for a stage; each also looks by itself now
/// and then.
#[derive(Default)]
struct Wake {
    online: Notify,
    acquire: Notify,
    downloads: Notify,
    process: Notify,
    plex: Notify,
}

#[derive(Default)]
struct Busy {
    online: Mutex<HashSet<i64>>,
    acquire: Mutex<HashSet<i64>>,
    adopt: Mutex<HashSet<i64>>,
    copy: Mutex<HashSet<i64>>,
    process: Mutex<HashSet<i64>>,
    /// Requests being decided on.
    decide: Mutex<HashSet<i64>>,
}

/// Marks an id as being worked on until dropped.
struct Claimed<'a>(&'a Mutex<HashSet<i64>>, i64);

impl<'a> Claimed<'a> {
    fn new(set: &'a Mutex<HashSet<i64>>, id: i64) -> Option<Self> {
        // Built only once the claim is ours: dropping a value made for a
        // failed claim would lock the set again and give away the other's.
        let ours = set.lock().unwrap().insert(id);
        ours.then(|| Self(set, id))
    }
}

impl Drop for Claimed<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap().remove(&self.1);
    }
}

impl Manager {
    pub fn new(cfg: &Config, server: &ServerConfig, host: Host) -> Result<Arc<Self>> {
        let state = cfg.state_dir();
        std::fs::create_dir_all(&state).with_context(|| format!("creating {}", state.display()))?;
        let db = Db::open(&state.join("manager.db"))?;
        auth::seed_roles(&db)?;
        let settings = db.setting("settings")?.unwrap_or_default();
        let persistent = |key: &str, bytes| -> Result<String> {
            if let Some(v) = db.setting(key)? {
                return Ok(v);
            }
            let v = auth::random_hex(bytes);
            db.set_setting(key, &v)?;
            Ok(v)
        };
        let api_key = persistent("api_key", 24)?;
        let client_id = persistent("client_id", 16)?;
        let work_dir = server
            .work_dir
            .clone()
            .unwrap_or_else(|| state.join("work"));
        // Half-converted files of the last run are useless.
        let _ = std::fs::remove_dir_all(work_dir.join("convert"));
        for d in ["convert", "online"] {
            let d = work_dir.join(d);
            std::fs::create_dir_all(&d).with_context(|| format!("creating {}", d.display()))?;
        }
        let m = Arc::new(Self {
            streams: StreamStore::new(&host.http, &state.join("managed"))?,
            library: library::Library::new(
                server.library_dir.clone(),
                db.count(
                    "SELECT COUNT(*) FROM items WHERE library_path IS NOT NULL",
                    [],
                )? > 0,
            )?,
            client: reqwest::Client::builder()
                .user_agent(concat!("plexstream/", env!("CARGO_PKG_VERSION")))
                .connect_timeout(Duration::from_secs(10))
                .build()?,
            meta: meta::Meta::new(host.http.client.clone()),
            indexers: indexers::Indexers::new()?,
            transcoder: media::Transcoder::default(),
            subtitles: subtitles::Providers::new()?,
            mount_path: server
                .mount_path
                .clone()
                .unwrap_or_else(|| cfg.mount_point.clone()),
            plex_toml: cfg.plex.clone(),
            recheck: cfg.recheck_days * 86_400,
            cfg: server.clone(),
            settings: RwLock::new(Arc::new(settings)),
            throttle: auth::Throttle::default(),
            plex_pins: api::PlexPins::default(),
            searches: api::searches(),
            entries: Mutex::default(),
            busy: Busy::default(),
            wake: Wake::default(),
            db,
            host,
            api_key: RwLock::new(api_key),
            saving: tokio::sync::Mutex::default(),
            shelf: tokio::sync::Mutex::default(),
            requesting: Mutex::default(),
            client_id,
            work_dir,
        });
        m.recover()?;
        Ok(m)
    }

    /// Put work a restart interrupted back in line.
    fn recover(&self) -> Result<()> {
        self.db.exec(
            "UPDATE items SET local = 'downloaded', local_stage = NULL, progress = 0
             WHERE local = 'processing'",
            [],
        )?;
        // The time we were away doesn't make a download stalled.
        self.db.exec(
            "UPDATE downloads SET moved = ? WHERE state = 'active'",
            [unix_now()],
        )?;
        // Streams found, but not linked into the library yet.
        self.db.exec(
            "UPDATE items SET online_next = 0 WHERE online = 'ready'
             AND (library_path IS NULL OR (storage = 'online' AND local_media IS NOT NULL))",
            [],
        )?;
        Ok(())
    }

    /// Serve the web UI and run the pipeline until the process ends.
    pub async fn run(self: Arc<Self>) -> Result<()> {
        let listener = tokio::net::TcpListener::bind(&self.cfg.listen)
            .await
            .with_context(|| format!("listening on {}", self.cfg.listen))?;
        info!("web UI on http://{}", self.cfg.listen);
        if !auth::any_users(&self.db)? {
            info!("open it to create the admin account");
        }
        if let Err(e) = tokio::process::Command::new("ffprobe")
            .arg("-version")
            .output()
            .await
        {
            error!("ffprobe doesn't run ({e}); titles can't be kept locally without ffmpeg");
        }
        tokio::spawn(online::run(self.clone()));
        tokio::spawn(acquire::run(self.clone()));
        tokio::spawn(acquire::watch_downloads(self.clone()));
        tokio::spawn(process::run(self.clone()));
        tokio::spawn(process::subtitles(self.clone()));
        tokio::spawn(titles::run(self.clone()));
        tokio::spawn(self.clone().scan_plex());
        axum::serve(
            listener,
            api::router(self.clone()).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await?;
        Ok(())
    }

    fn settings(&self) -> Arc<Settings> {
        self.settings.read().unwrap().clone()
    }

    fn save_settings(&self, s: Settings) -> Result<()> {
        self.db.set_setting("settings", &s)?;
        *self.settings.write().unwrap() = Arc::new(s);
        self.meta.clear();
        for n in [&self.wake.online, &self.wake.acquire, &self.wake.process] {
            n.notify_one();
        }
        Ok(())
    }

    /// Log an event, and tell whoever wants to know.
    fn announce(&self, event: &'static str, user: Option<i64>, title: Option<&Title>, text: &str) {
        self.announce_as(
            event,
            user,
            title.map(|t| t.id),
            &title.map(Title::label).unwrap_or_default(),
            text,
        );
    }

    fn announce_as(
        &self,
        event: &'static str,
        user: Option<i64>,
        title: Option<i64>,
        name: &str,
        text: &str,
    ) {
        let line = if name.is_empty() {
            text.to_owned()
        } else {
            format!("{name}: {text}")
        };
        info!("{line}");
        self.db.event(event, user, title, &line);
        notify::send(
            &self.client,
            &self.settings().notifications,
            Message {
                event,
                title: if name.is_empty() { "plexstream" } else { name }.into(),
                text: text.into(),
            },
        );
    }

    // --------------------------------------------------------------- mount

    /// The mounted files of streamed titles, relative to the mount root.
    pub fn files(&self) -> Result<Files> {
        let items = self.db.items("WHERE online_file IS NOT NULL", [])?;
        let mut entries = self.entries.lock().unwrap();
        let mut out = Vec::new();
        for i in &items {
            let Some(f) = &i.online_file else {
                continue;
            };
            let entry = match entries.get(&i.id) {
                Some((checked, e)) if *checked == f.checked => e.clone(),
                _ => {
                    // A new probe can be another file: another cache key.
                    let id = Url::parse(&format!("plexstream://managed/{}/{}", i.id, f.checked))
                        .expect("valid URL");
                    let e = Arc::new(self.streams.entry(id, f, f.checked));
                    entries.insert(i.id, (f.checked, e.clone()));
                    e
                }
            };
            out.push((mount_rel(i, f), entry));
        }
        let ids: HashSet<i64> = items.iter().map(|i| i.id).collect();
        entries.retain(|id, _| ids.contains(id));
        Ok(out)
    }

    fn entry(&self, item: i64) -> Option<Arc<FileEntry>> {
        self.entries.lock().unwrap().get(&item).map(|e| e.1.clone())
    }

    // ---------------------------------------------------------------- plex

    fn plex(&self) -> Option<PlexConfig> {
        let s = self.settings();
        if s.plex.url.is_empty() {
            return self
                .plex_toml
                .clone()
                .map(|p| PlexConfig { path: None, ..p });
        }
        let filled = |v: &String| (!v.is_empty()).then(|| v.clone());
        Some(PlexConfig {
            url: s.plex.url.clone(),
            token: filled(&s.plex.token),
            path: filled(&s.plex.library_path).map(PathBuf::from),
        })
    }

    async fn scan_plex_now(&self) -> Result<()> {
        let Some(plex) = self.plex() else {
            return Ok(());
        };
        let path = plex
            .path
            .clone()
            .unwrap_or_else(|| self.library.root().to_path_buf());
        crate::plex::scan(&self.client, &plex, &path).await?;
        Ok(())
    }

    /// Whether these settings reach a Plex server with our library in it.
    async fn test_plex(&self, s: &settings::Plex) -> Result<String> {
        let path = match s.library_path.as_str() {
            "" => self.library.root(),
            p => p.as_ref(),
        };
        let cfg = PlexConfig {
            url: s.url.clone(),
            token: (!s.token.is_empty()).then(|| s.token.clone()),
            path: None,
        };
        let n = crate::plex::scan(&self.client, &cfg, path).await?;
        if n == 0 {
            anyhow::bail!(
                "connected, but no Plex library has a folder inside {}: add {} and {} there",
                path.display(),
                library::MOVIES,
                library::SHOWS
            );
        }
        Ok(format!("{n} libraries found"))
    }

    /// Ask Plex to look again after the library changed: once for many
    /// changes in a row, and again later if it can't be reached.
    async fn scan_plex(self: Arc<Self>) {
        loop {
            self.wake.plex.notified().await;
            tokio::time::sleep(Duration::from_secs(4)).await;
            for minutes in [1, 5, 15, 60] {
                match self.scan_plex_now().await {
                    Ok(()) => break,
                    Err(e) => {
                        warn!("Plex scan, trying again in {minutes} min: {e:#}");
                        tokio::time::sleep(Duration::from_secs(minutes * 60)).await;
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------- library

    /// Whether the file at `path` is one of ours: the only ones that may be
    /// replaced or deleted. The library folder can hold others.
    fn owns(&self, path: &std::path::Path) -> Result<bool> {
        let path = path.to_string_lossy();
        let known = self.db.count(
            "SELECT COUNT(*) FROM items WHERE library_path = ? AND local_media IS NOT NULL",
            [&path],
        )?;
        // Put there right before a crash.
        Ok(known > 0 || self.db.setting::<String>("placing")?.as_deref() == Some(&*path))
    }

    /// Delete the files `old` had, except those an item still uses (an
    /// episode can share its file with the next one). Items in `gone` don't
    /// count.
    fn delete_unused(&self, title: i64, old: &[&Item], gone: &[i64]) -> Result<()> {
        fn files(i: &Item) -> impl Iterator<Item = &String> {
            i.library_path.iter().chain(i.subs.iter().map(|s| &s.path))
        }
        let mut now = self.db.title_items(title)?;
        now.retain(|i| !gone.contains(&i.id));
        let used: HashSet<&String> = now.iter().flat_map(files).collect();
        for p in old.iter().flat_map(|i| files(i)) {
            if !used.contains(p) {
                self.library.remove(p.as_ref())?;
            }
        }
        Ok(())
    }

    /// Delete an item's video (link or file) and subtitles from the library.
    /// A file shared with other episodes stays until the last one lets go.
    /// (Hold `shelf`.)
    fn remove_from_library(&self, item: &Item) -> Result<()> {
        if item.library_path.is_none() {
            return Ok(());
        }
        self.delete_unused(item.title_id, &[item], &[item.id])?;
        self.db.exec(
            "UPDATE items SET library_path = NULL, subs = '[]', local_media = NULL WHERE id = ?",
            [item.id],
        )?;
        Ok(())
    }
}

/// `managed/<item>/video.<ext>`. Without the title's name, because links
/// lead here and names get corrected.
fn mount_rel(i: &Item, f: &Stored) -> PathBuf {
    PathBuf::from(MOUNT_DIR)
        .join(i.id.to_string())
        .join(format!("video.{}", f.ext))
}

/// Seconds to wait after the `tries`th failure: `first`, doubling up to a day.
fn backoff(first: u64, tries: u32) -> u64 {
    first.saturating_mul(1 << tries.min(16)).min(86_400)
}

/// Today, as air dates are written.
fn today() -> String {
    crate::dates::iso_date(unix_now())
}
