//! Shared HTTP client, page fetching and stream probing.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures::{StreamExt, TryStreamExt};
use reqwest::StatusCode;
use reqwest::header::{
    CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, RANGE,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use url::Url;

use crate::config::HttpConfig;
use crate::fmp4;

pub type Headers = BTreeMap<String, String>;

/// A media segment smaller than this holds no real video (some hosts answer
/// missing segments with a tiny stub). A few are tolerated (a short last
/// segment); more than 5% means the stream is broken.
const MIN_SEGMENT: u64 = 4096;

fn check_stubs(media: &[Segment]) -> Result<()> {
    let stubs = media.iter().filter(|s| s.size < MIN_SEGMENT).count();
    if stubs * 20 > media.len() {
        bail!(
            "{stubs} of {} HLS segments are near-empty (a broken stream)",
            media.len()
        );
    }
    Ok(())
}

#[derive(Clone)]
pub struct Http {
    pub client: reqwest::Client,
    /// Largest HLS variant height to pick (0 = no limit).
    pub max_height: u32,
    user_agent: String,
    connect_timeout: Duration,
    read_timeout: Duration,
    /// Where fast-start indexes for fragmented-MP4 HLS are written (see
    /// [`fmp4`]). Without one, such streams stay fragmented.
    pub index_dir: Option<PathBuf>,
    /// Limits per segment host, shared by every title being probed: hosts
    /// answer bursts with 403s (and keep refusing for a while) and slow down
    /// under sustained load.
    hosts: Arc<std::sync::Mutex<HashMap<String, Arc<Host>>>>,
    per_host: usize,
    /// Ignore the host limits: someone is waiting (playback).
    urgent: bool,
}

/// What one host is allowed while probing. Its request limit adapts: it
/// grows by one per `limit` answered requests, and halves when the host
/// pushes back (403, 429, 5xx).
struct Host {
    name: String,
    requests: Arc<Semaphore>,
    limit: AtomicUsize,
    max: usize,
    /// Permits to retire as they come back, after a cut.
    debt: AtomicUsize,
    answered: AtomicUsize,
    last_cut: std::sync::Mutex<Option<std::time::Instant>>,
    /// Titles probing their segments at once: a few, so each finishes soon
    /// instead of all of them crawling together, but more than one, so a
    /// title whose segments are slow (not cached by the host's CDN) doesn't
    /// leave the host idle.
    titles: Arc<Semaphore>,
}

/// Titles probing their segments on one host at once.
const TITLES_PER_HOST: usize = 4;

/// The fewest requests in flight a host is cut down to.
const MIN_PER_HOST: usize = 2;

impl Host {
    fn new(name: String, start: usize) -> Self {
        Self {
            name,
            requests: Arc::new(Semaphore::new(start)),
            limit: AtomicUsize::new(start),
            max: start * 4,
            debt: AtomicUsize::new(0),
            answered: AtomicUsize::new(0),
            last_cut: std::sync::Mutex::new(None),
            titles: Arc::new(Semaphore::new(TITLES_PER_HOST)),
        }
    }

    fn answered(&self) {
        let n = self.answered.fetch_add(1, Ordering::Relaxed) + 1;
        let limit = self.limit.load(Ordering::Relaxed);
        if n.is_multiple_of(limit) && limit < self.max {
            self.limit.store(limit + 1, Ordering::Relaxed);
            // Pay back a cut first.
            if self
                .debt
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |d| d.checked_sub(1))
                .is_err()
            {
                self.requests.add_permits(1);
            }
        }
    }

    fn pushed_back(&self) {
        let mut last = self.last_cut.lock().unwrap();
        // One cut per burst of refusals.
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
            return;
        }
        *last = Some(std::time::Instant::now());
        let limit = self.limit.load(Ordering::Relaxed);
        let new = (limit / 2).max(MIN_PER_HOST);
        if new < limit {
            self.limit.store(new, Ordering::Relaxed);
            self.debt.fetch_add(limit - new, Ordering::Relaxed);
            tracing::debug!("{}: pushed back, now {new} requests at a time", self.name);
        }
    }
}

/// One request's place in its host's limit.
struct Slot {
    host: Option<Arc<Host>>,
    permit: Option<OwnedSemaphorePermit>,
}

impl Slot {
    /// Record how the host answered.
    fn status(&self, status: StatusCode) {
        let Some(host) = &self.host else { return };
        if status == StatusCode::FORBIDDEN
            || status == StatusCode::TOO_MANY_REQUESTS
            || status.is_server_error()
        {
            host.pushed_back();
        } else {
            host.answered();
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let (Some(host), Some(permit)) = (&self.host, self.permit.take())
            && host
                .debt
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |d| d.checked_sub(1))
                .is_ok()
        {
            permit.forget();
        }
    }
}

/// One byte range of an HLS segment. `offset` is the byte offset within the
/// segment URL (non-zero only for `#EXT-X-BYTERANGE` style playlists).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Segment {
    pub url: Url,
    #[serde(default)]
    pub offset: u64,
    pub size: u64,
}

