//! Turns file reads into HTTP Range requests.
//!
//! Streams are fetched in fixed-size chunks kept in a bounded in-memory cache.
//! Concurrent reads of the same chunk share one request, and sequential readers
//! get the next chunks fetched ahead of them.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use bytes::{Bytes, BytesMut};
use moka::future::Cache;
use reqwest::StatusCode;
use reqwest::header::RANGE;
use tracing::{debug, info, warn};
use url::Url;

use crate::catalog::{FileEntry, Live};
use crate::config::CacheConfig;
use crate::http::{Http, INDEX_EXT, Segment};
use crate::resolve;
use crate::store;

/// Don't re-resolve the same file more often than this.
const RERESOLVE_EVERY: Duration = Duration::from_secs(60);

/// Memory for segment lists of files being read (they are loaded on demand).
const SEGMENT_LISTS_MB: u64 = 64;
/// Memory for decompressed fast-start indexes.
const INDEXES_MB: u64 = 128;

pub struct Reader {
    http: Http,
    client: reqwest::Client,
    cache: Cache<(u64, u64), Bytes>,
    /// Stored segment lists, by file.
    segment_lists: Cache<PathBuf, Arc<Vec<Segment>>>,
    /// Decompressed fast-start indexes, by file.
    indexes: Cache<PathBuf, Bytes>,
    chunk: u64,
    readahead: u64,
}

impl Reader {
    pub fn new(http: Http, cfg: &CacheConfig) -> Arc<Self> {
        let client = http.client.clone();
        let cache = Cache::builder()
            .weigher(|_, v: &Bytes| u32::try_from(v.len()).unwrap_or(u32::MAX))
            .max_capacity(cfg.max_memory_mb * 1024 * 1024)
            .build();
        let segment_lists = Cache::builder()
            // Roughly what a segment costs in memory: its URL and two numbers.
            .weigher(|_, v: &Arc<Vec<Segment>>| u32::try_from(v.len() * 160).unwrap_or(u32::MAX))
            .max_capacity(SEGMENT_LISTS_MB * 1024 * 1024)
            .build();
        let indexes = Cache::builder()
            .weigher(|_, v: &Bytes| u32::try_from(v.len()).unwrap_or(u32::MAX))
            .max_capacity(INDEXES_MB * 1024 * 1024)
            .build();
        Arc::new(Self {
            // A reader is waiting: don't queue behind background probing.
            http: http.urgent(),
            client,
            cache,
            segment_lists,
            indexes,
            chunk: cfg.chunk_size_mb * 1024 * 1024,
            readahead: cfg.readahead_chunks,
        })
    }

    pub async fn read(
        self: &Arc<Self>,
        f: &Arc<FileEntry>,
        offset: u64,
        size: u32,
    ) -> Result<Bytes> {
        if offset >= f.size || size == 0 {
            return Ok(Bytes::new());
        }
        let end = (offset + u64::from(size)).min(f.size); // exclusive
        let first = offset / self.chunk;
        let last = (end - 1) / self.chunk;

        // Sequential reader entering a chunk: start fetching the ones after it.
        if offset % self.chunk < u64::from(size) {
            for idx in last + 1..=last + self.readahead {
                if idx * self.chunk < f.size && !self.cache.contains_key(&(f.id, idx)) {
                    let (this, f) = (self.clone(), f.clone());
                    tokio::spawn(async move {
                        if let Err(e) = this.chunk(&f, idx).await {
                            debug!("readahead of chunk {idx} of {} failed: {e:#}", f.url);
                        }
                    });
                }
            }
        }

        let chunks =
            futures::future::try_join_all((first..=last).map(|i| self.chunk(f, i))).await?;
        let start_in_first = (offset - first * self.chunk) as usize;
        let len = (end - offset) as usize;
        if let [only] = chunks.as_slice() {
            return Ok(only.slice(start_in_first..start_in_first + len));
        }
        let mut out = BytesMut::with_capacity(len);
        for (i, c) in chunks.iter().enumerate() {
            let from = if i == 0 { start_in_first } else { 0 };
            let take = (len - out.len()).min(c.len() - from);
            out.extend_from_slice(&c[from..from + take]);
        }
        Ok(out.freeze())
    }

    async fn chunk(&self, f: &Arc<FileEntry>, idx: u64) -> Result<Bytes> {
        self.cache
            .try_get_with((f.id, idx), self.fetch(f, idx))
            .await
            .map_err(|e| anyhow!("{e:#}"))
    }

