//! Runs the sources, probes what they found, and turns the result into the
//! list of files the virtual filesystem shows.
//!
//! The last good result of every source is kept on disk, so a restart mounts
//! instantly and a site that is down (or whose layout changed) doesn't make its
//! items vanish from Plex.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use futures::StreamExt;
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use url::Url;

use crate::config::{Config, SourceConfig};
use crate::http::Http;
use crate::naming::{self, Media};
use crate::sources::{self, Discovered};

/// One file of the virtual filesystem.
#[derive(Debug)]
pub struct FileEntry {
    /// Stable id of the stream (hash of its URL), used as the chunk cache key.
    pub id: u64,
    pub url: Url,
    pub size: u64,
    pub headers: HeaderMap,
    pub mtime: SystemTime,
}

/// A probed item, as saved between runs.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Item {
    name: String,
    parents: Vec<String>,
    url: Url,
    size: u64,
    content_type: Option<String>,
    /// Unix seconds when this URL was first seen; becomes the file's mtime.
    first_seen: u64,
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    /// Last good item list per source name.
    sources: BTreeMap<String, Vec<Item>>,
}

pub struct Catalog {
    http: Http,
    sources: Vec<SourceConfig>,
    probe_concurrency: usize,
    state_path: PathBuf,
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
        Ok(Self {
            http,
            sources: cfg
                .sources
                .iter()
                .filter(|s| s.common().enabled)
                .cloned()
                .collect(),
            probe_concurrency: cfg.http.probe_concurrency.max(1),
            state_path,
            state,
        })
    }

    /// Re-scrape every source and save the result.
    pub async fn refresh(&mut self) -> Result<()> {
        let known: HashMap<Url, Item> = self
            .state
            .sources
            .values()
            .flatten()
            .map(|i| (i.url.clone(), i.clone()))
            .collect();

        let this = &*self;
        let runs = this.sources.iter().map(|src| {
            let known = &known;
            async move { (src.common().name.clone(), this.run_source(src, known).await) }
        });
        let results = futures::future::join_all(runs).await;
        for (name, result) in results {
            let previous = self.state.sources.get(&name).map_or(0, Vec::len);
            match result {
                Ok(items) if items.is_empty() && previous > 0 => warn!(
                    "source {name}: found nothing (had {previous} items); keeping the old list in case the site is broken"
                ),
                Ok(items) => {
                    info!("source {name}: {} playable items", items.len());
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

    async fn run_source(
        &self,
        src: &SourceConfig,
        known: &HashMap<Url, Item>,
    ) -> Result<Vec<Item>> {
        let http = &self.http;
        let found = sources::discover(http, src).await?;
        let headers = &src.common().headers;
        let now = unix_now();
        let probed = futures::stream::iter(found)
            .map(|d: Discovered| async move {
                // Probe even known URLs once per refresh: cheap (one byte), and it
                // catches streams that went away.
                match http.probe(&d.url, headers).await {
                    Ok(p) => Some(Item {
                        first_seen: known.get(&d.url).map_or(now, |k| k.first_seen),
                        name: d.name,
                        parents: d.parents,
                        url: d.url,
                        size: p.size,
                        content_type: p.content_type,
                    }),
                    Err(e) => {
                        warn!("skipping {:?}: {e:#}", d.name);
                        None
                    }
                }
            })
            .buffered(self.probe_concurrency)
            .collect::<Vec<_>>()
            .await;
        Ok(probed.into_iter().flatten().collect())
    }

    fn save(&self) -> Result<()> {
        let tmp = self.state_path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&self.state)?)?;
        std::fs::rename(&tmp, &self.state_path)?;
        Ok(())
    }

    /// The files to show, as paths relative to the mount root. Deterministic:
    /// sources in config order, items in the order their source listed them.
    pub fn files(&self) -> Vec<(PathBuf, Arc<FileEntry>)> {
        let mut out = Vec::new();
        let mut taken = HashSet::new();
        let mut next_episode: HashMap<String, u32> = HashMap::new();

        for src in &self.sources {
            let common = src.common();
            let Some(items) = self.state.sources.get(&common.name) else {
                continue;
            };
            let headers = Http::header_map(&common.headers).unwrap_or_default();
            for item in items {
                let mut media = naming::parse(
                    &item.name,
                    &item.parents,
                    common.kind,
                    common.show.as_deref(),
                );
                if let Media::Episode { show, episode, .. } = &mut media {
                    let counter = next_episode.entry(show.clone()).or_insert(0);
                    if *episode == 0 {
                        *counter += 1;
                        *episode = *counter;
                    } else {
                        *counter = (*counter).max(*episode);
                    }
                }
                let ext = naming::extension(&item.url, item.content_type.as_deref());
                let mut path = naming::virtual_path(&media, &ext, None);
                let mut n = 1;
                while !taken.insert(path.clone()) {
                    n += 1;
                    path = naming::virtual_path(&media, &ext, Some(&n.to_string()));
                }
                out.push((
                    path,
                    Arc::new(FileEntry {
                        id: hash(item.url.as_str()),
                        url: item.url.clone(),
                        size: item.size,
                        headers: headers.clone(),
                        mtime: UNIX_EPOCH + Duration::from_secs(item.first_seen),
                    }),
                ));
            }
        }
        out
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn hash(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}
