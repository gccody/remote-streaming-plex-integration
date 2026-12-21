//! Sonarr / Radarr integration.
//!
//! plexstream poses as two things the *arrs already know how to use:
//!
//! - a **Newznab indexer** (`newznab.rs`): searches by TMDB/TVDB id (or
//!   name) answer with one release per movie or aired episode that a stream
//!   provider has, named the way Sonarr and Radarr parse releases;
//! - a **SABnzbd download client** (`sab.rs`): grabbing one of those
//!   releases finds and probes the stream (as the catalog does), adds it to
//!   the mount under `arr/<job>/`, and "completes" the download with a
//!   symlink to that file in `complete_dir`.
//!
//! Sonarr and Radarr then import the symlink like any download: they move
//! the link (never the bytes) into their root folders and rename it. Nothing
//! is downloaded; Plex reads through the link into the mount as before.
//! With tags on the indexer and the download client, only the series and
//! movies carrying that tag use plexstream.

mod meta;
mod newznab;
mod sab;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use axum::body::Body;
use axum::extract::{FromRequest, Multipart, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures::StreamExt;
use moka::future::Cache;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};
use url::Url;

use crate::catalog::{self, FileEntry, hash, unix_now};
use crate::config::{ArrConfig, Config};
use crate::http::{Headers, Http};
use crate::naming;
use crate::resolve::{self, DEFAULT_PROVIDERS, Provider, Resolve};

use meta::Meta;

/// Folder at the mount root holding grabbed titles.
pub const MOUNT_DIR: &str = "arr";
/// The longest finding and probing one grabbed title may take.
const GRAB_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// How often grabbed titles are re-checked and unused ones dropped.
const MAINTAIN_EVERY: Duration = Duration::from_secs(30 * 60);
/// A grab no library link points to is dropped only this long after it
/// finished (the *arr may not have imported it yet).
const UNLINKED_GRACE: u64 = 24 * 3600;

/// What a release is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Want {
    Movie {
        tmdb: u64,
    },
    Episode {
        tmdb: u64,
        season: u32,
        episode: u32,
    },
}

impl Want {
    fn tmdb(&self) -> u64 {
        match *self {
            Want::Movie { tmdb } | Want::Episode { tmdb, .. } => tmdb,
        }
    }

    fn episode(&self) -> Option<(u32, u32)> {
        match *self {
            Want::Movie { .. } => None,
            Want::Episode {
                season, episode, ..
            } => Some((season, episode)),
        }
    }

    /// The release id used in indexer links and NZBs: `movie-550`,
    /// `tv-1396-1-2` (`-<tvdb>` appended when known).
    fn id(&self, tvdb: Option<u64>) -> String {
        let mut s = match *self {
            Want::Movie { tmdb } => format!("movie-{tmdb}"),
            Want::Episode {
                tmdb,
                season,
                episode,
            } => format!("tv-{tmdb}-{season}-{episode}"),
        };
        if let Some(t) = tvdb {
            s += &format!("-{t}");
        }
        s
    }

    fn parse_id(s: &str) -> Option<(Want, Option<u64>)> {
        let parts: Vec<&str> = s.trim().split('-').collect();
        let n = |i: usize| parts.get(i).and_then(|p| p.parse::<u64>().ok());
        match *parts.first()? {
            "movie" => Some((Want::Movie { tmdb: n(1)? }, None)),
            "tv" => Some((
                Want::Episode {
                    tmdb: n(1)?,
                    season: u32::try_from(n(2)?).ok()?,
                    episode: u32::try_from(n(3)?).ok()?,
                },
                n(4),
            )),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Queued,
    Downloading,
    Completed,
    Failed,
}

/// A grabbed title's stream, as probed.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Stored {
    ext: String,
    size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_type: Option<String>,
    stream: Url,
    #[serde(default, skip_serializing_if = "Headers::is_empty")]
    stream_headers: Headers,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    segments_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    index_file: Option<String>,
    resolve: Resolve,
    /// Unix seconds of the last successful probe.
    checked: u64,
    /// Which provider it came from.
    label: String,
}

/// One grab ("download") from Sonarr or Radarr.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Job {
    id: String,
    /// The release name (also the name of the job folder and the file).
    title: String,
    category: String,
    want: Want,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tvdb: Option<u64>,
    added: u64,
    status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// Unix seconds when it completed or failed.
    #[serde(default)]
    finished: u64,
    /// Removed from the download client's history (imported, or given up
    /// on). The file stays mounted: the library links to it.
    #[serde(default)]
    hidden: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file: Option<Stored>,
}

