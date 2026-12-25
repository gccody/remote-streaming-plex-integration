//! TOML configuration.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Where the virtual filesystem is mounted. Point Plex libraries at
    /// `<mount_point>/Movies` and `<mount_point>/TV Shows`.
    pub mount_point: PathBuf,
    /// Probe cache and other state. Defaults to `$XDG_DATA_HOME/plexstream`.
    #[serde(default)]
    pub state_dir: Option<PathBuf>,
    /// Mount with `allow_other` so the Plex user can read the mount. Needs
    /// `user_allow_other` in /etc/fuse.conf when not running as root.
    #[serde(default = "yes")]
    pub allow_other: bool,
    /// Seconds between scrapes.
    #[serde(default = "default_refresh")]
    pub refresh_interval_secs: u64,
    /// A title is probed again only when its last check is older than this
    /// many days; in between it is served as saved (an expired link is looked
    /// up again at playback). 0 = probe every title on every refresh.
    #[serde(default = "default_recheck_days")]
    pub recheck_days: u64,
    /// Show a movie or episode (by TMDB id) once even when several sources
    /// list it: the first source to claim it keeps it, the others skip it.
    #[serde(default = "yes")]
    pub dedupe: bool,
    #[serde(default)]
    pub http: HttpConfig,
    #[serde(default)]
    pub cache: CacheConfig,
    #[serde(default)]
    pub plex: Option<PlexConfig>,
    /// Sonarr / Radarr integration: an indexer and a download client that
    /// "download" titles as links into the mount.
    #[serde(default)]
    pub arr: Option<ArrConfig>,
    /// The media manager: web UI, requests, downloads, conversion.
    #[serde(default)]
    pub server: Option<ServerConfig>,
    #[serde(default)]
    pub sources: Vec<SourceConfig>,
}

/// Only what must be known before the web UI runs; the rest is set there.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// Address of the web UI and API (`host:port`).
    #[serde(default = "default_server_listen")]
    pub listen: String,
    /// The library Plex reads: `Movies` and `TV Shows` are made inside.
    pub library_dir: PathBuf,
    /// Space for saving streams and converting. Defaults to `work` in the
    /// state directory; best on the same file system as `library_dir`.
    #[serde(default)]
    pub work_dir: Option<PathBuf>,
    /// Where Plex sees `mount_point`, when that differs (containers). Links
    /// to streamed titles point there.
    #[serde(default)]
    pub mount_path: Option<PathBuf>,
    /// Take the visitor's address and protocol from `X-Forwarded-*` headers.
    /// Only behind a reverse proxy that sets them.
    #[serde(default)]
    pub trust_proxy: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArrConfig {
    /// Address of the indexer / download client API (`host:port`).
    #[serde(default = "default_arr_listen")]
    pub listen: String,
    /// Key Sonarr and Radarr must send. Can also come from the
    /// `PLEXSTREAM_API_KEY` environment variable.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Where finished "downloads" (symlinks into the mount) are put, one
    /// folder per category. Sonarr and Radarr import from here.
    pub complete_dir: PathBuf,
    /// Where Sonarr, Radarr and Plex see `mount_point`, when that differs
    /// (containers). The links point there.
    #[serde(default)]
    pub mount_path: Option<PathBuf>,
    /// Quality and source in release names, which is what Sonarr and Radarr
    /// file the result under (e.g. `1080p.WEB-DL`, `720p.WEBRip`).
    #[serde(default = "default_arr_quality")]
    pub quality: String,
    /// Size given for a release, per minute of running time, in MB (the
    /// real size is only known once the stream is probed).
    #[serde(default = "default_mb_per_minute")]
    pub mb_per_minute: u64,
    /// Offer a title only when a provider has a stream for it.
    #[serde(default = "yes")]
    pub check_availability: bool,
    /// Sonarr's and Radarr's root folders. When set, a grabbed title that no
    /// link in these folders points to any more (deleted or replaced there)
    /// is dropped from the mount.
    #[serde(default)]
    pub library_dirs: Vec<PathBuf>,
}