/// What a probe learned about a stream URL. For HLS playlists, `segments`
/// holds the expanded media segments (concatenated in order they form a
/// virtual MPEG-TS/fMP4 file) and `size` is their total size.
#[derive(Debug, Clone)]
pub struct Probe {
    pub size: u64,
    pub content_type: Option<String>,
    pub segments: Vec<Segment>,
    /// Play length in seconds, when known (HLS).
    pub duration: Option<f64>,
}

impl Http {
    pub fn new(cfg: &HttpConfig) -> Result<Self> {
        // Many streaming hosts sit behind WAFs that reject requests that don't
        // look like a browser's, so send the usual navigation headers.
        let mut defaults = HeaderMap::new();
        defaults.insert(reqwest::header::ACCEPT, HeaderValue::from_static("*/*"));
        defaults.insert(
            reqwest::header::ACCEPT_LANGUAGE,
            HeaderValue::from_static("en-US,en;q=0.9"),
        );
        let client = reqwest::Client::builder()
            .user_agent(&cfg.user_agent)
            .default_headers(defaults)
            .connect_timeout(Duration::from_secs(cfg.connect_timeout_secs))
            .read_timeout(Duration::from_secs(cfg.read_timeout_secs))
            .pool_max_idle_per_host(16)
            .build()?;
        Ok(Self {
            client,
            max_height: cfg.max_video_height,
            user_agent: cfg.user_agent.clone(),
            connect_timeout: Duration::from_secs(cfg.connect_timeout_secs),
            read_timeout: Duration::from_secs(cfg.read_timeout_secs),
            index_dir: None,
            hosts: Arc::default(),
            per_host: cfg.per_host_concurrency.max(1),
            urgent: false,
        })
    }

    /// This client for requests someone is waiting on: they skip the queues
    /// of background probing.
    pub fn urgent(&self) -> Self {
        Self {
            urgent: true,
            ..self.clone()
        }
    }

    fn host(&self, url: &Url) -> Arc<Host> {
        self.hosts
            .lock()
            .unwrap()
            .entry(url.host_str().unwrap_or_default().to_owned())
            .or_insert_with_key(|name| Arc::new(Host::new(name.clone(), self.per_host)))
            .clone()
    }

    /// A slot for one probe request to `url`'s host.
    async fn host_slot(&self, url: &Url) -> Slot {
        if self.urgent {
            return Slot {
                host: None,
                permit: None,
            };
        }
        let host = self.host(url);
        let permit = host
            .requests
            .clone()
            .acquire_owned()
            .await
            .expect("never closed");
        Slot {
            host: Some(host),
            permit: Some(permit),
        }
    }

    /// The turn of one title to probe its segments on `url`'s host.
    async fn host_turn(&self, url: &Url) -> Option<OwnedSemaphorePermit> {
        if self.urgent {
            return None;
        }
        let titles = self.host(url).titles.clone();
        Some(titles.acquire_owned().await.expect("never closed"))
    }

    pub fn with_index_dir(mut self, dir: PathBuf) -> Self {
        self.index_dir = Some(dir);
        self
    }

    /// A client with its own cookie jar, for sites whose APIs need the
    /// cookies a page visit sets.
    pub fn session(&self) -> Result<reqwest::Client> {
        Ok(self.session_builder().build()?)
    }

    /// [`Http::session`], before `build()`.
    pub fn session_builder(&self) -> reqwest::ClientBuilder {
        let mut defaults = HeaderMap::new();
        defaults.insert(
            reqwest::header::ACCEPT_LANGUAGE,
            HeaderValue::from_static("en-US,en;q=0.9"),
        );
        reqwest::Client::builder()
            .user_agent(&self.user_agent)
            .default_headers(defaults)
            .cookie_store(true)
            .connect_timeout(self.connect_timeout)
            .read_timeout(self.read_timeout)
    }

    pub fn header_map(headers: &Headers) -> Result<HeaderMap> {
        let mut map = HeaderMap::new();
        for (k, v) in headers {
            map.insert(
                HeaderName::from_bytes(k.as_bytes())
                    .with_context(|| format!("header name {k:?}"))?,
                HeaderValue::from_str(v).with_context(|| format!("header value for {k:?}"))?,
            );
        }
        Ok(map)
    }

    pub async fn get_text(&self, url: &Url, headers: &Headers) -> Result<String> {
        let map = Self::header_map(headers)?;
        for attempt in 1..=3u64 {
            let resp = match self
                .client
                .get(url.clone())
                .headers(map.clone())
                .send()
                .await
            {
                Ok(r) => r,
                // A burst of new connections sometimes times out; retry.
                Err(e) if (e.is_connect() || e.is_timeout()) && attempt < 3 => {
                    tokio::time::sleep(Duration::from_millis(500 * attempt)).await;
                    continue;
                }
                Err(e) => return Err(anyhow::Error::new(e).context(format!("GET {url}"))),
            };
            let status = resp.status();
            if status == StatusCode::TOO_MANY_REQUESTS && attempt < 3 {
                tokio::time::sleep(Duration::from_millis(400 * attempt)).await;
                continue;
            }
            if !status.is_success() {
                bail!("GET {url}: HTTP {status}");
            }
            return Ok(resp.text().await?);
        }
        bail!("GET {url}: too many requests")
    }