#[derive(Default, Serialize, Deserialize)]
struct SavedState {
    jobs: Vec<Job>,
}

pub struct Arr {
    cfg: ArrConfig,
    api_key: String,
    http: Http,
    meta: Meta,
    providers: Vec<Provider>,
    state_path: PathBuf,
    segments_dir: PathBuf,
    index_dir: PathBuf,
    /// Where Sonarr, Radarr and Plex see the mount.
    mount_path: PathBuf,
    /// Seconds a probe stays good (0 = never re-checked).
    recheck: u64,
    jobs: Mutex<BTreeMap<String, Job>>,
    /// Mounted file per job, kept so a re-resolved stream survives republishing.
    entries: Mutex<HashMap<String, (u64, Arc<FileEntry>)>>,
    /// Whether a provider offers a title, by (TMDB id, episode).
    offered: Cache<(u64, Option<(u32, u32)>), bool>,
    on_change: Box<dyn Fn() + Send + Sync>,
    next_id: AtomicU64,
}

impl Arr {
    /// `on_change` is called whenever the set of mounted files changes.
    pub fn new(
        cfg: &Config,
        arr: &ArrConfig,
        http: &Http,
        on_change: impl Fn() + Send + Sync + 'static,
    ) -> Result<Arc<Self>> {
        let dir = cfg.state_dir().join("arr");
        let (segments_dir, index_dir) = (dir.join("segments"), dir.join("index"));
        for d in [&segments_dir, &index_dir] {
            std::fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
        }
        std::fs::create_dir_all(&arr.complete_dir)
            .with_context(|| format!("creating {}", arr.complete_dir.display()))?;
        let state_path = dir.join("jobs.json");
        let saved: SavedState = match std::fs::read(&state_path) {
            Ok(b) => serde_json::from_slice(&b)
                .with_context(|| format!("reading {}", state_path.display()))?,
            Err(_) => SavedState::default(),
        };
        let jobs = saved.jobs.into_iter().map(|j| (j.id.clone(), j)).collect();
        Ok(Arc::new(Self {
            cfg: arr.clone(),
            api_key: arr.api_key().unwrap_or_default(),
            // Its own index folder, so the catalog's pruning leaves it alone.
            http: http.clone().with_index_dir(index_dir.clone()),
            meta: Meta::new(http.clone()),
            providers: DEFAULT_PROVIDERS.to_vec(),
            state_path,
            segments_dir,
            index_dir,
            mount_path: arr
                .mount_path
                .clone()
                .unwrap_or_else(|| cfg.mount_point.clone()),
            recheck: cfg.recheck_days * 86_400,
            jobs: Mutex::new(jobs),
            entries: Mutex::default(),
            offered: Cache::builder()
                .max_capacity(100_000)
                .time_to_live(Duration::from_secs(2 * 3600))
                .build(),
            on_change: Box::new(on_change),
            next_id: AtomicU64::new(0),
        }))
    }

    /// Serve the API and look after grabbed titles until the process ends.
    pub async fn run(self: Arc<Self>) -> Result<()> {
        // Grabs a restart interrupted start over.
        let unfinished: Vec<String> = self
            .jobs
            .lock()
            .unwrap()
            .values()
            .filter(|j| matches!(j.status, Status::Queued | Status::Downloading))
            .map(|j| j.id.clone())
            .collect();
        for id in unfinished {
            tokio::spawn(self.clone().grab(id));
        }
        tokio::spawn(self.clone().maintain());

        let app = axum::Router::new().fallback(api).with_state(self.clone());
        let listener = tokio::net::TcpListener::bind(&self.cfg.listen)
            .await
            .with_context(|| format!("listening on {}", self.cfg.listen))?;
        info!(
            "Sonarr/Radarr API (Newznab indexer + SABnzbd client) on http://{}/api",
            self.cfg.listen
        );
        axum::serve(listener, app).await?;
        Ok(())
    }

