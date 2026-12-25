//! Runs the sources, probes what they found, and turns the result into the
//! list of files the virtual filesystem shows.
//!
//! The last good result of every source is kept on disk, so a restart mounts
//! instantly and a site that is down (or whose layout changed) doesn't make its
//! items vanish from Plex.
//!
//! Built to hold large catalogs:
//! - `catalog.json` keeps one small record per title; HLS segment lists live in
//!   compressed files under `segments/`, loaded only when a title is read.
//! - A title is probed again only once its last check is `recheck_days` old.
//! - A title listed by several sources is probed once (`dedupe`).
//! - A long refresh saves and publishes its progress every few minutes, so a
//!   restart picks up where it stopped and new titles show up as they come.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use futures::StreamExt;
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tracing::{debug, info, warn};
use url::Url;

use crate::config::{Config, SourceConfig};
use crate::http::{Headers, Http, INDEX_EXT, Probe, Segment};
use crate::naming::{self, Media};
use crate::resolve::{self, Resolve};
use crate::sources::{self, Discovered};
use crate::store;

/// How often a running refresh saves and publishes what it has so far.
const CHECKPOINT_EVERY: Duration = Duration::from_secs(300);
/// The longest one title's check may take, waiting for its turn on a busy
/// host included (some hosts stall a request without ever answering).
const CHECK_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// Extension of a stored segment list.
const SEGMENTS_EXT: &str = "segs";
/// A title whose re-checks keep failing is kept until its last good check is
/// this many `recheck_days` old (a host can be down for a day or two).
const KEEP_FAILED_PERIODS: u64 = 3;

/// One file of the virtual filesystem.
#[derive(Debug)]
pub struct FileEntry {
    /// Stable id of the item (hash of its URL), used as the chunk cache key.
    pub id: u64,
    /// The item's URL: the stream itself, or the page it was found on.
    pub url: Url,
    pub size: u64,
    pub mtime: SystemTime,
    /// How to look the stream up again once its signed URL expires.
    pub resolve: Option<Resolve>,
    /// The source's configured headers (sent with every request).
    pub source_headers: Headers,
    /// The stream as probed: its URL, headers and stored segment list.
    stream: Url,
    headers: HeaderMap,
    segments_file: Option<PathBuf>,
    /// A stream found since (by re-resolving), replacing the probed one.
    fresh: RwLock<Option<Arc<Live>>>,
    /// Bumped whenever `fresh` changes.
    generation: AtomicU64,
    /// When the stream was last re-resolved (to avoid hammering a provider).
    pub refreshed: tokio::sync::Mutex<Option<Instant>>,
    /// Unix seconds of the last use through the mount.
    last_read: AtomicU64,
    /// Open file handles in the mount.
    open: AtomicU64,
    /// A read failed and looking the stream up again didn't help.
    broken: AtomicBool,
}

/// Where a file's bytes currently come from.
#[derive(Debug)]
pub struct Live {
    pub url: Url,
    /// HLS streams are exposed as the concatenation of these segments; empty
    /// for ordinary single-URL streams.
    pub segments: Arc<Vec<Segment>>,
    pub headers: HeaderMap,
}

impl FileEntry {
    /// A file whose stream is `stream`, an HLS one when `segments_file` holds
    /// its stored segment list.
    pub fn new(
        id: u64,
        url: Url,
        size: u64,
        mtime: SystemTime,
        stream: Url,
        headers: HeaderMap,
        segments_file: Option<PathBuf>,
    ) -> Self {
        Self {
            id,
            url,
            size,
            mtime,
            resolve: None,
            source_headers: Headers::new(),
            stream,
            headers,
            segments_file,
            fresh: RwLock::new(None),
            generation: AtomicU64::new(0),
            refreshed: tokio::sync::Mutex::new(None),
            last_read: AtomicU64::new(0),
            open: AtomicU64::new(0),
            broken: AtomicBool::new(false),
        }
    }

    /// Note how a read through the mount went.
    pub fn read_done(&self, ok: bool) {
        if ok {
            self.last_read.store(unix_now(), Ordering::Relaxed);
        }
        self.broken.store(!ok, Ordering::Relaxed);
    }

    pub fn opened(&self) {
        self.open.fetch_add(1, Ordering::Relaxed);
    }

    pub fn closed(&self) {
        self.last_read.store(unix_now(), Ordering::Relaxed);
        self.open.fetch_sub(1, Ordering::Relaxed);
    }