    async fn fetch(&self, f: &FileEntry, idx: u64) -> Result<Bytes> {
        let start = idx * self.chunk;
        let end = (start + self.chunk).min(f.size) - 1; // inclusive
        let mut attempt = 0;
        loop {
            attempt += 1;
            let (live, generation) = self.live(f).await?;
            match self.fetch_once(&live, f.size, start, end).await {
                Ok(b) => return Ok(b),
                Err(e) if attempt < 3 => {
                    warn!(
                        "range {start}-{end} of {} failed (attempt {attempt}): {e:#}",
                        f.url
                    );
                    // Signed stream URLs expire: look the stream up again.
                    if f.resolve.is_some() && self.reresolve(f, generation).await {
                        continue;
                    }
                    tokio::time::sleep(Duration::from_millis(500 * attempt)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Where `f`'s bytes come from now, and the generation of that answer.
    async fn live(&self, f: &FileEntry) -> Result<(Arc<Live>, u64)> {
        let generation = f.generation();
        if let Some(live) = f.fresh() {
            return Ok((live, generation));
        }
        let segments = match f.segments_file() {
            None => Arc::new(Vec::new()),
            Some(path) => {
                let path = path.to_path_buf();
                self.segment_lists
                    .try_get_with(path.clone(), async move {
                        let raw = store::get_async(path).await?;
                        let list: Vec<Segment> =
                            serde_json::from_slice(&raw).context("bad segment list")?;
                        Ok::<_, anyhow::Error>(Arc::new(list))
                    })
                    .await
                    .map_err(|e| anyhow!("{e:#}"))?
            }
        };
        let live = Live {
            url: f.stream().clone(),
            segments,
            headers: f.headers().clone(),
        };
        Ok((Arc::new(live), generation))
    }

    /// Resolve `f`'s stream again and swap it in if it still has the same
    /// size. Returns true if a fresh stream is in place (possibly found by a
    /// concurrent reader since `failed`, the generation that failed).
    async fn reresolve(&self, f: &FileEntry, failed: u64) -> bool {
        let Some(r) = &f.resolve else { return false };
        let mut last = f.refreshed.lock().await;
        if f.generation() != failed {
            return true; // someone else already replaced it
        }
        if last.is_some_and(|t| t.elapsed() < RERESOLVE_EVERY) {
            return false;
        }
        *last = Some(std::time::Instant::now());
        match resolve::open(&self.http, r, &f.source_headers, Some(f.size)).await {
            Ok(o) => {
                let mut headers = f.source_headers.clone();
                headers.extend(o.headers);
                info!("{}: re-resolved stream via {}", f.url, o.label);
                f.set_live(Live {
                    url: o.url,
                    segments: Arc::new(o.probe.segments),
                    headers: Http::header_map(&headers).unwrap_or_default(),
                });
                true
            }
            Err(e) => {
                warn!("{}: re-resolving failed: {e:#}", f.url);
                false
            }
        }
    }

    async fn fetch_once(&self, f: &Live, size: u64, start: u64, end: u64) -> Result<Bytes> {
        if !f.segments.is_empty() {
            return self.fetch_hls_once(f, start, end).await;
        }
        let resp = self
            .client
            .get(f.url.clone())
            .headers(f.headers.clone())
            .header(RANGE, format!("bytes={start}-{end}"))
            .send()
            .await?;
        match resp.status() {
            StatusCode::PARTIAL_CONTENT => {}
            StatusCode::OK if start == 0 && end + 1 == size => {}
            s => bail!("HTTP {s}"),
        }
        let body = resp.bytes().await?;
        let want = end - start + 1;
        if body.len() as u64 != want {
            bail!("got {} bytes, wanted {want}", body.len());
        }
        Ok(body)
    }

    /// Read a virtual byte range of an HLS stream by mapping it across the
    /// concatenated media segments.
    async fn fetch_hls_once(&self, f: &Live, start: u64, end: u64) -> Result<Bytes> {
        let want = (end - start + 1) as usize;
        let mut out = BytesMut::with_capacity(want);
        let mut virtual_start = 0u64;
        for seg in f.segments.iter() {
            let virtual_end = virtual_start + seg.size; // exclusive
            if virtual_end <= start {
                virtual_start = virtual_end;
                continue;
            }
            if virtual_start > end {
                break;
            }
            let local_start = start.saturating_sub(virtual_start);
            let local_end_excl = (end + 1).min(virtual_end) - virtual_start;
            let abs_start = seg.offset + local_start;
            let abs_end = seg.offset + local_end_excl - 1;
            if seg.url.scheme() == "file" {
                // A fast-start index written at probe time.
                out.extend_from_slice(&self.read_local(&seg.url, abs_start, abs_end).await?);
                virtual_start = virtual_end;
                continue;
            }
            let resp = self
                .client
                .get(seg.url.clone())
                .headers(f.headers.clone())
                .header(RANGE, format!("bytes={abs_start}-{abs_end}"))
                .send()
                .await?;
            let status = resp.status();
            let body = resp.bytes().await?;
            let take = (local_end_excl - local_start) as usize;
            match status {
                StatusCode::PARTIAL_CONTENT => {
                    if body.len() != take {
                        bail!(
                            "HLS segment {}: got {} bytes, wanted {take}",
                            seg.url,
                            body.len()
                        );
                    }
                    out.extend_from_slice(&body);
                }
                StatusCode::OK => {
                    // Server ignored Range: the body is the whole resource.
                    let from = abs_start as usize;
                    let to = from + take;
                    if body.len() < to {
                        bail!(
                            "HLS segment {}: short body {} for range {from}..{to}",
                            seg.url,
                            body.len()
                        );
                    }
                    out.extend_from_slice(&body[from..to]);
                }
                s => bail!("HLS segment {}: HTTP {s}", seg.url),
            }
            virtual_start = virtual_end;
        }
        if out.len() != want {
            bail!("HLS read: got {} bytes, wanted {want}", out.len());
        }
        Ok(out.freeze())
    }

    /// Bytes `start..=end` of a local file named by a `file://` URL: a
    /// fast-start index, compressed (`.mp4z`) or not.
    async fn read_local(&self, url: &Url, start: u64, end: u64) -> Result<Bytes> {
        let path = url
            .to_file_path()
            .map_err(|_| anyhow!("bad file URL {url}"))?;
        if path.extension().is_some_and(|x| x == INDEX_EXT) {
            let all = self
                .indexes
                .try_get_with(path.clone(), async move {
                    Ok::<_, anyhow::Error>(Bytes::from(store::get_async(path).await?))
                })
                .await
                .map_err(|e| anyhow!("{e:#}"))?;
            let (from, to) = (usize::try_from(start)?, usize::try_from(end)?);
            if to >= all.len() {
                bail!("{url}: range {start}-{end} past its end");
            }
            return Ok(all.slice(from..=to));
        }
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        let mut f = tokio::fs::File::open(&path)
            .await
            .with_context(|| format!("opening {}", path.display()))?;
        f.seek(std::io::SeekFrom::Start(start)).await?;
        let mut buf = vec![0; (end - start + 1) as usize];
        f.read_exact(&mut buf)
            .await
            .with_context(|| format!("reading {}", path.display()))?;
        Ok(Bytes::from(buf))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Spawn a tiny Range-capable HTTP server and return its base URL.
    async fn serve(files: Vec<(String, Vec<u8>)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let files = Arc::new(files);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let files = files.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .trim_start_matches('/')
                        .to_string();
                    let range = req.lines().find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("range: bytes=")
                            .map(str::to_owned)
                    });
                    let body = files
                        .iter()
                        .find(|(p, _)| *p == path)
                        .map(|(_, b)| b.clone())
                        .unwrap_or_default();
                    let (start, end) = match range.as_deref().and_then(|r| r.split_once('-')) {
                        Some((a, b)) => (
                            a.parse::<usize>().unwrap_or(0),
                            b.parse::<usize>().unwrap_or(body.len().saturating_sub(1)),
                        ),
                        None => (0, body.len().saturating_sub(1)),
                    };
                    let end = end.min(body.len().saturating_sub(1));
                    let chunk = if body.is_empty() || start > end {
                        Vec::new()
                    } else {
                        body[start..=end].to_vec()
                    };
                    let (status, range_hdr) = if range.is_some() {
                        (
                            "206 Partial Content",
                            format!("Content-Range: bytes {start}-{end}/{}\r\n", body.len()),
                        )
                    } else {
                        ("200 OK", String::new())
                    };
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{range_hdr}Connection: close\r\n\r\n",
                        chunk.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&chunk).await;
                });
            }
        });
        format!("http://{addr}")
    }

    fn entry(base: &str, segments: Vec<Segment>, size: u64) -> Arc<FileEntry> {
        let url: url::Url = format!("{base}/index.m3u8").parse().unwrap();
        Arc::new(FileEntry::with_live(
            1,
            url.clone(),
            size,
            std::time::UNIX_EPOCH,
            Live {
                url,
                segments: Arc::new(segments),
                headers: Default::default(),
            },
        ))
    }

    #[tokio::test]
    async fn reads_across_hls_segments() {
        let base = serve(vec![
            ("seg1.ts".into(), b"0123456789".to_vec()),
            ("seg2.ts".into(), b"abcdefghij".to_vec()),
        ])
        .await;
        let segs = vec![
            Segment {
                url: format!("{base}/seg1.ts").parse().unwrap(),
                offset: 0,
                size: 10,
            },
            Segment {
                url: format!("{base}/seg2.ts").parse().unwrap(),
                offset: 0,
                size: 10,
            },
        ];
        let reader = Reader::new(
            Http::new(&Default::default()).unwrap(),
            &CacheConfig::default(),
        );
        let f = entry(&base, segs, 20);
        let got = reader.read(&f, 5, 10).await.unwrap();
        assert_eq!(&got[..], b"56789abcde");
    }

    #[tokio::test]
    async fn reads_hls_byterange_offset() {
        let base = serve(vec![("all.ts".into(), b"0123456789".to_vec())]).await;
        let segs = vec![Segment {
            url: format!("{base}/all.ts").parse().unwrap(),
            offset: 3,
            size: 4,
        }];
        let reader = Reader::new(
            Http::new(&Default::default()).unwrap(),
            &CacheConfig::default(),
        );
        let f = entry(&base, segs, 4);
        let got = reader.read(&f, 0, 4).await.unwrap();
        assert_eq!(&got[..], b"3456");
    }
}