    fn key_ok(&self, params: &HashMap<String, String>) -> bool {
        params.get("apikey").is_some_and(|k| *k == self.api_key)
    }

    /// The mounted files of finished grabs, relative to the mount root.
    pub fn files(&self) -> Vec<(PathBuf, Arc<FileEntry>)> {
        let jobs = self.jobs.lock().unwrap();
        let mut entries = self.entries.lock().unwrap();
        let mut out = Vec::new();
        for job in jobs.values() {
            let (Status::Completed, Some(f)) = (job.status, &job.file) else {
                continue;
            };
            let entry = match entries.get(&job.id) {
                Some((checked, e)) if *checked == f.checked => e.clone(),
                _ => {
                    let e = Arc::new(self.entry(job, f));
                    entries.insert(job.id.clone(), (f.checked, e.clone()));
                    e
                }
            };
            out.push((mount_rel(job, f), entry));
        }
        entries.retain(|id, _| jobs.contains_key(id));
        out
    }

    fn entry(&self, job: &Job, f: &Stored) -> FileEntry {
        let id = Url::parse(&format!("plexstream://arr/{}", job.id)).expect("valid URL");
        let mut e = FileEntry::new(
            hash(id.as_str()),
            id,
            f.size,
            UNIX_EPOCH + Duration::from_secs(job.finished.max(job.added)),
            f.stream.clone(),
            Http::header_map(&f.stream_headers).unwrap_or_default(),
            f.segments_file.as_ref().map(|s| self.segments_dir.join(s)),
        );
        e.resolve = Some(f.resolve.clone());
        e
    }

    fn save(&self) {
        let state = SavedState {
            jobs: self.jobs.lock().unwrap().values().cloned().collect(),
        };
        let tmp = self.state_path.with_extension("json.tmp");
        let r = serde_json::to_vec(&state)
            .map_err(anyhow::Error::from)
            .and_then(|b| Ok(std::fs::write(&tmp, b)?))
            .and_then(|()| Ok(std::fs::rename(&tmp, &self.state_path)?));
        if let Err(e) = r {
            warn!("saving {}: {e:#}", self.state_path.display());
        }
    }

    fn update(&self, id: &str, f: impl FnOnce(&mut Job)) {
        if let Some(j) = self.jobs.lock().unwrap().get_mut(id) {
            f(j);
        }
    }

    /// Start a grab of `want` named `title`. Returns the job id.
    fn add(self: &Arc<Self>, want: Want, tvdb: Option<u64>, title: &str, category: &str) -> String {
        let n = self.next_id.fetch_add(1, Ordering::Relaxed);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let id = format!(
            "plexstream_{:012x}",
            hash(&format!("{title}{}{n}", now.as_nanos())) & 0xffff_ffff_ffff
        );
        let job = Job {
            id: id.clone(),
            title: file_safe(title),
            category: category.to_owned(),
            want,
            tvdb,
            added: now.as_secs(),
            status: Status::Queued,
            error: None,
            finished: 0,
            hidden: false,
            file: None,
        };
        info!("grab {id}: {title} ({})", want.id(tvdb));
        self.jobs.lock().unwrap().insert(id.clone(), job);
        self.save();
        tokio::spawn(self.clone().grab(id.clone()));
        id
    }