    /// Find a stream's size and make sure the server honours Range requests:
    /// Plex seeks constantly, so a stream without ranges can't back a file.
    /// HLS playlists (`.m3u8` or `application/*mpegurl`) are expanded into
    /// their concatenated media segments.
    pub async fn probe(&self, url: &Url, headers: &Headers) -> Result<Probe> {
        let map = Self::header_map(headers)?;
        let mut resp = None;
        for attempt in 1..=3u64 {
            let r = self
                .client
                .get(url.clone())
                .headers(map.clone())
                .header(RANGE, "bytes=0-0")
                .send()
                .await
                .with_context(|| format!("probing {url}"))?;
            if r.status() == StatusCode::TOO_MANY_REQUESTS && attempt < 3 {
                tokio::time::sleep(Duration::from_millis(500 * attempt)).await;
                continue;
            }
            resp = Some(r);
            break;
        }
        let resp = resp.ok_or_else(|| anyhow!("{url}: too many requests"))?;
        let status = resp.status();
        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        if is_playlist(url, content_type.as_deref()) {
            return self.probe_hls(url, headers).await;
        }
        if let Some(ct) = &content_type {
            let ct = ct.to_ascii_lowercase();
            if ct.starts_with("text/html") {
                bail!("{url} is {ct}, not a video file");
            }
        }
        let size = match status {
            StatusCode::PARTIAL_CONTENT => {
                let range = resp
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| anyhow!("{url}: 206 without Content-Range"))?;
                parse_content_range_total(range)
                    .ok_or_else(|| anyhow!("{url}: unusable Content-Range {range:?}"))?
            }
            StatusCode::OK => {
                let len = resp
                    .headers()
                    .get(CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("?");
                bail!(
                    "{url}: server ignores Range requests (HTTP 200, length {len}); it can't be seeked"
                )
            }
            s => bail!("{url}: HTTP {s}"),
        };
        Ok(Probe {
            size,
            content_type,
            segments: Vec::new(),
            duration: None,
        })
    }

    async fn probe_hls(&self, url: &Url, headers: &Headers) -> Result<Probe> {
        let text = self.get_text(url, headers).await?;
        let (playlist_url, media_text) = if text.contains("#EXT-X-STREAM-INF") {
            let variant = pick_variant(&text, url, self.max_height)?;
            let media = self.get_text(&variant, headers).await?;
            (variant, media)
        } else {
            (url.clone(), text)
        };
        let parsed = parse_media_playlist(&media_text, &playlist_url)?;
        let has_init = parsed.has_init;
        let duration = (parsed.duration > 0.0).then_some(parsed.duration);

        let mut segments = Vec::with_capacity(parsed.segments.len() + 1);
        let mut pending = Vec::new();
        if let Some(map) = parsed.init_segment {
            pending.push(map);
        }
        pending.extend(parsed.segments);

        // Probe every segment for its length (concurrently, bounded), one
        // title per host at a time.
        let waited = std::time::Instant::now();
        let _turn = match pending.first() {
            Some(seg) if pending.iter().any(|s| s.size.is_none()) => self.host_turn(&seg.url).await,
            _ => None,
        };
        let started = std::time::Instant::now();
        tracing::debug!(
            "{url}: {} segments, waited {:.1}s for the host",
            pending.len(),
            (started - waited).as_secs_f64()
        );
        let mut sized = Vec::with_capacity(pending.len());
        let mut sniff = SNIFF_LEN;
        let mut rest = pending.into_iter();
        // Only a fast-start index needs the bytes read; don't hold on to
        // them otherwise (thousands of segments per title).
        let keep_heads = has_init && self.index_dir.is_some();
        if keep_heads {
            // The fast-start index needs every fragment's `moof`. Probe the
            // first fragment alone to learn how big they are, then read that
            // much of each segment in its probe instead of a second request.
            let first: Vec<_> = rest.by_ref().take(2).collect();
            for seg in first {
                let (seg, kind, head) = self.probe_segment(seg, headers, SNIFF_LEN, true).await?;
                if let Some(end) = moof_end(head.get(seg.offset as usize..).unwrap_or(&[])) {
                    sniff = ((seg.offset + end) * 3 / 2).clamp(SNIFF_LEN, MAX_SNIFF);
                }
                sized.push((seg, kind, head));
            }
        }
        let sized_rest = futures::stream::iter(rest)
            .map(|seg| {
                let http = self;
                let headers = headers.clone();
                async move { http.probe_segment(seg, &headers, sniff, keep_heads).await }
            })
            .buffered(16)
            // Stop at the first segment that fails: the stream is unusable.
            .try_collect::<Vec<_>>()
            .await?;
        sized.extend(sized_rest);
        let mut kind = None;
        let mut heads = Vec::with_capacity(sized.len());
        for (i, (seg, k, head)) in sized.into_iter().enumerate() {
            heads.push(head);
            // The container is whatever the first media segment holds (the
            // extensions lie: TS is often served as .jpg/.webp/.mp4).
            if kind.is_none() && !(has_init && i == 0) {
                kind = k;
            }
            segments.push(seg);
        }
        if segments.is_empty() {
            bail!("{url}: HLS playlist has no segments");
        }
        if kind == Some(Container::Other) {
            bail!("{url}: HLS segments aren't MPEG-TS or fMP4");
        }
        let media = if has_init {
            &segments[1..]
        } else {
            &segments[..]
        };
        check_stubs(media).with_context(|| url.to_string())?;
        tracing::debug!(
            "{url}: segments probed in {:.1}s",
            started.elapsed().as_secs_f64()
        );
        let fmp4 = has_init || kind == Some(Container::Fmp4);
        if fmp4 && has_init && self.index_dir.is_some() {
            // Browsers can't seek a fragmented MP4 without walking every
            // fragment; give it a real index up front.
            match self.fast_start(&segments, &heads, headers).await {
                Ok(s) => segments = s,
                Err(e) => tracing::warn!("{url}: keeping the stream fragmented: {e:#}"),
            }
        }
        let size = segments.iter().map(|s| s.size).sum();
        let content_type = Some(if fmp4 { "video/mp4" } else { "video/mp2t" }.to_string());
        Ok(Probe {
            size,
            content_type,
            segments,
            duration,
        })
    }