    /// Someone may be watching it: it is open, or was used in the last `secs`
    /// seconds. (Reads alone don't tell: we don't see those that the kernel
    /// answers from its cache.)
    pub fn in_use(&self, secs: u64) -> bool {
        self.open.load(Ordering::Relaxed) > 0
            || unix_now().saturating_sub(self.last_read.load(Ordering::Relaxed)) < secs
    }

    pub fn is_broken(&self) -> bool {
        self.broken.load(Ordering::Relaxed)
    }

    /// A file served from a stream already in memory.
    #[cfg(test)]
    pub fn with_live(id: u64, url: Url, size: u64, mtime: SystemTime, live: Live) -> Self {
        let f = Self::new(
            id,
            url,
            size,
            mtime,
            live.url.clone(),
            HeaderMap::new(),
            None,
        );
        f.set_live(live);
        f
    }

    pub fn stream(&self) -> &Url {
        &self.stream
    }

    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    pub fn segments_file(&self) -> Option<&Path> {
        self.segments_file.as_deref()
    }

    /// The stream that replaced the probed one, if any.
    pub fn fresh(&self) -> Option<Arc<Live>> {
        self.fresh.read().unwrap().clone()
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn set_live(&self, live: Live) {
        *self.fresh.write().unwrap() = Some(Arc::new(live));
        self.generation.fetch_add(1, Ordering::AcqRel);
    }
}

/// A probed item, as saved between runs.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Item {
    name: String,
    parents: Vec<String>,
    /// The item's identity: its stream URL, or its page when `resolve` is set.
    url: Url,
    size: u64,
    content_type: Option<String>,
    /// Inline segment list of catalogs written before segment files; moved
    /// to a segment file on load.
    #[serde(default, skip_serializing)]
    segments: Vec<Segment>,
    /// The stored segment list (a file in `segments/`) of an HLS stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    segments_file: Option<String>,
    /// The fast-start index (a file in `index/`) its segment list starts with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    index_file: Option<String>,
    /// Unix seconds when this URL was first seen; becomes the file's mtime.
    first_seen: u64,
    /// Unix seconds of its last successful probe.
    #[serde(default)]
    checked: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resolve: Option<Resolve>,
    /// The resolved stream (when `resolve` is set).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stream: Option<Url>,
    /// Extra headers the resolved stream needs.
    #[serde(default, skip_serializing_if = "Headers::is_empty")]
    stream_headers: Headers,
    /// What the item is, when its source knew exactly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    media: Option<Media>,
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct State {
    /// Last good item list per source name.
    sources: BTreeMap<String, Vec<Item>>,
}

/// A movie (no episode) or an episode, by TMDB id.
type TitleKey = (u64, Option<(u32, u32)>);

fn title_key(resolve: Option<&Resolve>) -> Option<TitleKey> {
    match resolve? {
        Resolve::Tmdb { tmdb, episode, .. } => Some((*tmdb, *episode)),
        Resolve::Site { .. } | Resolve::Direct { .. } => None,
    }
}

/// What one refresh shares between its sources.
struct Run<'a> {
    known: &'a HashMap<Url, Item>,
    /// Which source holds each title.
    claims: Mutex<HashMap<TitleKey, Claim>>,
    /// Items each source has finished so far, in listing order.
    progress: Mutex<HashMap<String, Vec<Item>>>,
}

/// Which source has a title, and (once known) whether it got a stream.
struct Claim {
    owner: String,
    held: watch::Receiver<Option<bool>>,
}

impl Claim {
    /// A title `owner` already has.
    fn held_by(owner: &str) -> Self {
        Self {
            owner: owner.to_owned(),
            held: watch::channel(Some(true)).1,
        }
    }
}

impl Run<'_> {
    /// Claim `key` for `source`, or return None when another source has it.
    /// While another source is still checking it, wait for the outcome, and
    /// take it over if that check fails. The sender reports this source's
    /// own outcome to anyone waiting.
    async fn claim(&self, key: TitleKey, source: &str) -> Option<watch::Sender<Option<bool>>> {
        loop {
            let mut held = {
                let mut claims = self.claims.lock().unwrap();
                match claims.get(&key) {
                    Some(c) if c.owner != source => c.held.clone(),
                    _ => {
                        let (tx, rx) = watch::channel(None);
                        let owner = source.to_owned();
                        claims.insert(key, Claim { owner, held: rx });
                        return Some(tx);
                    }
                }
            };
            debug!("{source}: waiting for another source's check of {key:?}");
            // (An error: the other check stopped without an answer.)
            if held
                .wait_for(Option::is_some)
                .await
                .is_ok_and(|v| *v == Some(true))
            {
                return None;
            }
            let mut claims = self.claims.lock().unwrap();
            if claims.get(&key).is_some_and(|c| c.held.same_channel(&held)) {
                claims.remove(&key);
            }
        }
    }
}