impl ArrConfig {
    pub fn api_key(&self) -> Option<String> {
        self.api_key
            .clone()
            .or_else(|| std::env::var("PLEXSTREAM_API_KEY").ok())
            .filter(|k| !k.is_empty())
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpConfig {
    #[serde(default = "default_ua")]
    pub user_agent: String,
    #[serde(default = "default_connect_timeout")]
    pub connect_timeout_secs: u64,
    #[serde(default = "default_read_timeout")]
    pub read_timeout_secs: u64,
    /// How many URLs are probed (size / range support) at once.
    #[serde(default = "default_probe_concurrency")]
    pub probe_concurrency: usize,
    /// HLS segment requests in flight to one host while probing, across all
    /// titles, to start with: it grows up to 4x while the host keeps up and
    /// halves when it answers 403/429/5xx.
    #[serde(default = "default_per_host_concurrency")]
    pub per_host_concurrency: usize,
    /// Pick HLS variants no taller than this (e.g. 1080). 0 = the best one.
    #[serde(default)]
    pub max_video_height: u32,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            user_agent: default_ua(),
            connect_timeout_secs: default_connect_timeout(),
            read_timeout_secs: default_read_timeout(),
            probe_concurrency: default_probe_concurrency(),
            per_host_concurrency: default_per_host_concurrency(),
            max_video_height: 0,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheConfig {
    /// Size of one ranged HTTP request, in MiB.
    #[serde(default = "default_chunk_mb")]
    pub chunk_size_mb: u64,
    /// In-memory chunk cache, in MiB.
    #[serde(default = "default_cache_mb")]
    pub max_memory_mb: u64,
    /// Chunks fetched ahead of a sequential reader.
    #[serde(default = "default_readahead")]
    pub readahead_chunks: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            chunk_size_mb: default_chunk_mb(),
            max_memory_mb: default_cache_mb(),
            readahead_chunks: default_readahead(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlexConfig {
    /// e.g. `http://127.0.0.1:32400`
    pub url: String,
    /// X-Plex-Token. Can also come from the `PLEX_TOKEN` environment variable.
    #[serde(default)]
    pub token: Option<String>,
    /// Where Plex sees the mount, when that differs from `mount_point` (e.g.
    /// Plex in another container). Libraries under this path get scanned.
    #[serde(default)]
    pub path: Option<PathBuf>,
}

/// What a source's items are, when their names don't make it obvious.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum KindHint {
    #[default]
    Auto,
    Movie,
    Show,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceCommon {
    pub name: String,
    #[serde(default)]
    pub kind: KindHint,
    /// Force every item of this source into one show (useful for sites whose
    /// file names are just `S01E02.mp4`).
    #[serde(default)]
    pub show: Option<String>,
    /// Extra request headers (e.g. `Referer`) sent when scraping and streaming.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default = "yes")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum SourceConfig {
    /// Fixed list of URLs in the config itself.
    Static {
        #[serde(flatten)]
        common: SourceCommon,
        items: Vec<StaticItem>,
    },
    /// An M3U / M3U8 playlist of direct (VOD) links.
    M3u {
        #[serde(flatten)]
        common: SourceCommon,
        url: String,
    },
    /// An Apache/nginx/caddy style directory listing, crawled recursively.
    Index {
        #[serde(flatten)]
        common: SourceCommon,
        url: String,
        #[serde(default = "default_depth")]
        max_depth: u32,
    },
    /// Generic HTML scraper driven by CSS selectors.
    Html {
        #[serde(flatten)]
        common: SourceCommon,
        #[serde(flatten)]
        html: Box<HtmlSource>,
    },
    /// A site from the AhoyList Movies & TV Shows directory, by preset name.
    Site {
        #[serde(flatten)]
        common: SourceCommon,
        /// Site preset id (e.g. `cno`, `flixer`, `wmovies`). See `sites::PRESETS`.
        preset: String,
        /// Override the preset's home URL (handy when a site moves domain).
        #[serde(default)]
        base: Option<String>,
        /// Stop after this many items (0 = no limit). Defaults to 100 so a
        /// huge catalog doesn't turn one refresh into thousands of probes.
        #[serde(default = "default_max_items")]
        max_items: usize,
        /// Skip shows with more episodes than this (daily soaps, talk and news
        /// shows run to thousands). 0 = no limit.
        #[serde(default)]
        max_show_episodes: usize,
    },
}

impl SourceConfig {
    pub fn common(&self) -> &SourceCommon {
        match self {
            Self::Static { common, .. }
            | Self::M3u { common, .. }
            | Self::Index { common, .. }
            | Self::Html { common, .. }
            | Self::Site { common, .. } => common,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct StaticItem {
    /// A release-style name: `Big Buck Bunny (2008)` or `Show S01E02`.
    pub title: String,
    pub url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HtmlSource {
    /// Listing pages to start from.
    pub pages: Vec<String>,
    /// Selects one element per item on a listing page.
    pub item_selector: String,
    /// Attribute of the item element holding its link (`href`, `src`, `data-url`...).
    #[serde(default = "default_href")]
    pub item_attr: String,
    /// Where the item's name comes from: `text`, `url`, or `attr:<name>`.
    #[serde(default = "default_title_from")]
    pub title_from: String,
    /// Selects the element whose text names the item, relative to the item element
    /// (overrides `title_from` when it matches).
    #[serde(default)]
    pub title_selector: Option<String>,
    /// Follow the item link to a detail page and find the media URL there.
    /// When false, the item link must itself be the media file.
    #[serde(default)]
    pub follow: bool,
    /// On the detail page: element holding the media URL.
    #[serde(default = "default_media_selector")]
    pub media_selector: String,
    #[serde(default = "default_media_attr")]
    pub media_attr: String,
    /// On the detail page: fallback regex over the raw HTML. The first capture
    /// group (or the whole match) is the URL.
    #[serde(default)]
    pub media_regex: Option<String>,
    /// Pagination: selector of the "next page" link on a listing page.
    #[serde(default)]
    pub next_page_selector: Option<String>,
    #[serde(default = "default_max_pages")]
    pub max_pages: u32,
    #[serde(default = "default_follow_concurrency")]
    pub follow_concurrency: usize,
}

fn yes() -> bool {
    true
}
fn default_refresh() -> u64 {
    6 * 3600
}
fn default_recheck_days() -> u64 {
    7
}
/// A desktop browser's User-Agent: many stream hosts reject anything else.
fn default_ua() -> String {
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".to_string()
}
fn default_connect_timeout() -> u64 {
    10
}
fn default_read_timeout() -> u64 {
    30
}
fn default_probe_concurrency() -> usize {
    8
}
fn default_per_host_concurrency() -> usize {
    16
}
fn default_chunk_mb() -> u64 {
    4
}
fn default_cache_mb() -> u64 {
    512
}
fn default_readahead() -> u64 {
    2
}
fn default_depth() -> u32 {
    4
}
fn default_href() -> String {
    "href".into()
}
fn default_title_from() -> String {
    "text".into()
}
fn default_media_selector() -> String {
    "video[src], video source[src], source[src]".into()
}
fn default_media_attr() -> String {
    "src".into()
}
fn default_max_pages() -> u32 {
    1
}
fn default_follow_concurrency() -> usize {
    4
}
fn default_max_items() -> usize {
    100
}
fn default_server_listen() -> String {
    "0.0.0.0:8688".into()
}
fn default_arr_listen() -> String {
    "0.0.0.0:8687".into()
}
fn default_arr_quality() -> String {
    "1080p.WEB-DL".into()
}
fn default_mb_per_minute() -> u64 {
    20
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let cfg: Config =
            toml::from_str(&text).with_context(|| format!("parsing config {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        if !self.mount_point.is_absolute() {
            bail!("mount_point must be an absolute path");
        }
        if self.cache.chunk_size_mb == 0 {
            bail!("cache.chunk_size_mb must be at least 1");
        }
        if let Some(arr) = &self.arr {
            if arr.api_key().is_none() {
                bail!("[arr] needs api_key (or PLEXSTREAM_API_KEY)");
            }
            if !arr.complete_dir.is_absolute() {
                bail!("arr.complete_dir must be an absolute path");
            }
            if arr.mount_path.as_ref().is_some_and(|p| !p.is_absolute()) {
                bail!("arr.mount_path must be an absolute path");
            }
        }
        if let Some(s) = &self.server {
            for (name, dir) in [
                ("library_dir", Some(&s.library_dir)),
                ("work_dir", s.work_dir.as_ref()),
                ("mount_path", s.mount_path.as_ref()),
            ] {
                if dir.is_some_and(|d| !d.is_absolute()) {
                    bail!("server.{name} must be an absolute path");
                }
            }
            if s.library_dir.starts_with(&self.mount_point) {
                bail!("server.library_dir can't be inside mount_point, which is read-only");
            }
        }
        let mut names = std::collections::HashSet::new();
        for s in &self.sources {
            if !names.insert(&s.common().name) {
                bail!("two sources are named {:?}", s.common().name);
            }
            if let SourceConfig::Site { preset, .. } = s
                && crate::sites::preset(preset).is_none()
            {
                bail!(
                    "source {:?}: unknown site preset {preset:?}",
                    s.common().name
                );
            }
        }
        Ok(())
    }

    /// Fast-start indexes (`*.mp4z`).
    pub fn index_dir(&self) -> PathBuf {
        self.state_dir().join("index")
    }

    /// Stored HLS segment lists (`*.segs`).
    pub fn segments_dir(&self) -> PathBuf {
        self.state_dir().join("segments")
    }

    pub fn state_dir(&self) -> PathBuf {
        if let Some(d) = &self.state_dir {
            return d.clone();
        }
        let base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("plexstream")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_configs_load() {
        for f in ["plexstream.example.toml", "docker/plexstream.toml"] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(f);
            let cfg = Config::load(&path).unwrap_or_else(|e| panic!("{f}: {e:#}"));
            assert!(
                f.starts_with("plexstream.example") || cfg.server.is_some(),
                "{f}"
            );
        }
    }
}