    /// A segment's size, where its media starts, and (when its first bytes
    /// were read) what container it holds; with `keep_head`, those bytes.
    async fn probe_segment(
        &self,
        seg: ParsedSegment,
        headers: &Headers,
        sniff: u64,
        keep_head: bool,
    ) -> Result<(Segment, Option<Container>, Vec<u8>)> {
        if let Some(len) = seg.size {
            return Ok((
                Segment {
                    url: seg.url,
                    offset: seg.offset.unwrap_or(0),
                    size: len,
                },
                None,
                Vec::new(),
            ));
        }
        let map = Self::header_map(headers)?;
        // Segment hosts are often load-balanced pools where a node answers
        // 404/5xx now and then: retry before giving up on the whole stream.
        let mut resp = None;
        let slot = self.host_slot(&seg.url).await;
        for attempt in 1..=4u64 {
            let r = self
                .client
                .get(seg.url.clone())
                .headers(map.clone())
                .header(RANGE, format!("bytes=0-{}", sniff - 1))
                .send()
                .await;
            if let Ok(r) = &r {
                slot.status(r.status());
            }
            match r {
                Ok(r) if r.status().is_success() || attempt == 4 => {
                    resp = Some(r);
                    break;
                }
                Err(e) if attempt == 4 => {
                    return Err(e).with_context(|| format!("probing segment {}", seg.url));
                }
                r => {
                    let why = r.map_or_else(|e| format!("{e:#}"), |r| r.status().to_string());
                    tracing::debug!("segment {} (attempt {attempt}): {why}", seg.url);
                    tokio::time::sleep(Duration::from_millis(400 * attempt)).await
                }
            }
        }
        let resp = resp.ok_or_else(|| anyhow!("{}: too many requests", seg.url))?;
        let status = resp.status();
        let total = match status {
            StatusCode::PARTIAL_CONTENT => {
                let range = resp
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| anyhow!("{}: 206 without Content-Range", seg.url))?;
                parse_content_range_total(range)
                    .ok_or_else(|| anyhow!("{}: unusable Content-Range {range:?}", seg.url))?
            }
            StatusCode::OK => resp
                .headers()
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok())
                .ok_or_else(|| anyhow!("{}: segment has no length", seg.url))?,
            s => bail!("{}: HTTP {s}", seg.url),
        };
        // Some hosts disguise segments as images: a PNG/JPEG header followed by
        // the real MPEG-TS. Skip to the first TS packet.
        // Read only the first bytes: a server that ignores Range sends it all.
        let mut resp = resp;
        let mut head = Vec::new();
        while head.len() < sniff as usize
            && let Ok(Some(chunk)) = resp.chunk().await
        {
            head.extend_from_slice(&chunk);
        }
        head.truncate(sniff as usize);
        let skip = media_start(&head);
        let size = total.saturating_sub(skip);
        if size == 0 {
            bail!("{}: empty segment", seg.url);
        }
        let kind = container(&head[(skip as usize).min(head.len())..]);
        if !keep_head {
            head = Vec::new();
        }
        Ok((
            Segment {
                url: seg.url,
                offset: skip,
                size,
            },
            Some(kind),
            head,
        ))
    }

    /// `len` bytes of a segment from `pos` (relative to where it starts).
    async fn segment_range(
        &self,
        seg: &Segment,
        pos: u64,
        len: u64,
        headers: &Headers,
    ) -> Result<Vec<u8>> {
        let map = Self::header_map(headers)?;
        let from = seg.offset + pos;
        let to = from + len - 1;
        let mut last = None;
        let slot = self.host_slot(&seg.url).await;
        for attempt in 1..=4u64 {
            let r = self
                .client
                .get(seg.url.clone())
                .headers(map.clone())
                .header(RANGE, format!("bytes={from}-{to}"))
                .send()
                .await;
            if let Ok(r) = &r {
                slot.status(r.status());
            }
            match r {
                Ok(r) if r.status() == StatusCode::PARTIAL_CONTENT => {
                    let b = r.bytes().await?;
                    if b.len() as u64 == len {
                        return Ok(b.to_vec());
                    }
                    last = Some(anyhow!("{}: got {} bytes, wanted {len}", seg.url, b.len()));
                }
                Ok(r) if r.status() == StatusCode::OK => {
                    let b = r.bytes().await?;
                    if let Some(s) = b.get(from as usize..=to as usize) {
                        return Ok(s.to_vec());
                    }
                    last = Some(anyhow!("{}: short body", seg.url));
                }
                Ok(r) => last = Some(anyhow!("{}: HTTP {}", seg.url, r.status())),
                Err(e) => last = Some(anyhow::Error::new(e).context(format!("GET {}", seg.url))),
            }
            tokio::time::sleep(Duration::from_millis(400 * attempt)).await;
        }
        Err(last.unwrap_or_else(|| anyhow!("{}: failed", seg.url)))
    }

    /// Every `moof` box in a segment, with its position in the segment.
    /// `head` holds the segment's first bytes when the probe read them.
    async fn segment_moofs(
        &self,
        seg: &Segment,
        head: &[u8],
        headers: &Headers,
    ) -> Result<Vec<(u64, Vec<u8>)>> {
        let mut win_at = 0u64;
        let mut win = head.to_vec();
        let mut pos = 0u64;
        let mut out = Vec::new();
        for _ in 0..4096 {
            if pos + 8 > seg.size {
                break;
            }
            let need = 16.min(seg.size - pos);
            if pos < win_at || pos + need > win_at + win.len() as u64 {
                win = self
                    .segment_range(seg, pos, (64 * 1024).min(seg.size - pos), headers)
                    .await?;
                win_at = pos;
            }
            let (typ, size, _) = fmp4::box_header(&win[(pos - win_at) as usize..])
                .ok_or_else(|| anyhow!("{}: unreadable box at {pos}", seg.url))?;
            let size = if size == 0 { seg.size - pos } else { size };
            if size < 8 || pos + size > seg.size {
                bail!("{}: box at {pos} overruns the segment", seg.url);
            }
            if &typ == b"moof" {
                if pos + size > win_at + win.len() as u64 {
                    // Fetch the mdat header after it too: one request per
                    // fragment in the usual moof+mdat layout.
                    win = self
                        .segment_range(seg, pos, (size + 16).min(seg.size - pos), headers)
                        .await?;
                    win_at = pos;
                }
                let at = (pos - win_at) as usize;
                out.push((pos, win[at..at + size as usize].to_vec()));
            }
            pos += size;
        }
        if out.is_empty() {
            bail!("{}: no moof in the segment", seg.url);
        }
        Ok(out)
    }

    /// Build a fast-start index for an fMP4 HLS stream (`segments[0]` is its
    /// init segment) and return the segments that serve it: the index file,
    /// then the media segments unchanged.
    async fn fast_start(
        &self,
        segments: &[Segment],
        heads: &[Vec<u8>],
        headers: &Headers,
    ) -> Result<Vec<Segment>> {
        let dir = self
            .index_dir
            .as_ref()
            .ok_or_else(|| anyhow!("no index dir"))?;
        let init = &segments[0];
        let init = fmp4::parse_init(&self.segment_range(init, 0, init.size, headers).await?)
            .context("init segment")?;
        let media = &segments[1..];
        let mut starts = Vec::with_capacity(media.len());
        let mut payload = 0u64;
        for s in media {
            starts.push(payload);
            payload += s.size;
        }
        let jobs: Vec<(Segment, Vec<u8>)> = media
            .iter()
            .zip(&heads[1..])
            .map(|(s, h)| {
                let window = h.get(s.offset as usize..).unwrap_or(&[]).to_vec();
                (s.clone(), window)
            })
            .collect();
        let moofs = futures::stream::iter(jobs)
            .map(|(s, window)| {
                let http = self;
                let headers = headers.clone();
                async move { http.segment_moofs(&s, &window, &headers).await }
            })
            .buffered(16)
            .collect::<Vec<_>>()
            .await;
        let mut ix = fmp4::Indexer::new(init);
        for ((s, at), m) in media.iter().zip(&starts).zip(moofs) {
            for (pos, moof) in m? {
                ix.add_moof(&moof, at + pos, *at, s.offset)
                    .with_context(|| format!("{}: fragment at {pos}", s.url))?;
            }
        }
        let header = ix.header(payload)?;
        let header_len = header.len() as u64;
        let path = crate::store::put_async(dir.clone(), INDEX_EXT, header).await?;
        tracing::debug!(
            "fast-start index: {} samples, {} bytes",
            ix.samples(),
            header_len
        );
        let url = Url::from_file_path(&path).map_err(|_| anyhow!("bad index path"))?;
        let mut out = vec![Segment {
            url,
            offset: 0,
            size: header_len,
        }];
        out.extend(media.iter().cloned());
        Ok(out)
    }
}