#[derive(Default)]
struct Counts {
    probed: AtomicUsize,
    reused: AtomicUsize,
    kept: AtomicUsize,
    duplicate: AtomicUsize,
}

pub struct Catalog {
    http: Http,
    sources: Vec<SourceConfig>,
    probe_concurrency: usize,
    state_path: PathBuf,
    index_dir: PathBuf,
    segments_dir: PathBuf,
    /// Seconds a check stays good (0 = always probe).
    recheck: u64,
    dedupe: bool,
    state: State,
}

impl Catalog {
    pub fn new(cfg: &Config, http: Http) -> Result<Self> {
        let dir = cfg.state_dir();
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let state_path = dir.join("catalog.json");
        let state = match std::fs::read(&state_path) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                warn!("ignoring unreadable {}: {e}", state_path.display());
                State::default()
            }),
            Err(_) => State::default(),
        };
        let mut catalog = Self {
            http,
            sources: cfg
                .sources
                .iter()
                .filter(|s| s.common().enabled)
                .cloned()
                .collect(),
            probe_concurrency: cfg.http.probe_concurrency.max(1),
            state_path,
            index_dir: cfg.index_dir(),
            segments_dir: cfg.segments_dir(),
            recheck: cfg.recheck_days * 86_400,
            dedupe: cfg.dedupe,
            state,
        };
        if catalog.migrate() {
            catalog.save()?;
        }
        Ok(catalog)
    }

    /// Bring a catalog from an older version up to date: inline segment lists
    /// go to segment files, and uncompressed `.mp4h` indexes get compressed.
    /// Returns true if anything changed.
    fn migrate(&mut self) -> bool {
        let now = unix_now();
        let mut changed = false;
        let (index_dir, segments_dir) = (self.index_dir.clone(), self.segments_dir.clone());
        for items in self.state.sources.values_mut() {
            items.retain_mut(|item| {
                if item.checked == 0 {
                    // Saved by a version that probed every title on every
                    // refresh, so it was checked recently.
                    item.checked = now;
                    changed = true;
                }
                if item.segments.is_empty() {
                    return true;
                }
                changed = true;
                match move_segments(item, &index_dir, &segments_dir) {
                    Ok(()) => true,
                    Err(e) => {
                        warn!("dropping {:?} from the catalog: {e:#}", item.name);
                        false
                    }
                }
            });
        }
        if changed {
            info!("catalog moved to the current format");
        }
        changed
    }

    /// Re-scrape every source and save the result. `checkpoint` gets the
    /// files found so far every few minutes while the refresh runs.
    pub async fn refresh(
        &mut self,
        mut checkpoint: impl FnMut(Vec<(PathBuf, Arc<FileEntry>)>),
    ) -> Result<()> {
        let known: HashMap<Url, Item> = self
            .state
            .sources
            .values()
            .flatten()
            .map(|i| (i.url.clone(), i.clone()))
            .collect();
        let run = Run {
            known: &known,
            claims: Mutex::new(self.claims()),
            progress: Mutex::default(),
        };

        let this = &*self;
        let run = &run;
        let runs = this.sources.iter().map(|src| async move {
            let name = src.common().name.clone();
            let result = match this.run_source(src, run).await {
                // The listing failed but the items it found before may
                // still play: re-check them (fresh links, current probe
                // logic) rather than serving stale data until it's back.
                Err(e) if this.state.sources.get(&name).is_some_and(|v| !v.is_empty()) => {
                    let saved = &this.state.sources[&name];
                    warn!(
                        "source {name}: listing failed ({e:#}); re-checking its {} saved items",
                        saved.len()
                    );
                    Ok(this.reprobe(src, saved, run).await)
                }
                r => r,
            };
            (name, result)
        });
        let results = {
            let work = futures::future::join_all(runs);
            tokio::pin!(work);
            let mut tick = tokio::time::interval_at(
                tokio::time::Instant::now() + CHECKPOINT_EVERY,
                CHECKPOINT_EVERY,
            );
            let mut saved_at = 0;
            loop {
                tokio::select! {
                    r = &mut work => break r,
                    _ = tick.tick() => {
                        let done = run.progress.lock().unwrap().values().map(Vec::len).sum();
                        if done != saved_at {
                            saved_at = done;
                            let state = this.with_progress(&run.progress.lock().unwrap());
                            if let Err(e) = this.write_state(&state) {
                                warn!("saving progress: {e:#}");
                            }
                            info!("refresh in progress: {done} titles checked so far");
                            checkpoint(this.files_of(&state));
                        }
                    }
                }
            }
        };

        for (name, result) in results {
            let previous = self.state.sources.get(&name).map_or(0, Vec::len);
            match result {
                Ok(items) if items.is_empty() && previous > 0 => warn!(
                    "source {name}: found nothing (had {previous} items); keeping the old list in case the site is broken"
                ),
                Ok(items) => {
                    self.state.sources.insert(name, items);
                }
                Err(e) => {
                    warn!("source {name} failed, keeping its {previous} previous items: {e:#}")
                }
            }
        }
        // Forget sources removed from the config.
        let names: HashSet<_> = self
            .sources
            .iter()
            .map(|s| s.common().name.clone())
            .collect();
        self.state.sources.retain(|k, _| names.contains(k));
        self.save()
    }

    /// Which source holds each title now: the first, in config order.
    fn claims(&self) -> HashMap<TitleKey, Claim> {
        let mut claims = HashMap::new();
        for src in &self.sources {
            let name = &src.common().name;
            for item in self.state.sources.get(name).into_iter().flatten() {
                if let Some(k) = title_key(item.resolve.as_ref()) {
                    claims.entry(k).or_insert_with(|| Claim::held_by(name));
                }
            }
        }
        claims
    }

    /// The saved state with the items finished so far swapped in.
    fn with_progress(&self, progress: &HashMap<String, Vec<Item>>) -> State {
        let mut state = self.state.clone();
        for (name, done) in progress {
            let urls: HashSet<&Url> = done.iter().map(|i| &i.url).collect();
            let mut items = done.clone();
            if let Some(old) = self.state.sources.get(name) {
                items.extend(old.iter().filter(|i| !urls.contains(&i.url)).cloned());
            }
            state.sources.insert(name.clone(), items);
        }
        state
    }

    async fn run_source(&self, src: &SourceConfig, run: &Run<'_>) -> Result<Vec<Item>> {
        let found = sources::discover(&self.http, src).await?;
        Ok(self
            .probe_all(src, found, run)
            .await
            .into_iter()
            .flatten()
            .collect())
    }

    /// Probe saved items again; one that fails now is kept as it was.
    async fn reprobe(&self, src: &SourceConfig, saved: &[Item], run: &Run<'_>) -> Vec<Item> {
        let found = saved
            .iter()
            .map(|i| Discovered {
                name: i.name.clone(),
                parents: i.parents.clone(),
                url: i.url.clone(),
                resolve: i.resolve.clone(),
                media: i.media.clone(),
            })
            .collect();
        self.probe_all(src, found, run)
            .await
            .into_iter()
            .zip(saved)
            .map(|(new, old)| new.unwrap_or_else(|| old.clone()))
            .collect()
    }

    /// Check each discovered item (in order; `None` where it is skipped or
    /// failed): reuse a recent check, or probe it.
    async fn probe_all(
        &self,
        src: &SourceConfig,
        found: Vec<Discovered>,
        run: &Run<'_>,
    ) -> Vec<Option<Item>> {
        let name = &src.common().name;
        let headers = &src.common().headers;
        let now = unix_now();
        let counts = Counts::default();
        let counts = &counts;
        let mut out = futures::stream::iter(found.into_iter().enumerate())
            .map(|(i, d): (usize, Discovered)| async move {
                let key = title_key(d.resolve.as_ref()).filter(|_| self.dedupe);
                let mut outcome = None;
                if let Some(k) = key {
                    match run.claim(k, name).await {
                        Some(tx) => outcome = Some(tx),
                        None => {
                            debug!("{name}: {:?} is already in another source", d.name);
                            counts.duplicate.fetch_add(1, Ordering::Relaxed);
                            return (i, None);
                        }
                    }
                }
                let old = run.known.get(&d.url);
                let item = match old {
                    // Recently checked: serve it as saved. (A plain URL with
                    // no way to look it up again is probed every time.)
                    Some(old) if d.resolve.is_some() && self.fresh(old, now) => {
                        counts.reused.fetch_add(1, Ordering::Relaxed);
                        Some(Item {
                            name: d.name,
                            parents: d.parents,
                            resolve: d.resolve,
                            media: d.media,
                            ..old.clone()
                        })
                    }
                    _ => match self.check_in_time(headers, &d, old, now).await {
                        Ok(item) => {
                            counts.probed.fetch_add(1, Ordering::Relaxed);
                            Some(item)
                        }
                        Err(e) => match old {
                            Some(old)
                                if now.saturating_sub(old.checked)
                                    < self.recheck * KEEP_FAILED_PERIODS =>
                            {
                                warn!("re-checking {:?} failed, keeping it: {e:#}", d.name);
                                counts.kept.fetch_add(1, Ordering::Relaxed);
                                Some(old.clone())
                            }
                            _ => {
                                warn!("skipping {:?}: {e:#}", d.name);
                                if let Some(k) = key {
                                    let mut claims = run.claims.lock().unwrap();
                                    if claims.get(&k).is_some_and(|c| &c.owner == name) {
                                        claims.remove(&k);
                                    }
                                }
                                None
                            }
                        },
                    },
                };
                if let Some(tx) = outcome {
                    tx.send_replace(Some(item.is_some()));
                }
                if let Some(item) = &item {
                    let mut progress = run.progress.lock().unwrap();
                    progress.entry(name.clone()).or_default().push(item.clone());
                }
                (i, item)
            })
            // Unordered: one slow title mustn't hold up the ones after it.
            .buffer_unordered(self.probe_concurrency)
            .collect::<Vec<_>>()
            .await;
        out.sort_unstable_by_key(|(i, _)| *i);
        let out: Vec<Option<Item>> = out.into_iter().map(|(_, item)| item).collect();
        let n = |c: &AtomicUsize| c.load(Ordering::Relaxed);
        info!(
            "source {name}: {} playable items ({} probed, {} unchanged, {} kept after a failed re-check, {} already in another source)",
            out.iter().flatten().count(),
            n(&counts.probed),
            n(&counts.reused),
            n(&counts.kept),
            n(&counts.duplicate),
        );
        out
    }

    /// Whether `item`'s last check is recent enough to serve it unprobed.
    fn fresh(&self, item: &Item, now: u64) -> bool {
        self.recheck > 0 && now.saturating_sub(item.checked) < self.recheck
    }

    /// [`Self::check`], given up after [`CHECK_TIMEOUT`].
    async fn check_in_time(
        &self,
        headers: &Headers,
        d: &Discovered,
        old: Option<&Item>,
        now: u64,
    ) -> Result<Item> {
        let started = Instant::now();
        debug!("checking {:?}", d.name);
        let r = tokio::time::timeout(CHECK_TIMEOUT, self.check(headers, d, old, now)).await;
        debug!(
            "checked {:?} in {:.1}s: {}",
            d.name,
            started.elapsed().as_secs_f64(),
            match &r {
                Ok(Ok(_)) => "ok",
                Ok(Err(_)) => "failed",
                Err(_) => "timed out",
            }
        );
        r.unwrap_or_else(|_| {
            Err(anyhow::anyhow!(
                "gave up after {} s",
                CHECK_TIMEOUT.as_secs()
            ))
        })
    }

    /// Probe one item and store its segment list.
    async fn check(
        &self,
        headers: &Headers,
        d: &Discovered,
        old: Option<&Item>,
        now: u64,
    ) -> Result<Item> {
        let (stream, stream_headers, p): (Option<Url>, Headers, Probe) = match &d.resolve {
            None => (
                None,
                Headers::new(),
                self.http.probe(&d.url, headers).await?,
            ),
            Some(r) => {
                let o = resolve::open(&self.http, r, headers, None).await?;
                (Some(o.url), o.headers, o.probe)
            }
        };
        if !p.segments.is_empty() {
            debug!(
                "{}: HLS stream, {} segments, {} bytes",
                d.name,
                p.segments.len(),
                p.size
            );
        }
        let (segments_file, index_file) = store_segments(&self.segments_dir, &p).await?;
        Ok(Item {
            name: d.name.clone(),
            parents: d.parents.clone(),
            url: d.url.clone(),
            size: p.size,
            content_type: p.content_type,
            segments: Vec::new(),
            segments_file,
            index_file,
            first_seen: old.map_or(now, |o| o.first_seen),
            checked: now,
            resolve: d.resolve.clone(),
            stream,
            stream_headers,
            media: d.media.clone(),
        })
    }

    fn save(&self) -> Result<()> {
        self.write_state(&self.state)?;
        self.prune();
        Ok(())
    }

    fn write_state(&self, state: &State) -> Result<()> {
        let tmp = self.state_path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(state)?)?;
        std::fs::rename(&tmp, &self.state_path)?;
        Ok(())
    }

    /// Delete stored indexes and segment lists no saved item uses any more.
    fn prune(&self) {
        let items = || self.state.sources.values().flatten();
        let indexes: HashSet<&str> = items().filter_map(|i| i.index_file.as_deref()).collect();
        let lists: HashSet<&str> = items().filter_map(|i| i.segments_file.as_deref()).collect();
        prune_stored(&self.segments_dir, &self.index_dir, &lists, &indexes);
    }

    /// The files to show, as paths relative to the mount root.
    pub fn files(&self) -> Vec<(PathBuf, Arc<FileEntry>)> {
        self.files_of(&self.state)
    }

    /// Deterministic: sources in config order, items in the order their
    /// source listed them; with `dedupe`, a title shows up once.
    fn files_of(&self, state: &State) -> Vec<(PathBuf, Arc<FileEntry>)> {
        let mut out = Vec::new();
        let mut taken = HashSet::new();
        let mut titles = HashSet::new();
        let mut next_episode: HashMap<String, u32> = HashMap::new();

        for src in &self.sources {
            let common = src.common();
            let Some(items) = state.sources.get(&common.name) else {
                continue;
            };
            for item in items {
                if self.dedupe
                    && let Some(k) = title_key(item.resolve.as_ref())
                    && !titles.insert(k)
                {
                    continue;
                }
                let mut media = item.media.clone().unwrap_or_else(|| {
                    naming::parse(
                        &item.name,
                        &item.parents,
                        common.kind,
                        common.show.as_deref(),
                    )
                });
                if let Media::Episode { show, episode, .. } = &mut media {
                    let counter = next_episode.entry(show.clone()).or_insert(0);
                    if *episode == 0 {
                        *counter += 1;
                        *episode = *counter;
                    } else {
                        *counter = (*counter).max(*episode);
                    }
                }
                let stream = item.stream.as_ref().unwrap_or(&item.url);
                let ext = naming::extension(stream, item.content_type.as_deref());
                let mut path = naming::virtual_path(&media, &ext, None);
                let mut n = 1;
                while !taken.insert(path.clone()) {
                    n += 1;
                    path = naming::virtual_path(&media, &ext, Some(&n.to_string()));
                }
                let mut all_headers = common.headers.clone();
                all_headers.extend(item.stream_headers.clone());
                let mut entry = FileEntry::new(
                    hash(item.url.as_str()),
                    item.url.clone(),
                    item.size,
                    UNIX_EPOCH + Duration::from_secs(item.first_seen),
                    stream.clone(),
                    Http::header_map(&all_headers).unwrap_or_default(),
                    item.segments_file
                        .as_ref()
                        .map(|f| self.segments_dir.join(f)),
                );
                entry.resolve = item.resolve.clone();
                entry.source_headers = common.headers.clone();
                out.push((path, Arc::new(entry)));
            }
        }
        out
    }
}

