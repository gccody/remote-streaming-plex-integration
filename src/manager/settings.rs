//! Everything that can be changed from the web UI, one JSON document in the
//! database. Paths and listen addresses stay in the TOML file.

use std::collections::BTreeMap;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::db::{Protocol, Storage};
use crate::resolve::{DEFAULT_PROVIDERS, Provider};

/// Sent instead of a stored secret; sent back, it means "unchanged".
pub const MASK: &str = "********";
/// Fields never sent to a browser.
const SECRETS: &[&str] = &["api_key", "password", "token"];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub metadata: Metadata,
    pub requests: Requests,
    pub online: OnlineSettings,
    pub profiles: Profiles,
    pub indexers: Vec<Indexer>,
    pub clients: Vec<Client>,
    pub downloads: Downloads,
    pub transcode: Transcode,
    pub subtitles: Subtitles,
    pub plex: Plex,
    pub notifications: Vec<Webhook>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Metadata {
    /// A TMDB API key (v3) or read access token (v4). Without one, the
    /// built-in mirror is used.
    pub api_key: String,
    /// API base URL, for a proxy. Empty = TMDB.
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Requests {
    /// Where titles go when the requester may not choose.
    pub default_storage: Storage,
    /// Role ids that must approve a request, in order. Empty = one approval
    /// by anyone allowed to approve requests.
    pub approval_chain: Vec<i64>,
}

impl Default for Requests {
    fn default() -> Self {
        Self {
            default_storage: Storage::Online,
            approval_chain: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OnlineSettings {
    pub enabled: bool,
    /// Your own HTTP servers, tried first.
    pub custom: Vec<CustomOnline>,
    /// Use files the configured `[[sources]]` already list.
    pub use_sources: bool,
    /// Built-in providers, tried in order.
    pub providers: Vec<Provider>,
}

impl Default for OnlineSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            custom: Vec::new(),
            use_sources: true,
            providers: DEFAULT_PROVIDERS.to_vec(),
        }
    }
}

/// A URL template: `{tmdb}`, `{imdb}`, `{tvdb}`, `{title}`, `{year}`,
/// `{season}` and `{episode}` are filled in. It must lead to a video file or
/// an HLS playlist (redirects are fine).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomOnline {
    pub id: String,
    pub name: String,
    pub movie_url: String,
    pub episode_url: String,
    pub headers: BTreeMap<String, String>,
}

/// Quality profiles; the first is the default. Never empty.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Profiles(pub Vec<Profile>);

impl Default for Profiles {
    fn default() -> Self {
        Self(vec![
            Profile::default(),
            Profile {
                name: "Up to 4K".into(),
                max_resolution: 2160,
                max_mb_per_min: 500,
                ..Profile::default()
            },
        ])
    }
}

