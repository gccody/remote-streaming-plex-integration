//! A title's online stream, as found, probed and saved.
//!
//! Used by everything that puts single titles into the mount: the Sonarr /
//! Radarr integration and the request manager.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::catalog::{self, FileEntry, hash, unix_now};
use crate::http::{Headers, Http};
use crate::naming;
use crate::resolve::{self, Resolve};

/// A probed stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Stored {
    pub ext: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    pub stream: Url,
    #[serde(default, skip_serializing_if = "Headers::is_empty")]
    pub stream_headers: Headers,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segments_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_file: Option<String>,
    pub resolve: Resolve,
    /// Unix seconds of the last successful probe.
    pub checked: u64,
    /// Which provider it came from.
    pub label: String,
}

/// Probes streams and keeps their segment lists and indexes in one folder.
pub struct StreamStore {
    http: Http,
    segments_dir: PathBuf,
    index_dir: PathBuf,
}

impl StreamStore {
    pub fn new(http: &Http, dir: &Path) -> Result<Self> {
        let (segments_dir, index_dir) = (dir.join("segments"), dir.join("index"));
        for d in [&segments_dir, &index_dir] {
            std::fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
        }
        Ok(Self {
            // Its own index folder, so the catalog's pruning leaves it alone.
            http: http.clone().with_index_dir(index_dir.clone()),
            segments_dir,
            index_dir,
        })
    }

    pub fn http(&self) -> &Http {
        &self.http
    }

    /// Find a stream for `r` and probe it.
    pub async fn probe(&self, r: Resolve) -> Result<Stored> {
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

    /// The mountable file of a probed stream. `id` names it for good (it
    /// keys the chunk cache); `mtime` is in unix seconds.
    pub fn entry(&self, id: Url, s: &Stored, mtime: u64) -> FileEntry {
        let mut e = FileEntry::new(
            hash(id.as_str()),
            id,
            s.size,
            UNIX_EPOCH + Duration::from_secs(mtime),
            s.stream.clone(),
            Http::header_map(&s.stream_headers).unwrap_or_default(),
            s.segments_file.as_ref().map(|f| self.segments_dir.join(f)),
        );
        e.resolve = Some(s.resolve.clone());
        e
    }

    /// Delete stored segment lists and indexes that `used` doesn't mention.
    pub fn prune<'a>(&self, used: impl Iterator<Item = &'a Stored> + Clone) {
        let lists: HashSet<&str> = used
            .clone()
            .filter_map(|f| f.segments_file.as_deref())
            .collect();
        let indexes: HashSet<&str> = used.filter_map(|f| f.index_file.as_deref()).collect();
        catalog::prune_stored(&self.segments_dir, &self.index_dir, &lists, &indexes);
    }
}