/// Store a probed HLS stream's segment list in `segments_dir`. Returns the
/// names of the segment file and of the fast-start index it starts with
/// (both `None` for a plain single-URL stream).
pub async fn store_segments(
    segments_dir: &Path,
    p: &Probe,
) -> Result<(Option<String>, Option<String>)> {
    if p.segments.is_empty() {
        return Ok((None, None));
    }
    let index_file = p
        .segments
        .first()
        .filter(|s| s.url.scheme() == "file")
        .and_then(|s| s.url.to_file_path().ok())
        .and_then(|p| file_name(&p));
    let list = serde_json::to_vec(&p.segments)?;
    let path = store::put_async(segments_dir.to_path_buf(), SEGMENTS_EXT, list).await?;
    Ok((file_name(&path), index_file))
}

/// Delete stored segment lists and indexes other than `lists` and `indexes`.
pub fn prune_stored(
    segments_dir: &Path,
    index_dir: &Path,
    lists: &HashSet<&str>,
    indexes: &HashSet<&str>,
) {
    prune_dir(index_dir, &[INDEX_EXT, "mp4h"], indexes);
    prune_dir(segments_dir, &[SEGMENTS_EXT], lists);
}

/// Move an item's inline segment list to a segment file, compressing an
/// uncompressed index it starts with on the way.
fn move_segments(item: &mut Item, index_dir: &Path, segments_dir: &Path) -> Result<()> {
    let mut segments = std::mem::take(&mut item.segments);
    for seg in &mut segments {
        if seg.url.scheme() != "file" {
            continue;
        }
        let path = seg
            .url
            .to_file_path()
            .map_err(|_| anyhow::anyhow!("bad file URL {}", seg.url))?;
        let path = if path.extension().is_some_and(|x| x == "mp4h") {
            let raw =
                std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            let packed = store::put(index_dir, INDEX_EXT, &raw)?;
            seg.url = Url::from_file_path(&packed)
                .map_err(|_| anyhow::anyhow!("bad path {}", packed.display()))?;
            packed
        } else {
            path
        };
        item.index_file = file_name(&path);
    }
    let path = store::put(segments_dir, SEGMENTS_EXT, &serde_json::to_vec(&segments)?)?;
    item.segments_file = file_name(&path);
    Ok(())
}