    /// Find and probe a job's stream, mount it, and link it into `complete_dir`.
    async fn grab(self: Arc<Self>, id: String) {
        let Some(want) = self.jobs.lock().unwrap().get(&id).map(|j| j.want) else {
            return;
        };
        self.update(&id, |j| j.status = Status::Downloading);
        let result = match tokio::time::timeout(GRAB_TIMEOUT, self.fetch(want)).await {
            Ok(r) => r,
            Err(_) => Err(anyhow::anyhow!(
                "no stream within {} min",
                GRAB_TIMEOUT.as_secs() / 60
            )),
        };
        // Cancelled (deleted from the queue) while it ran.
        if !self.jobs.lock().unwrap().contains_key(&id) {
            return;
        }
        match result {
            Ok(stored) => {
                info!(
                    "grab {id}: {} bytes via {} ({})",
                    stored.size, stored.label, stored.stream
                );
                self.update(&id, |j| j.file = Some(stored));
                // Mount it first: the link must lead somewhere when the
                // *arr sees it.
                self.update(&id, |j| j.status = Status::Completed);
                (self.on_change)();
                let job = self.jobs.lock().unwrap().get(&id).cloned();
                if let Some(job) = job
                    && let Err(e) = self.link(&job)
                {
                    warn!("grab {id}: {e:#}");
                    self.update(&id, |j| {
                        j.status = Status::Failed;
                        j.error = Some(format!("{e:#}"));
                    });
                    (self.on_change)();
                }
            }
            Err(e) => {
                warn!("grab {id} failed: {e:#}");
                self.update(&id, |j| {
                    j.status = Status::Failed;
                    j.error = Some(format!("{e:#}"));
                });
            }
        }
        self.update(&id, |j| j.finished = unix_now());
        self.save();
    }

    async fn fetch(&self, want: Want) -> Result<Stored> {
        let runtime = self.runtime(want).await;
        let r = Resolve::Tmdb {
            tmdb: want.tmdb(),
            episode: want.episode(),
            providers: self.providers.clone(),
            runtime,
        };
        self.probe(r).await
    }

    async fn probe(&self, r: Resolve) -> Result<Stored> {
        let o = resolve::open(&self.http, &r, &Headers::new(), None).await?;
        let (segments_file, index_file) =
            catalog::store_segments(&self.segments_dir, &o.probe).await?;
        Ok(Stored {
            ext: naming::extension(&o.url, o.probe.content_type.as_deref()),
            size: o.probe.size,
            content_type: o.probe.content_type,
            stream: o.url,
            stream_headers: o.headers,
            segments_file,
            index_file,
            resolve: r,
            checked: unix_now(),
            label: o.label,
        })
    }

    /// Minutes, to tell the title from a preview cut.
    async fn runtime(&self, want: Want) -> Option<u32> {
        match want {
            Want::Movie { tmdb } => self.meta.movie(tmdb).await.ok()?.runtime,
            Want::Episode {
                tmdb,
                season,
                episode,
            } => {
                let eps = self.meta.season(tmdb, season).await.ok();
                let ep = eps
                    .into_iter()
                    .flatten()
                    .find(|e| e.episode == episode)
                    .and_then(|e| e.runtime);
                match ep {
                    Some(r) => Some(r),
                    None => self.meta.show(tmdb).await.ok()?.runtime,
                }
            }
        }
    }

    fn job_dir(&self, job: &Job) -> PathBuf {
        let cat = if job.category.is_empty() || job.category == "*" {
            "default"
        } else {
            &job.category
        };
        self.cfg.complete_dir.join(file_safe(cat)).join(&job.title)
    }

    /// Put the "downloaded" file in place: a symlink into the mount.
    fn link(&self, job: &Job) -> Result<()> {
        let f = job.file.as_ref().context("nothing to link")?;
        let dir = self.job_dir(job);
        if dir.exists() {
            std::fs::remove_dir_all(&dir).with_context(|| format!("clearing {}", dir.display()))?;
        }
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let link = dir.join(format!("{}.{}", job.title, f.ext));
        let target = self.mount_path.join(mount_rel(job, f));
        std::os::unix::fs::symlink(&target, &link)
            .with_context(|| format!("linking {} -> {}", link.display(), target.display()))?;
        debug!("linked {} -> {}", link.display(), target.display());
        Ok(())
    }