impl Profiles {
    pub fn get(&self, name: Option<&str>) -> Profile {
        self.0
            .iter()
            .find(|p| Some(p.name.as_str()) == name)
            .or(self.0.first())
            .cloned()
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub name: String,
    /// Lines (480, 720, 1080, 2160). Higher is preferred, up to the maximum.
    pub min_resolution: u32,
    pub max_resolution: u32,
    /// Release size limits, in MB per minute of running time (0 = none).
    pub min_mb_per_min: u32,
    pub max_mb_per_min: u32,
    /// Comma-free words: a release needs all of `required` and none of
    /// `forbidden`; each of `preferred` raises its rank.
    pub required: Vec<String>,
    pub forbidden: Vec<String>,
    pub preferred: Vec<String>,
    /// Accept releases tagged with these languages (ISO 639-1). Untagged
    /// releases count as the title's original language.
    pub languages: Vec<String>,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            name: "HD".into(),
            min_resolution: 720,
            max_resolution: 1080,
            min_mb_per_min: 3,
            max_mb_per_min: 250,
            required: Vec::new(),
            forbidden: Vec::new(),
            preferred: Vec::new(),
            languages: vec!["en".into()],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Indexer {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub protocol: Protocol,
    /// The Torznab / Newznab API URL (Prowlarr, Jackett, NZBHydra2 or an
    /// indexer itself).
    pub url: String,
    pub api_key: String,
    pub movie_categories: Vec<u32>,
    pub tv_categories: Vec<u32>,
    /// Lower is preferred between otherwise equal releases.
    pub priority: u32,
    pub min_seeders: u32,
}

impl Default for Indexer {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            enabled: true,
            protocol: Protocol::Torrent,
            url: String::new(),
            api_key: String::new(),
            movie_categories: vec![2000],
            tv_categories: vec![5000],
            priority: 25,
            min_seeders: 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientKind {
    Qbittorrent,
    Transmission,
    Sabnzbd,
}

impl ClientKind {
    pub fn protocol(self) -> Protocol {
        match self {
            Self::Qbittorrent | Self::Transmission => Protocol::Torrent,
            Self::Sabnzbd => Protocol::Usenet,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Client {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub kind: ClientKind,
    pub url: String,
    pub username: String,
    pub password: String,
    pub api_key: String,
    pub category: String,
    /// When the client sees its downloads at another path than plexstream
    /// does (containers): replace this prefix...
    pub remote_path: String,
    /// ...with this one.
    pub local_path: String,
}

impl Default for Client {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            enabled: true,
            kind: ClientKind::Qbittorrent,
            url: String::new(),
            username: String::new(),
            password: String::new(),
            api_key: String::new(),
            category: "plexstream".into(),
            remote_path: String::new(),
            local_path: String::new(),
        }
    }
}

/// When a torrent is removed from its client (with its files).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoveAfter {
    /// As soon as it is imported.
    Import,
    /// Once the client stops seeding it (its ratio or time limit).
    Seeded,
    Never,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Downloads {
    /// Save the online stream when no indexer has an acceptable release.
    pub online_fallback: bool,
    /// Keep looking for a release this long before settling for the stream.
    pub online_fallback_hours: u32,
    /// Give up on a download that made no progress for this long.
    pub stalled_hours: u32,
    pub remove_after: RemoveAfter,
    /// Pause imports and grabs below this much free space.
    pub min_free_gb: u32,
    /// Downloads running at once.
    pub max_active: u32,
}

impl Default for Downloads {
    fn default() -> Self {
        Self {
            online_fallback: true,
            online_fallback_hours: 0,
            stalled_hours: 6,
            remove_after: RemoveAfter::Seeded,
            min_free_gb: 10,
            max_active: 5,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    /// Plays on everything.
    H264,
    /// About 40% smaller; no older TVs, sticks or some browsers.
    Hevc,
    /// Smallest; recent devices only.
    Av1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Encoder {
    /// The first that works: NVENC, Quick Sync, VAAPI, software.
    Auto,
    Software,
    Nvenc,
    Qsv,
    Vaapi,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Transcode {
    pub codec: VideoCodec,
    pub encoder: Encoder,
    /// Constant quality: lower is better and bigger (sensible: 18 to 28).
    pub quality: u32,
    /// Shrink video taller than this.
    pub max_height: u32,
    /// Bitrate ceiling for 1080p, in kbit/s; scaled for other sizes. Video
    /// that already plays everywhere and stays below it isn't re-encoded.
    pub max_kbps_1080p: u32,
    /// Keep surround sound as a second track (Dolby Digital 5.1).
    pub keep_surround: bool,
    /// Audio languages to keep, besides the original one (ISO 639-1).
    pub audio_languages: Vec<String>,
    /// Files converted at once.
    pub parallel: u32,
}

impl Default for Transcode {
    fn default() -> Self {
        Self {
            codec: VideoCodec::H264,
            encoder: Encoder::Auto,
            quality: 22,
            max_height: 1080,
            max_kbps_1080p: 8000,
            keep_surround: true,
            audio_languages: vec!["en".into()],
            parallel: 1,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Subtitles {
    /// Wanted languages (ISO 639-1); empty = no subtitles.
    pub languages: Vec<String>,
    /// Prefer subtitles for the hard of hearing.
    pub hearing_impaired: bool,
    /// Fetch them for online-only titles too.
    pub for_online: bool,
    pub opensubtitles: OpenSubtitles,
    pub subdl: Subdl,
    /// Gestdown (an Addic7ed mirror): TV only, no account needed.
    pub gestdown: Gestdown,
}

impl Default for Subtitles {
    fn default() -> Self {
        Self {
            languages: vec!["en".into()],
            hearing_impaired: false,
            for_online: false,
            opensubtitles: OpenSubtitles::default(),
            subdl: Subdl::default(),
            gestdown: Gestdown::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenSubtitles {
    pub enabled: bool,
    pub url: String,
    pub api_key: String,
    pub username: String,
    pub password: String,
}

impl Default for OpenSubtitles {
    fn default() -> Self {
        Self {
            enabled: false,
            url: "https://api.opensubtitles.com/api/v1".into(),
            api_key: String::new(),
            username: String::new(),
            password: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Subdl {
    pub enabled: bool,
    pub url: String,
    pub download_url: String,
    pub api_key: String,
}

impl Default for Subdl {
    fn default() -> Self {
        Self {
            enabled: false,
            url: "https://api.subdl.com/api/v1".into(),
            download_url: "https://dl.subdl.com".into(),
            api_key: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Gestdown {
    pub enabled: bool,
    pub url: String,
}

impl Default for Gestdown {
    fn default() -> Self {
        Self {
            enabled: true,
            url: "https://api.gestdown.info".into(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Plex {
    pub url: String,
    pub token: String,
    /// Where Plex sees the library folder, if elsewhere.
    pub library_path: String,
    /// Let people with access to this Plex server sign in with Plex.
    pub sign_in: bool,
    /// Role given to people who sign in with Plex for the first time.
    pub sign_in_role: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WebhookKind {
    Json,
    Discord,
    Ntfy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Webhook {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub kind: WebhookKind,
    pub url: String,
    /// Event kinds to send; empty = all of them.
    pub events: Vec<String>,
}

impl Default for Webhook {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            enabled: true,
            kind: WebhookKind::Json,
            url: String::new(),
            events: Vec::new(),
        }
    }
}

impl Settings {
    /// As sent to a browser: secrets masked.
    pub fn masked(&self) -> Value {
        let mut v = serde_json::to_value(self).expect("settings are JSON");
        mask(&mut v);
        v
    }

    /// Replace one section with what a browser sent back (masked secrets
    /// keep their stored value).
    pub fn with_section(&self, section: &str, mut new: Value) -> Result<Self> {
        let mut all = serde_json::to_value(self)?;
        let Some(old) = all.get_mut(section) else {
            bail!("no settings section {section:?}");
        };
        assign_ids(&mut new);
        unmask(&mut new, old);
        *old = new;
        let s: Self = serde_json::from_value(all)?;
        s.validate()?;
        Ok(s)
    }

    /// Fill masked secrets of one list entry (being tested, not saved).
    pub fn unmask_entry(&self, section: &str, mut entry: Value) -> Result<Value> {
        let all = serde_json::to_value(self)?;
        let old = match &all[section] {
            Value::Array(list) => list
                .iter()
                .find(|o| o["id"] == entry["id"])
                .cloned()
                .unwrap_or(Value::Null),
            v => v.clone(),
        };
        unmask(&mut entry, &old);
        Ok(entry)
    }

    fn validate(&self) -> Result<()> {
        if self.profiles.0.is_empty() {
            bail!("keep at least one quality profile");
        }
        let mut names = std::collections::HashSet::new();
        for p in &self.profiles.0 {
            if p.name.trim().is_empty() {
                bail!("a quality profile needs a name");
            }
            if !names.insert(&p.name) {
                bail!("two quality profiles are named {:?}", p.name);
            }
            if p.min_resolution > p.max_resolution {
                bail!("{}: the lowest resolution is above the highest", p.name);
            }
        }
        let mut urls: Vec<(&str, &str)> = Vec::new();
        urls.extend(self.indexers.iter().map(|i| (&*i.name, &*i.url)));
        urls.extend(self.clients.iter().map(|c| (&*c.name, &*c.url)));
        urls.extend(self.notifications.iter().map(|n| (&*n.name, &*n.url)));
        for (name, url) in urls {
            if name.trim().is_empty() {
                bail!("every entry needs a name");
            }
            check_url(url).map_err(|e| anyhow::anyhow!("{name}: {e}"))?;
        }
        for (name, url) in [("Plex", &self.plex.url), ("TMDB", &self.metadata.url)] {
            if !url.is_empty() {
                check_url(url).map_err(|e| anyhow::anyhow!("{name}: {e}"))?;
            }
        }
        for c in &self.online.custom {
            for t in [&c.movie_url, &c.episode_url] {
                if !t.is_empty() {
                    check_url(&t.replace(['{', '}'], ""))
                        .map_err(|e| anyhow::anyhow!("{}: {e}", c.name))?;
                }
            }
            crate::http::Http::header_map(&c.headers)?;
        }
        if !(1..=51).contains(&self.transcode.quality) {
            bail!("transcode quality must be between 1 and 51");
        }
        if self.transcode.max_height < 240 {
            bail!("the tallest video allowed must be at least 240 lines");
        }
        if self.transcode.max_kbps_1080p < 500 {
            bail!("the 1080p bitrate limit must be at least 500 kbit/s");
        }
        let langs = [&self.subtitles.languages, &self.transcode.audio_languages];
        for l in langs
            .into_iter()
            .chain(self.profiles.0.iter().map(|p| &p.languages))
            .flatten()
        {
            if super::lang::code2(l).is_none_or(|c| c != l) {
                bail!("{l:?} isn't a known two-letter language code");
            }
        }
        Ok(())
    }
}

fn check_url(s: &str) -> Result<()> {
    let u = url::Url::parse(s)?;
    if !matches!(u.scheme(), "http" | "https") || u.host_str().is_none() {
        bail!("{s:?} isn't an http(s) URL");
    }
    Ok(())
}

fn mask(v: &mut Value) {
    match v {
        Value::Object(m) => {
            for (k, v) in m {
                match v {
                    Value::String(s) if SECRETS.contains(&k.as_str()) => {
                        if !s.is_empty() {
                            *s = MASK.into();
                        }
                    }
                    _ => mask(v),
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(mask),
        _ => {}
    }
}

/// Put stored secrets back where `new` has [`MASK`]. List entries are
/// matched by `id`.
fn unmask(new: &mut Value, old: &Value) {
    match new {
        Value::Object(m) => {
            for (k, v) in m {
                if SECRETS.contains(&k.as_str()) && v == MASK {
                    *v = match &old[k.as_str()] {
                        Value::String(s) => Value::String(s.clone()),
                        _ => Value::String(String::new()),
                    };
                } else {
                    unmask(v, &old[k.as_str()]);
                }
            }
        }
        Value::Array(a) => {
            for v in a {
                let same = old
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|o| !o["id"].is_null() && o["id"] == v["id"]);
                unmask(v, same.unwrap_or(&Value::Null));
            }
        }
        _ => {}
    }
}

/// Give list entries that carry an empty `id` a fresh one.
fn assign_ids(v: &mut Value) {
    match v {
        Value::Object(m) => {
            if let Some(id) = m.get_mut("id")
                && id.as_str().is_some_and(str::is_empty)
            {
                *id = Value::String(super::auth::random_hex(6));
            }
            m.values_mut().for_each(assign_ids);
        }
        Value::Array(a) => a.iter_mut().for_each(assign_ids),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn secrets_stay_on_the_server() {
        let s = Settings::default()
            .with_section(
                "indexers",
                json!([{ "id": "", "name": "a", "url": "http://x/api", "api_key": "s3cret" }]),
            )
            .unwrap();
        let id = s.indexers[0].id.clone();
        assert!(!id.is_empty());
        let shown = s.masked();
        assert!(!shown.to_string().contains("s3cret"));
        assert_eq!(shown["indexers"][0]["api_key"], MASK);

        // Sent back masked and renamed, next to a new entry: the key stays.
        let mut list = shown["indexers"].clone();
        list[0]["name"] = json!("b");
        list.as_array_mut().unwrap().insert(
            0,
            json!({ "id": "", "name": "new", "url": "http://y", "api_key": MASK }),
        );
        let s = s.with_section("indexers", list).unwrap();
        assert_eq!(s.indexers[1].id, id);
        assert_eq!(s.indexers[1].name, "b");
        assert_eq!(s.indexers[1].api_key, "s3cret");
        assert_eq!(s.indexers[0].api_key, "", "a stranger gets no secret");
        let e = s
            .unmask_entry("indexers", json!({ "id": id, "api_key": MASK }))
            .unwrap();
        assert_eq!(e["api_key"], "s3cret");
    }

    #[test]
    fn rejects_nonsense() {
        let s = Settings::default();
        assert!(s.validate().is_ok());
        assert!(s.with_section("profiles", json!([])).is_err());
        assert!(s.with_section("nope", json!({})).is_err());
        assert!(
            s.with_section("clients", json!([{ "name": "x", "url": "ftp://x" }]))
                .is_err()
        );
        assert!(
            s.with_section("subtitles", json!({ "languages": ["english"] }))
                .is_err()
        );
        assert!(
            s.with_section("transcode", json!({ "quality": 0 }))
                .is_err()
        );
    }
}