/// Extension of a stored (zstd-compressed) fast-start index.
pub const INDEX_EXT: &str = "mp4z";

/// How many bytes of each HLS segment are read to find where the media starts.
const SNIFF_LEN: u64 = 4096;
/// The most a probe reads of an fMP4 segment to catch its `moof`.
const MAX_SNIFF: u64 = 256 * 1024;

/// Where the first `moof` of an fMP4 fragment ends, plus the header of the
/// box after it (its `mdat`): how much of the segment a probe should read.
fn moof_end(head: &[u8]) -> Option<u64> {
    let mut pos = 0usize;
    while pos + 8 <= head.len() {
        let (typ, size, _) = fmp4::box_header(&head[pos..])?;
        if size < 8 {
            return None;
        }
        if &typ == b"moof" {
            return Some(pos as u64 + size + 16);
        }
        pos = pos.checked_add(size as usize)?;
    }
    None
}

/// Offset of the first MPEG-TS packet in `head`, for segments wrapped in an
/// image header. 0 when the data already starts with TS/fMP4 or isn't TS.
fn media_start(head: &[u8]) -> u64 {
    const TS: usize = 188;
    if head.first() == Some(&0x47) || head.len() < 8 {
        return 0;
    }
    // fMP4 boxes: `....ftyp`, `....styp`, `....moof`
    if matches!(&head[4..8], b"ftyp" | b"styp" | b"moof" | b"sidx" | b"moov") {
        return 0;
    }
    (0..head.len().saturating_sub(2 * TS))
        .find(|&i| head[i] == 0x47 && head[i + TS] == 0x47 && head[i + 2 * TS] == 0x47)
        .map_or(0, |i| i as u64)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Container {
    Ts,
    Fmp4,
    Other,
}

fn container(head: &[u8]) -> Container {
    if head.first() == Some(&0x47) {
        Container::Ts
    } else if head.len() >= 8
        && matches!(
            &head[4..8],
            b"ftyp" | b"styp" | b"moof" | b"sidx" | b"moov" | b"emsg" | b"prft" | b"mdat"
        )
    {
        Container::Fmp4
    } else {
        Container::Other
    }
}

fn is_playlist(url: &Url, content_type: Option<&str>) -> bool {
    let path = url.path().to_ascii_lowercase();
    path.ends_with(".m3u8")
        || path.ends_with(".m3u")
        || content_type
            .map(|ct| ct.to_ascii_lowercase().contains("mpegurl"))
            .unwrap_or(false)
}

#[derive(Debug, Clone)]
struct ParsedSegment {
    url: Url,
    offset: Option<u64>,
    size: Option<u64>,
}

#[derive(Debug, Default)]
struct ParsedPlaylist {
    init_segment: Option<ParsedSegment>,
    segments: Vec<ParsedSegment>,
    has_init: bool,
    /// Sum of the segments' `#EXTINF` durations, in seconds.
    duration: f64,
}

/// Pick the highest-bandwidth variant of a master playlist that is no taller
/// than `max_height` (0 = any). Variants whose audio lives in a separate
/// rendition are skipped: their segments are silent video, and two streams
/// can't be concatenated into one file.
fn pick_variant(text: &str, base: &Url, max_height: u32) -> Result<Url> {
    // Audio groups with their own playlist URI (demuxed audio).
    let separate_audio: Vec<String> = text
        .lines()
        .filter_map(|l| l.trim().strip_prefix("#EXT-X-MEDIA:"))
        .filter(|a| attr(a, "TYPE").as_deref() == Some("AUDIO") && attr(a, "URI").is_some())
        .filter_map(|a| attr(a, "GROUP-ID"))
        .collect();
    // (fits max_height, bandwidth, url)
    let mut best: Option<(bool, u64, Url)> = None;
    let mut demuxed = 0;
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let line = line.trim();
        let Some(info) = line.strip_prefix("#EXT-X-STREAM-INF:") else {
            continue;
        };
        let bandwidth = attr(info, "BANDWIDTH")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let height = attr(info, "RESOLUTION")
            .and_then(|r| r.split_once('x').and_then(|(_, h)| h.parse::<u32>().ok()));
        let fits = max_height == 0 || height.is_none_or(|h| h <= max_height);
        let audio_elsewhere = attr(info, "AUDIO").is_some_and(|g| separate_audio.contains(&g));
        while let Some(next) = lines.peek() {
            let next = next.trim();
            if next.is_empty() || next.starts_with('#') {
                lines.next();
                continue;
            }
            let uri = lines.next().unwrap().trim();
            if audio_elsewhere {
                demuxed += 1;
                break;
            }
            if let Ok(url) = base.join(uri)
                && best
                    .as_ref()
                    .is_none_or(|(f, b, _)| (fits, bandwidth) > (*f, *b))
            {
                best = Some((fits, bandwidth, url));
            }
            break;
        }
    }
    match best {
        Some((_, _, u)) => Ok(u),
        None if demuxed > 0 => bail!("HLS stream keeps its audio in a separate playlist"),
        None => bail!("master playlist has no variants"),
    }
}