    /// Forget a job's queue/history entry (`mode=queue|history&name=delete`).
    fn remove(&self, id: &str, del_files: bool) -> bool {
        let job = {
            let mut jobs = self.jobs.lock().unwrap();
            match jobs.get(id).map(|j| j.status) {
                None => return false,
                // A finished grab stays mounted: the library links to it.
                Some(Status::Completed) => {
                    let j = jobs.get_mut(id).unwrap();
                    j.hidden = true;
                    j.clone()
                }
                // Cancelled or failed: nothing links to it.
                Some(_) => jobs.remove(id).unwrap(),
            }
        };
        let dir = self.job_dir(&job);
        if (del_files || job.status != Status::Completed)
            && dir.exists()
            && let Err(e) = std::fs::remove_dir_all(&dir)
        {
            warn!("removing {}: {e}", dir.display());
        }
        info!("removed {id} ({}) from the download client", job.title);
        self.save();
        true
    }

    /// A minute after startup and every half hour: re-check grabbed streams that are due, and drop
    /// grabs the library no longer links to.
    async fn maintain(self: Arc<Self>) {
        // First pass soon after startup, then every half hour.
        tokio::time::sleep(Duration::from_secs(60)).await;
        loop {
            self.recheck_due().await;
            self.drop_unlinked();
            self.prune();
            tokio::time::sleep(MAINTAIN_EVERY).await;
        }
    }

    async fn recheck_due(&self) {
        if self.recheck == 0 {
            return;
        }
        let now = unix_now();
        let due: Vec<(String, Resolve)> = self
            .jobs
            .lock()
            .unwrap()
            .values()
            .filter_map(|j| {
                let f = j.file.as_ref()?;
                (j.status == Status::Completed && now.saturating_sub(f.checked) >= self.recheck)
                    .then(|| (j.id.clone(), f.resolve.clone()))
            })
            .collect();
        let mut changed = false;
        for (id, r) in due {
            match tokio::time::timeout(GRAB_TIMEOUT, self.probe(r)).await {
                Ok(Ok(stored)) => {
                    debug!("re-checked {id}: {} bytes", stored.size);
                    self.update(&id, |j| j.file = Some(stored));
                    changed = true;
                }
                Ok(Err(e)) => warn!("re-checking {id} failed, keeping it: {e:#}"),
                Err(_) => warn!("re-checking {id} timed out, keeping it"),
            }
        }
        if changed {
            self.save();
            (self.on_change)();
        }
    }

    /// Drop finished grabs that left the download client's history and that
    /// no link in `library_dirs` points to (deleted or upgraded in the *arr).
    fn drop_unlinked(&self) {
        if self.cfg.library_dirs.is_empty() {
            return;
        }
        let root = self.mount_path.join(MOUNT_DIR);
        let mut linked = HashSet::new();
        for dir in &self.cfg.library_dirs {
            // Can't see a library folder: don't guess what it links to.
            if let Err(e) = collect_links(dir, &root, &mut linked, 0) {
                warn!("not dropping unlinked grabs: {}: {e}", dir.display());
                return;
            }
        }
        let now = unix_now();
        let dropped: Vec<String> = {
            let mut jobs = self.jobs.lock().unwrap();
            let gone: Vec<String> = jobs
                .values()
                .filter(|j| {
                    j.hidden
                        && now.saturating_sub(j.finished) > UNLINKED_GRACE
                        && !linked.contains(&j.id)
                })
                .map(|j| j.id.clone())
                .collect();
            for id in &gone {
                jobs.remove(id);
            }
            gone
        };
        if !dropped.is_empty() {
            info!(
                "dropped {} grabs nothing in the library links to: {}",
                dropped.len(),
                dropped.join(", ")
            );
            self.save();
            (self.on_change)();
        }
    }

    /// Delete stored segment lists and indexes no job uses.
    fn prune(&self) {
        let jobs = self.jobs.lock().unwrap();
        let files = || jobs.values().filter_map(|j| j.file.as_ref());
        let lists: HashSet<&str> = files().filter_map(|f| f.segments_file.as_deref()).collect();
        let indexes: HashSet<&str> = files().filter_map(|f| f.index_file.as_deref()).collect();
        catalog::prune_stored(&self.segments_dir, &self.index_dir, &lists, &indexes);
    }