/// Delete files in `dir` with one of `exts` whose names aren't in `keep`,
/// and temp files left by an interrupted write.
fn prune_dir(dir: &Path, exts: &[&str], keep: &HashSet<&str>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let ours = p
            .extension()
            .and_then(|x| x.to_str())
            .is_some_and(|x| exts.contains(&x));
        let stale = (ours && !keep.contains(name)) || name.ends_with(".tmp");
        if stale && let Err(err) = std::fs::remove_file(&p) {
            warn!("removing {}: {err}", p.display());
        }
    }
}

fn file_name(path: &Path) -> Option<String> {
    path.file_name()?.to_str().map(str::to_owned)
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub fn hash(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn tmp(tag: &str) -> Tmp {
        let dir = std::env::temp_dir().join(format!(
            "plexstream-catalog-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Tmp(dir)
    }

    fn config(dir: &Path, sources: &[&str], extra: &str) -> Config {
        let mut toml = format!(
            "mount_point = \"{0}/mnt\"\nstate_dir = \"{0}/state\"\n{extra}\n",
            dir.display()
        );
        for s in sources {
            toml += &format!("[[sources]]\ntype = \"static\"\nname = \"{s}\"\nitems = []\n");
        }
        toml::from_str(&toml).unwrap()
    }

    fn movie(tmdb: u64, url: &str, checked: u64) -> Item {
        Item {
            name: format!("Movie {tmdb} (2020)"),
            parents: Vec::new(),
            url: Url::parse(url).unwrap(),
            size: 1000,
            content_type: Some("video/mp4".into()),
            segments: Vec::new(),
            segments_file: None,
            index_file: None,
            first_seen: 1,
            checked,
            // No providers: looking it up fails at once, with no network.
            resolve: Some(Resolve::Tmdb {
                tmdb,
                episode: None,
                providers: Vec::new(),
                runtime: None,
            }),
            stream: Some(Url::parse("https://cdn.example/v.mp4").unwrap()),
            stream_headers: Headers::new(),
            media: None,
        }
    }

    fn found(item: &Item) -> Discovered {
        Discovered {
            name: item.name.clone(),
            parents: Vec::new(),
            url: item.url.clone(),
            resolve: item.resolve.clone(),
            media: None,
        }
    }

    fn catalog(cfg: &Config) -> Catalog {
        Catalog::new(cfg, Http::new(&Default::default()).unwrap()).unwrap()
    }

    #[test]
    fn moves_inline_segments_to_files() {
        let t = tmp("migrate");
        let cfg = config(&t.0, &["a"], "");
        let index = cfg.index_dir();
        std::fs::create_dir_all(&index).unwrap();
        let raw_index = index.join("abc.mp4h");
        std::fs::write(&raw_index, b"ftyp moov mdat".repeat(50)).unwrap();

        // A catalog as an older version wrote it: segments inline, no `checked`.
        let mut item = serde_json::to_value(movie(1, "https://site.example/m/1", 0)).unwrap();
        item.as_object_mut().unwrap().remove("checked");
        item["segments"] = serde_json::json!([
            {"url": Url::from_file_path(&raw_index).unwrap(), "offset": 0, "size": 700},
            {"url": "https://cdn.example/seg1.mp4", "offset": 0, "size": 300},
        ]);
        let old = serde_json::json!({"sources": {"a": [item]}});
        std::fs::create_dir_all(cfg.state_dir()).unwrap();
        std::fs::write(cfg.state_dir().join("catalog.json"), old.to_string()).unwrap();

        let c = catalog(&cfg);
        let item = &c.state.sources["a"][0];
        assert!(item.checked > 0);
        assert!(item.segments.is_empty());
        let index_file = item.index_file.as_deref().unwrap();
        assert!(index_file.ends_with(".mp4z"), "{index_file}");
        assert!(!raw_index.exists(), "the uncompressed index is pruned");
        assert_eq!(
            store::get(&index.join(index_file)).unwrap(),
            b"ftyp moov mdat".repeat(50)
        );

        let files = c.files();
        let list = store::get(files[0].1.segments_file().unwrap()).unwrap();
        let list: Vec<Segment> = serde_json::from_slice(&list).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].url.to_file_path().unwrap(), index.join(index_file));
        assert_eq!(list[1].url.as_str(), "https://cdn.example/seg1.mp4");

        // The saved catalog has no inline segments any more.
        let saved = std::fs::read_to_string(cfg.state_dir().join("catalog.json")).unwrap();
        assert!(!saved.contains("seg1.mp4"), "{saved}");
        // And loading it again changes nothing.
        let mut again = catalog(&cfg);
        assert!(!again.migrate());
    }

    #[test]
    fn shows_a_title_once_across_sources() {
        let t = tmp("dedupe");
        let mut c = catalog(&config(&t.0, &["a", "b"], ""));
        c.state.sources.insert(
            "b".into(),
            vec![
                movie(7, "https://b.example/7", 1),
                movie(8, "https://b.example/8", 1),
            ],
        );
        c.state
            .sources
            .insert("a".into(), vec![movie(7, "https://a.example/7", 1)]);
        let files = c.files();
        let urls: Vec<&str> = files.iter().map(|(_, f)| f.url.as_str()).collect();
        assert_eq!(urls, ["https://a.example/7", "https://b.example/8"]);
        assert_eq!(
            c.claims()[&(7, None)].owner,
            "a",
            "the first source in config order"
        );

        c.dedupe = false;
        assert_eq!(c.files().len(), 3);
    }

    #[tokio::test]
    async fn reuses_recent_checks_and_keeps_failed_ones() {
        let t = tmp("reuse");
        let cfg = config(&t.0, &["a", "b"], "recheck_days = 7");
        let c = catalog(&cfg);
        let now = unix_now();
        let day = 86_400;
        let fresh = movie(1, "https://a.example/1", now - day);
        let stale = movie(2, "https://a.example/2", now - 10 * day);
        let dead = movie(3, "https://a.example/3", now - 30 * day);
        let taken = movie(4, "https://a.example/4", now);
        let known: HashMap<Url, Item> = [&fresh, &stale, &dead]
            .into_iter()
            .map(|i| (i.url.clone(), i.clone()))
            .collect();
        let run = Run {
            known: &known,
            claims: Mutex::new(HashMap::from([((4, None), Claim::held_by("b"))])),
            progress: Mutex::default(),
        };
        let found = [&fresh, &stale, &dead, &taken].map(found).to_vec();
        let out = c.probe_all(&cfg.sources[0], found, &run).await;

        // Checked a day ago: served as saved, without a lookup.
        assert_eq!(out[0].as_ref().unwrap().checked, fresh.checked);
        // Due for a re-check that fails (no providers): kept for now...
        assert_eq!(out[1].as_ref().unwrap().checked, stale.checked);
        // ...but not once its last good check is too old.
        assert!(out[2].is_none());
        // Another source holds it.
        assert!(out[3].is_none());
        assert_eq!(run.progress.lock().unwrap()["a"].len(), 2);
        let claims = run.claims.lock().unwrap();
        assert_eq!(claims[&(1, None)].owner, "a");
        assert!(
            !claims.contains_key(&(3, None)),
            "a failed title is released"
        );
    }

    #[tokio::test]
    async fn a_title_moves_on_when_its_check_fails() {
        let known = HashMap::new();
        let run = Run {
            known: &known,
            claims: Mutex::new(HashMap::from([((1, None), Claim::held_by("a"))])),
            progress: Mutex::default(),
        };
        // Held from the last refresh: others skip it at once.
        assert!(run.claim((1, None), "b").await.is_none());
        // ...and its owner keeps it.
        assert!(run.claim((1, None), "a").await.is_some());

        // b waits while a checks a title, and skips it once a has it.
        let a = run.claim((2, None), "a").await.unwrap();
        let (b, ()) = tokio::join!(run.claim((2, None), "b"), async {
            tokio::task::yield_now().await;
            a.send_replace(Some(true));
        });
        assert!(b.is_none());

        // If a's check fails, b takes the title over.
        let a = run.claim((3, None), "a").await.unwrap();
        let (b, ()) = tokio::join!(run.claim((3, None), "b"), async {
            tokio::task::yield_now().await;
            a.send_replace(Some(false));
        });
        assert!(b.is_some());
        assert_eq!(run.claims.lock().unwrap()[&(3, None)].owner, "b");

        // Also when a's check stops without an answer.
        let a = run.claim((4, None), "a").await.unwrap();
        let (b, ()) = tokio::join!(run.claim((4, None), "b"), async {
            tokio::task::yield_now().await;
            drop(a);
        });
        assert!(b.is_some());
    }
}