/// Parse an HLS media playlist. Returns segments in playback order; encrypted
/// playlists (AES-128/SAMPLE-AES) are rejected since concatenated ciphertext
/// wouldn't be a playable file.
fn parse_media_playlist(text: &str, base: &Url) -> Result<ParsedPlaylist> {
    let mut out = ParsedPlaylist::default();
    let mut next_range: Option<(u64, Option<u64>)> = None;
    let mut last_range_end: Option<(String, u64)> = None;

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(attrs) = line.strip_prefix("#EXT-X-KEY:") {
            let method = attrs
                .split(',')
                .find_map(|kv| kv.trim().strip_prefix("METHOD="))
                .unwrap_or("");
            if method != "NONE" && !method.is_empty() {
                bail!("encrypted HLS playlist ({method}) is not supported");
            }
            continue;
        }
        if let Some(attrs) = line.strip_prefix("#EXT-X-MAP:") {
            let uri = attr(attrs, "URI").ok_or_else(|| anyhow!("EXT-X-MAP without URI"))?;
            let url = base.join(&uri)?;
            let byterange = attr(attrs, "BYTERANGE").and_then(|v| parse_byterange(&v));
            if let Some((offset, size)) = byterange {
                out.init_segment = Some(ParsedSegment {
                    url,
                    offset: Some(offset),
                    size: Some(size),
                });
            } else {
                out.init_segment = Some(ParsedSegment {
                    url,
                    offset: None,
                    size: None,
                });
            }
            out.has_init = true;
            continue;
        }
        if let Some(d) = line.strip_prefix("#EXTINF:") {
            out.duration += d
                .split(',')
                .next()
                .and_then(|v| v.trim().parse::<f64>().ok())
                .unwrap_or(0.0);
            continue;
        }
        if let Some(attrs) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            let len_str = attrs.split('@').next().unwrap_or("");
            let len = len_str.trim().parse::<u64>().ok();
            let off = attrs
                .split_once('@')
                .and_then(|(_, o)| o.trim().parse::<u64>().ok());
            next_range = len.map(|l| (l, off));
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let url = base.join(line)?;
        let seg = if let Some((len, off)) = next_range.take() {
            let offset = match off {
                Some(o) => o,
                None => match &last_range_end {
                    Some((u, end)) if u == url.as_str() => *end,
                    _ => 0,
                },
            };
            last_range_end = Some((url.as_str().to_string(), offset + len));
            ParsedSegment {
                url,
                offset: Some(offset),
                size: Some(len),
            }
        } else {
            ParsedSegment {
                url,
                offset: None,
                size: None,
            }
        };
        out.segments.push(seg);
    }
    Ok(out)
}