    /// Whether a provider offers `want` (checked once per couple of hours).
    /// A lookup that hangs counts as offered: the grab finds out for sure.
    async fn offered(&self, want: Want) -> bool {
        if !self.cfg.check_availability {
            return true;
        }
        let key = (want.tmdb(), want.episode());
        self.offered
            .get_with(key, async {
                let look = resolve::first_offering(&self.http, key.0, key.1, &self.providers);
                match tokio::time::timeout(Duration::from_secs(30), look).await {
                    Ok(p) => {
                        debug!("TMDB {} {:?}: offered by {p:?}", key.0, key.1);
                        p.is_some()
                    }
                    Err(_) => true,
                }
            })
            .await
    }

    /// Of `wants`, the ones a provider offers (in order).
    async fn filter_offered(&self, wants: Vec<Want>) -> Vec<Want> {
        let checks = futures::stream::iter(wants)
            .map(|w| async move { self.offered(w).await.then_some(w) })
            .buffered(8)
            .collect::<Vec<_>>()
            .await;
        checks.into_iter().flatten().collect()
    }
}

/// `arr/<job>/<release>.<ext>`.
fn mount_rel(job: &Job, f: &Stored) -> PathBuf {
    PathBuf::from(MOUNT_DIR)
        .join(&job.id)
        .join(format!("{}.{}", job.title, f.ext))
}

/// Record the job ids that symlinks under `dir` point to (inside `root`).
fn collect_links(
    dir: &Path,
    root: &Path,
    out: &mut HashSet<String>,
    depth: u32,
) -> std::io::Result<()> {
    if depth > 8 {
        return Ok(());
    }
    for e in std::fs::read_dir(dir)?.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            // Unreadable subfolders are skipped; the root must be readable.
            let _ = collect_links(&e.path(), root, out, depth + 1);
        } else if ft.is_symlink()
            && let Ok(target) = std::fs::read_link(e.path())
            && let Ok(rest) = target.strip_prefix(root)
            && let Some(id) = rest.components().next()
        {
            out.insert(id.as_os_str().to_string_lossy().into_owned());
        }
    }
    Ok(())
}

