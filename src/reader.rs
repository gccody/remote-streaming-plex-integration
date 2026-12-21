//! Turns file reads into HTTP Range requests.
//!
//! Streams are fetched in fixed-size chunks kept in a bounded in-memory cache.
//! Concurrent reads of the same chunk share one request, and sequential readers
//! get the next chunks fetched ahead of them.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use bytes::{Bytes, BytesMut};
use moka::future::Cache;
use reqwest::StatusCode;
use reqwest::header::RANGE;
use tracing::{debug, warn};

use crate::catalog::FileEntry;
use crate::config::CacheConfig;

pub struct Reader {
    client: reqwest::Client,
    cache: Cache<(u64, u64), Bytes>,
    chunk: u64,
    readahead: u64,
}

impl Reader {
    pub fn new(client: reqwest::Client, cfg: &CacheConfig) -> Arc<Self> {
        let cache = Cache::builder()
            .weigher(|_, v: &Bytes| u32::try_from(v.len()).unwrap_or(u32::MAX))
            .max_capacity(cfg.max_memory_mb * 1024 * 1024)
            .build();
        Arc::new(Self {
            client,
            cache,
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
            match self.fetch_once(f, start, end).await {
                Ok(b) => return Ok(b),
                Err(e) if attempt < 3 => {
                    warn!(
                        "range {start}-{end} of {} failed (attempt {attempt}): {e:#}",
                        f.url
                    );
                    tokio::time::sleep(Duration::from_millis(500 * attempt)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn fetch_once(&self, f: &FileEntry, start: u64, end: u64) -> Result<Bytes> {
        let resp = self
            .client
            .get(f.url.clone())
            .headers(f.headers.clone())
            .header(RANGE, format!("bytes={start}-{end}"))
            .send()
            .await?;
        match resp.status() {
            StatusCode::PARTIAL_CONTENT => {}
            StatusCode::OK if start == 0 && end + 1 == f.size => {}
            s => bail!("HTTP {s}"),
        }
        let body = resp.bytes().await?;
        let want = end - start + 1;
        if body.len() as u64 != want {
            bail!("got {} bytes, wanted {want}", body.len());
        }
        Ok(body)
    }
}