fn attr(attrs: &str, key: &str) -> Option<String> {
    // Split on commas outside quotes: CODECS="avc1.64001f,mp4a.40.2".
    let mut parts = Vec::new();
    let (mut start, mut quoted) = (0, false);
    for (i, c) in attrs.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ',' if !quoted => {
                parts.push(&attrs[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&attrs[start..]);
    let needle = format!("{key}=");
    parts.iter().find_map(|p| {
        p.trim()
            .strip_prefix(&needle)
            .map(|v| v.trim_matches('"').to_string())
    })
}

/// `len@offset` or `len` (offset defaults to 0) -> (offset, len).
fn parse_byterange(v: &str) -> Option<(u64, u64)> {
    let (len, off) = v.split_once('@').unwrap_or((v, "0"));
    Some((off.trim().parse().ok()?, len.trim().parse().ok()?))
}

/// `bytes 0-0/12345` -> 12345
fn parse_content_range_total(v: &str) -> Option<u64> {
    let total = v.trim().strip_prefix("bytes")?.trim().split('/').nth(1)?;
    total.trim().parse().ok().filter(|&n| n > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn host_limit_adapts() {
        let host = Arc::new(Host::new("h".into(), 8));
        let slot = || async {
            let permit = host.requests.clone().acquire_owned().await.unwrap();
            Slot {
                host: Some(host.clone()),
                permit: Some(permit),
            }
        };
        let mut slots = Vec::new();
        for _ in 0..8 {
            slots.push(slot().await);
        }
        assert_eq!(host.requests.available_permits(), 0);
        // A refusal halves the limit; a second one in the same burst doesn't.
        slots[0].status(StatusCode::FORBIDDEN);
        slots[1].status(StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(host.limit.load(Ordering::Relaxed), 4);
        slots.clear();
        assert_eq!(host.requests.available_permits(), 4, "4 slots retired");
        // Answers grow it again, one per `limit` of them.
        let s = slot().await;
        for _ in 0..4 {
            s.status(StatusCode::PARTIAL_CONTENT);
        }
        drop(s);
        assert_eq!(host.limit.load(Ordering::Relaxed), 5);
        assert_eq!(host.requests.available_permits(), 5);
    }

    #[test]
    fn moof_end_covers_the_mdat_header() {
        let boxed = |typ: &[u8], len: usize| {
            let mut b = ((len + 8) as u32).to_be_bytes().to_vec();
            b.extend_from_slice(typ);
            b.resize(len + 8, 0);
            b
        };
        // styp (24) + moof (5000), then an mdat whose body isn't read.
        let mut head = boxed(b"styp", 16);
        head.extend(boxed(b"moof", 4992));
        head.extend(&boxed(b"mdat", 100)[..8]);
        assert_eq!(moof_end(&head), Some(24 + 5000 + 16));
        // A moof header past the sniffed bytes can't be found.
        assert_eq!(moof_end(&boxed(b"styp", 16)), None);
    }

    #[test]
    fn stub_segments_are_rejected() {
        let seg = |size| Segment {
            url: Url::parse("https://example.com/s.ts").unwrap(),
            offset: 0,
            size,
        };
        let mut ok: Vec<_> = (0..40).map(|_| seg(1_000_000)).collect();
        ok.push(seg(72)); // a short last segment is fine
        assert!(check_stubs(&ok).is_ok());
        let broken: Vec<_> = (0..40)
            .map(|i| seg(if i % 3 == 0 { 1_000_000 } else { 72 }))
            .collect();
        assert!(check_stubs(&broken).is_err());
    }

    #[test]
    fn content_range() {
        assert_eq!(
            super::parse_content_range_total("bytes 0-0/12345"),
            Some(12345)
        );
        assert_eq!(super::parse_content_range_total("bytes 0-0/*"), None);
    }

    #[test]
    fn picks_highest_bandwidth_variant() {
        let base = Url::parse("https://cdn.example/master.m3u8").unwrap();
        let text = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2800000,RESOLUTION=1920x1080\nhigh.m3u8\n";
        let u = pick_variant(text, &base, 0).unwrap();
        assert_eq!(u.as_str(), "https://cdn.example/high.m3u8");
        let u = pick_variant(text, &base, 720).unwrap();
        assert_eq!(u.as_str(), "https://cdn.example/low.m3u8");
    }

    #[test]
    fn skips_variants_with_separate_audio() {
        let base = Url::parse("https://cdn.example/master.m3u8").unwrap();
        let text = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"en\",URI=\"a.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=9000000,CODECS=\"avc1.64001f,mp4a.40.2\",AUDIO=\"aud\"\nhi.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=800000\nmuxed.m3u8\n";
        let u = pick_variant(text, &base, 0).unwrap();
        assert_eq!(u.as_str(), "https://cdn.example/muxed.m3u8");
        let only = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",URI=\"a.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=1,AUDIO=\"aud\"\nv.m3u8\n";
        assert!(pick_variant(only, &base, 0).is_err());
    }

    #[test]
    fn finds_ts_behind_image_header() {
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.extend(std::iter::repeat_n(0u8, 59));
        for _ in 0..4 {
            data.push(0x47);
            data.extend(std::iter::repeat_n(0u8, 187));
        }
        assert_eq!(media_start(&data), 67);
        assert_eq!(media_start(&data[67..]), 0);
        assert_eq!(media_start(b"\0\0\0\x18ftypiso5...."), 0);
        assert_eq!(container(&data[67..]), Container::Ts);
        assert_eq!(container(b"\0\0\0\x18styp...."), Container::Fmp4);
        assert_eq!(container(b"RIFF\0\0\0\0WEBPVP8 "), Container::Other);
    }

    #[test]
    fn parses_media_playlist_and_map() {
        let base = Url::parse("https://cdn.example/video/index.m3u8").unwrap();
        let text = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\nseg1.m4s\n#EXTINF:4,\nseg2.m4s?x=1\n#EXT-X-ENDLIST\n";
        let p = parse_media_playlist(text, &base).unwrap();
        assert!(p.has_init);
        assert_eq!(p.duration, 8.0);
        assert_eq!(
            p.init_segment.unwrap().url.as_str(),
            "https://cdn.example/video/init.mp4"
        );
        assert_eq!(p.segments.len(), 2);
        assert_eq!(
            p.segments[0].url.as_str(),
            "https://cdn.example/video/seg1.m4s"
        );
        assert_eq!(
            p.segments[1].url.as_str(),
            "https://cdn.example/video/seg2.m4s?x=1"
        );
        assert!(p.segments[0].size.is_none());
    }

    #[test]
    fn parses_byterange_segments() {
        let base = Url::parse("https://cdn.example/v.mp4").unwrap();
        let text = "#EXTM3U\n#EXT-X-BYTEBANGE:100@0\nignored\n";
        // typo tag is ignored; real tag below
        let _ = parse_media_playlist(text, &base).unwrap();
        let text = "#EXTM3U\n#EXT-X-BYTERANGE:100@0\nv.mp4\n#EXT-X-BYTERANGE:50\nv.mp4\n";
        let p = parse_media_playlist(text, &base).unwrap();
        assert_eq!(p.segments[0].offset, Some(0));
        assert_eq!(p.segments[0].size, Some(100));
        assert_eq!(p.segments[1].offset, Some(100));
        assert_eq!(p.segments[1].size, Some(50));
    }

    #[test]
    fn rejects_encrypted_playlist() {
        let base = Url::parse("https://cdn.example/v/index.m3u8").unwrap();
        let text = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key\"\nseg.ts\n";
        assert!(parse_media_playlist(text, &base).is_err());
    }

    #[test]
    fn detects_playlist_urls() {
        let u = Url::parse("https://x/a/master.m3u8?token=1").unwrap();
        assert!(is_playlist(&u, None));
        let u = Url::parse("https://x/stream?id=1").unwrap();
        assert!(is_playlist(&u, Some("application/vnd.apple.mpegurl")));
        assert!(!is_playlist(&u, Some("video/mp4")));
    }
}