/// A name safe for one path component.
fn file_safe(s: &str) -> String {
    let s: String = s
        .trim()
        .chars()
        .map(|c| match c {
            '/' | '\\' | '\0' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let s = s.trim_start_matches('.').to_string();
    if s.is_empty() { "untitled".into() } else { s }
}

/// One handler for everything: SABnzbd calls carry `mode`, Newznab calls `t`.
/// Answers on any path ending in `/api` (`/api`, `/sabnzbd/api`...).
async fn api(State(arr): State<Arc<Arr>>, req: Request) -> Response {
    let path = req.uri().path().to_owned();
    if !path.trim_end_matches('/').ends_with("/api") {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    let mut params: HashMap<String, String> = req
        .uri()
        .query()
        .map(|q| {
            url::form_urlencoded::parse(q.as_bytes())
                .into_owned()
                .collect()
        })
        .unwrap_or_default();
    let base = base_url(req.headers(), &path);
    let ctype = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut upload: Option<(Option<String>, Bytes)> = None;
    if ctype.starts_with("multipart/form-data") {
        match Multipart::from_request(req, &()).await {
            Ok(mut m) => {
                while let Ok(Some(field)) = m.next_field().await {
                    let name = field.name().unwrap_or("").to_owned();
                    let file = field.file_name().map(str::to_owned);
                    let Ok(data) = field.bytes().await else { break };
                    if file.is_some() || name == "name" || name == "nzbfile" {
                        upload = Some((file, data));
                    } else {
                        params.insert(name, String::from_utf8_lossy(&data).into_owned());
                    }
                }
            }
            Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        }
    } else if ctype.starts_with("application/x-www-form-urlencoded")
        && let Ok(body) = axum::body::to_bytes(req.into_body(), 1 << 20).await
    {
        params.extend(url::form_urlencoded::parse(&body).into_owned());
    }
    if params.contains_key("mode") {
        sab::handle(&arr, &params, upload).await
    } else {
        newznab::handle(&arr, &params, &base).await
    }
}

/// `http://<host>/<path>`: where this API was reached, for links back to it.
fn base_url(headers: &HeaderMap, path: &str) -> String {
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");
    format!("http://{host}{}", path.trim_end_matches('/'))
}

fn respond(ctype: &'static str, body: String) -> Response {
    Response::builder()
        .header(header::CONTENT_TYPE, ctype)
        .body(Body::from(body))
        .expect("valid response")
}

// ---------------------------------------------------------------- dates

/// Days since 1970-01-01 of a civil date (proleptic Gregorian).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (i64::from(m) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// (year, month, day) of a day count since 1970-01-01.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Unix seconds of a `YYYY-MM-DD` date (midnight UTC).
fn parse_date(s: &str) -> Option<u64> {
    let mut it = s.get(..10)?.split('-');
    let y = it.next()?.parse().ok()?;
    let m = it.next()?.parse().ok()?;
    let d = it.next()?.parse().ok()?;
    u64::try_from(days_from_civil(y, m, d) * 86_400).ok()
}

/// RFC 2822 date, as RSS wants it.
fn rfc2822(unix: u64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = (unix / 86_400) as i64;
    let secs = unix % 86_400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{}, {d:02} {} {y} {:02}:{:02}:{:02} +0000",
        DAYS[days.rem_euclid(7) as usize],
        MONTHS[(m - 1) as usize],
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_ids_round_trip() {
        let m = Want::Movie { tmdb: 550 };
        assert_eq!(m.id(None), "movie-550");
        assert_eq!(Want::parse_id("movie-550"), Some((m, None)));
        let e = Want::Episode {
            tmdb: 1396,
            season: 1,
            episode: 2,
        };
        assert_eq!(e.id(Some(81189)), "tv-1396-1-2-81189");
        assert_eq!(Want::parse_id("tv-1396-1-2-81189"), Some((e, Some(81189))));
        assert_eq!(Want::parse_id("tv-1396-1-2"), Some((e, None)));
        assert_eq!(Want::parse_id("tv-1396"), None);
        assert_eq!(Want::parse_id("nope"), None);
    }

    #[test]
    fn dates() {
        assert_eq!(parse_date("1970-01-01"), Some(0));
        assert_eq!(parse_date("2008-01-20"), Some(1_200_787_200));
        assert_eq!(rfc2822(1_200_787_200), "Sun, 20 Jan 2008 00:00:00 +0000");
        assert_eq!(rfc2822(0), "Thu, 01 Jan 1970 00:00:00 +0000");
        let d = days_from_civil(2026, 12, 21);
        assert_eq!(civil_from_days(d), (2026, 12, 21));
        assert_eq!(parse_date("bad"), None);
    }

    #[test]
    fn file_names_are_safe() {
        assert_eq!(file_safe("A/B\\C"), "A_B_C");
        assert_eq!(file_safe("..x"), "x");
        assert_eq!(file_safe("  "), "untitled");
    }

    #[test]
    fn finds_links_into_the_mount() {
        let dir = std::env::temp_dir().join(format!("plexstream-arr-links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let lib = dir.join("lib/Show/Season 01");
        std::fs::create_dir_all(&lib).unwrap();
        let root = Path::new("/mnt/ps/arr");
        std::os::unix::fs::symlink(root.join("plexstream_1/a.mkv"), lib.join("a.mkv")).unwrap();
        std::os::unix::fs::symlink("/elsewhere/b.mkv", lib.join("b.mkv")).unwrap();
        std::fs::write(lib.join("c.mkv"), b"real").unwrap();
        let mut found = HashSet::new();
        collect_links(&dir.join("lib"), root, &mut found, 0).unwrap();
        assert_eq!(found, HashSet::from(["plexstream_1".to_string()]));
        assert!(collect_links(&dir.join("missing"), root, &mut found, 0).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
