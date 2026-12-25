//! Searching Torznab / Newznab indexers (directly, or through Prowlarr,
//! Jackett or NZBHydra2, which all speak the same API).

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use moka::future::Cache;
use roxmltree::{Document, Node};
use tracing::{debug, warn};
use url::Url;

use super::db::{Kind, Protocol, Title};
use super::release::Release;
use super::settings::Indexer;

/// What to look for.
#[derive(Debug, Clone)]
pub struct Query<'a> {
    pub title: &'a Title,
    /// (season, episode), (season, None) for a whole season.
    pub season: Option<(u32, Option<u32>)>,
    /// Air date, for shows released by date.
    pub date: Option<&'a str>,
}

/// Search types an indexer supports, with the ids each accepts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Caps {
    movie: Option<Vec<String>>,
    tv: Option<Vec<String>>,
}

pub struct Indexers {
    client: reqwest::Client,
    caps: Cache<String, Arc<Caps>>,
}

/// A `.torrent` / `.nzb` file, or a magnet link.
#[derive(Debug, Clone)]
pub enum Fetched {
    File(Bytes),
    Magnet(String),
}

impl Indexers {
    pub fn new() -> Result<Self> {
        Ok(Self {
            // Redirects are followed by hand: indexers redirect to magnets.
            client: reqwest::Client::builder()
                .user_agent(concat!("plexstream/", env!("CARGO_PKG_VERSION")))
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(15))
                // Prowlarr asks the real indexer while we wait.
                .timeout(Duration::from_secs(90))
                .build()?,
            caps: Cache::builder()
                .time_to_live(Duration::from_secs(12 * 3600))
                .build(),
        })
    }

    async fn fetch(&self, url: Url) -> Result<Fetched> {
        let mut url = url;
        for _ in 0..6 {
            let host = url.host_str().unwrap_or("?").to_owned();
            let resp = self
                .client
                .get(url.clone())
                .send()
                .await
                .map_err(|e| anyhow!("{host}: {}", e.without_url()))?;
            let status = resp.status();
            if status.is_redirection() {
                let to = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| anyhow!("{host}: redirect to nowhere"))?;
                if to.starts_with("magnet:") {
                    return Ok(Fetched::Magnet(to.to_owned()));
                }
                url = url.join(to).with_context(|| format!("{host}: redirect"))?;
                continue;
            }
            if !status.is_success() {
                bail!("{host}: HTTP {status}");
            }
            let body = resp
                .bytes()
                .await
                .map_err(|e| anyhow!("{host}: {}", e.without_url()))?;
            return Ok(Fetched::File(body));
        }
        bail!("too many redirects")
    }

    /// Get what a release's link leads to.
    pub async fn download(&self, link: &str) -> Result<Fetched> {
        if link.starts_with("magnet:") {
            return Ok(Fetched::Magnet(link.to_owned()));
        }
        self.fetch(Url::parse(link).context("the release has no usable link")?)
            .await
    }

    async fn call(&self, ix: &Indexer, params: &[(&str, String)]) -> Result<String> {
        let mut url = Url::parse(&ix.url)?;
        // Accept both the bare address and the API path itself.
        if !url.path().trim_end_matches('/').ends_with("/api") {
            let path = format!("{}/api", url.path().trim_end_matches('/'));
            url.set_path(&path);
        }
        {
            let mut q = url.query_pairs_mut();
            for (k, v) in params {
                q.append_pair(k, v);
            }
            if !ix.api_key.is_empty() {
                q.append_pair("apikey", &ix.api_key);
            }
        }
        match self.fetch(url).await? {
            Fetched::File(b) => Ok(String::from_utf8_lossy(&b).into_owned()),
            Fetched::Magnet(_) => bail!("unexpected answer"),
        }
    }

    async fn caps(&self, ix: &Indexer) -> Result<Arc<Caps>> {
        let key = format!("{}|{}", ix.url, ix.api_key);
        self.caps
            .try_get_with(key, async {
                let xml = self.call(ix, &[("t", "caps".into())]).await?;
                Ok::<_, anyhow::Error>(Arc::new(read_caps(&xml)?))
            })
            .await
            .map_err(|e| anyhow!("{e:#}"))
    }

    /// Check the address and key. Returns a short description.
    pub async fn test(&self, ix: &Indexer) -> Result<String> {
        self.caps
            .invalidate(&format!("{}|{}", ix.url, ix.api_key))
            .await;
        let caps = self.caps(ix).await?;
        // Caps answer without a key on most servers; a search doesn't.
        let xml = self
            .call(ix, &[("t", "search".into()), ("limit", "5".into())])
            .await?;
        let n = read_releases(&xml, ix)?.len();
        let ids = |v: &Option<Vec<String>>| match v {
            Some(p) => p.join(", "),
            None => "not supported".into(),
        };
        Ok(format!(
            "works: {n} recent releases; movie search by {}; TV search by {}",
            ids(&caps.movie),
            ids(&caps.tv)
        ))
    }

    /// Ask every indexer at once. Also returns the errors of those that
    /// failed, so "nothing found" can be told from "couldn't look".
    pub async fn search(&self, indexers: &[Indexer], q: &Query<'_>) -> (Vec<Release>, Vec<String>) {
        let answers =
            futures::future::join_all(indexers.iter().map(|ix| self.search_one(ix, q))).await;
        let (mut found, mut errors) = (Vec::new(), Vec::new());
        for (ix, r) in indexers.iter().zip(answers) {
            match r {
                Ok(v) => {
                    debug!("{}: {} releases", ix.name, v.len());
                    found.extend(v);
                }
                Err(e) => {
                    warn!("indexer {}: {e:#}", ix.name);
                    errors.push(format!("{}: {e:#}", ix.name));
                }
            }
        }
        (found, errors)
    }

    async fn search_one(&self, ix: &Indexer, q: &Query<'_>) -> Result<Vec<Release>> {
        let caps = self.caps(ix).await?;
        let mut out = Vec::new();
        let mut last_error = None;
        for params in queries(ix, &caps, q) {
            match self.call(ix, &params).await {
                Ok(xml) => match read_releases(&xml, ix) {
                    Ok(v) => out.extend(v),
                    Err(e) => last_error = Some(e),
                },
                Err(e) => last_error = Some(e),
            }
            // The id search worked: the name search would only repeat it.
            if !out.is_empty() {
                break;
            }
        }
        match last_error {
            Some(e) if out.is_empty() => Err(e),
            _ => Ok(out),
        }
    }
}

/// The requests to make, best first: by id if the indexer can, then by name.
fn queries(ix: &Indexer, caps: &Caps, q: &Query<'_>) -> Vec<Vec<(&'static str, String)>> {
    let t = q.title;
    let cats = match t.kind {
        Kind::Movie => &ix.movie_categories,
        Kind::Tv => &ix.tv_categories,
    };
    let cat = cats
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let base = |mode: &str| {
        let mut v = vec![
            ("t", mode.to_string()),
            ("extended", "1".into()),
            ("limit", "100".into()),
        ];
        if !cat.is_empty() {
            v.push(("cat", cat.clone()));
        }
        v
    };
    let mut out = Vec::new();
    let supported = match t.kind {
        Kind::Movie => &caps.movie,
        Kind::Tv => &caps.tv,
    };
    if let Some(params) = supported {
        let has = |p: &str| params.iter().any(|x| x == p);
        let id = if has("tmdbid") {
            Some(("tmdbid", t.tmdb.to_string()))
        } else if let (true, Some(id)) = (has("tvdbid"), t.tvdb) {
            Some(("tvdbid", id.to_string()))
        } else if let (true, Some(id)) = (has("imdbid"), t.imdb.as_deref()) {
            Some(("imdbid", id.trim_start_matches("tt").to_owned()))
        } else {
            None
        };
        if let Some(id) = id {
            let mode = match t.kind {
                Kind::Movie => "movie",
                Kind::Tv => "tvsearch",
            };
            let mut v = base(mode);
            v.push(id);
            if let Some((s, e)) = q.season {
                v.push(("season", s.to_string()));
                if let Some(e) = e {
                    v.push(("ep", e.to_string()));
                }
            }
            out.push(v);
        }
    }
    // Punctuation breaks many indexers' full-text search.
    let name: String = t
        .name
        .chars()
        .filter_map(|c| match c {
            '\'' | '’' => None,
            c if c.is_alphanumeric() => Some(c),
            _ => Some(' '),
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let by_name = |text: String| {
        let mut v = base("search");
        v.push(("q", text));
        v
    };
    out.push(by_name(match q.season {
        Some((s, Some(e))) => format!("{name} S{s:02}E{e:02}"),
        Some((s, None)) => format!("{name} S{s:02}"),
        None => match t.year {
            Some(y) => format!("{name} {y}"),
            None => name.clone(),
        },
    }));
    if let (Some((_, Some(_))), Some(d)) = (q.season, q.date) {
        out.push(by_name(format!("{name} {}", d.replace('-', " "))));
    }
    out
}

fn document(xml: &str) -> Result<Document<'_>> {
    let doc = Document::parse(xml.trim_start_matches('\u{feff}').trim_start())
        .map_err(|e| anyhow!("not a Torznab/Newznab answer ({e})"))?;
    let root = doc.root_element();
    if root.has_tag_name("error") {
        bail!(
            "{} (code {})",
            root.attribute("description").unwrap_or("error"),
            root.attribute("code").unwrap_or("?")
        );
    }
    Ok(doc)
}

fn read_caps(xml: &str) -> Result<Caps> {
    let doc = document(xml)?;
    let search = |tag: &str| {
        doc.descendants()
            .find(|n| n.has_tag_name(tag))
            .filter(|n| n.attribute("available") != Some("no"))
            .map(|n| {
                n.attribute("supportedParams")
                    .unwrap_or("q")
                    .split(',')
                    .map(|p| p.trim().to_ascii_lowercase())
                    .collect()
            })
    };
    Ok(Caps {
        movie: search("movie-search"),
        tv: search("tv-search"),
    })
}

fn read_releases(xml: &str, ix: &Indexer) -> Result<Vec<Release>> {
    let doc = document(xml)?;
    Ok(doc
        .descendants()
        .filter(|n| n.has_tag_name("item"))
        .filter_map(|n| read_release(n, ix))
        .collect())
}

fn read_release(item: Node<'_, '_>, ix: &Indexer) -> Option<Release> {
    let child = |tag: &str| {
        item.children()
            .find(|n| n.is_element() && n.tag_name().name() == tag)
            .and_then(|n| n.text())
            .map(str::trim)
            .filter(|t| !t.is_empty())
    };
    // <torznab:attr name="seeders" value="5"/>
    let attr = |name: &str| {
        item.children()
            .filter(|n| n.tag_name().name() == "attr")
            .find(|n| {
                n.attribute("name")
                    .is_some_and(|a| a.eq_ignore_ascii_case(name))
            })
            .and_then(|n| n.attribute("value"))
    };
    let enclosure = item.children().find(|n| n.has_tag_name("enclosure"));
    let link = enclosure
        .and_then(|e| e.attribute("url"))
        .or_else(|| attr("magneturl"))
        .or_else(|| child("link"))?;
    let seeders = attr("seeders").and_then(|s| s.parse().ok());
    if ix.protocol == Protocol::Torrent && seeders.is_some_and(|s: u32| s < ix.min_seeders) {
        return None;
    }
    let digits = |s: &str| s.trim_start_matches("tt").parse::<u64>().ok();
    Some(Release {
        title: child("title")?.to_owned(),
        protocol: ix.protocol,
        link: link.to_owned(),
        page: child("comments")
            .or_else(|| child("guid"))
            .filter(|u| u.starts_with("http"))
            .map(str::to_owned),
        size: attr("size")
            .or_else(|| child("size"))
            .or_else(|| enclosure.and_then(|e| e.attribute("length")))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
        seeders,
        published: child("pubDate").and_then(crate::dates::parse_rfc2822),
        indexer: ix.name.clone(),
        priority: ix.priority,
        tmdb: attr("tmdbid").or_else(|| attr("tmdb")).and_then(digits),
        tvdb: attr("tvdbid").and_then(digits),
        imdb: attr("imdbid").or_else(|| attr("imdb")).and_then(digits),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::release::tests::title;

    fn ix() -> Indexer {
        Indexer {
            name: "ix".into(),
            url: "http://x".into(),
            ..Indexer::default()
        }
    }

    #[test]
    fn reads_caps_and_errors() {
        let caps = read_caps(
            r#"<?xml version="1.0"?><caps><searching>
            <search available="yes" supportedParams="q"/>
            <tv-search available="yes" supportedParams="q,season,ep,tvdbid"/>
            <movie-search available="no" supportedParams="q"/></searching></caps>"#,
        )
        .unwrap();
        assert_eq!(caps.movie, None);
        assert!(caps.tv.unwrap().contains(&"tvdbid".to_string()));
        let e = read_caps(r#"<error code="100" description="Invalid API Key"/>"#).unwrap_err();
        assert!(e.to_string().contains("Invalid API Key"));
        assert!(read_caps("<html>nope").is_err());
    }

    #[test]
    fn reads_torznab_items() {
        let xml = r#"<rss xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
          <item><title>A.2001.1080p</title><guid>http://t/1</guid>
            <pubDate>Sun, 20 Jan 2008 00:00:00 +0000</pubDate>
            <size>123</size><link>http://t/dl/1</link>
            <enclosure url="http://t/dl/1?a=1&amp;b=2" length="123" type="application/x-bittorrent"/>
            <torznab:attr name="seeders" value="4"/><torznab:attr name="imdbid" value="tt0000042"/></item>
          <item><title>B</title><link>http://t/dl/2</link><torznab:attr name="seeders" value="0"/></item>
        </channel></rss>"#;
        let r = read_releases(xml, &ix()).unwrap();
        assert_eq!(r.len(), 1, "no seeders, no release");
        assert_eq!(r[0].link, "http://t/dl/1?a=1&b=2");
        assert_eq!(
            (r[0].size, r[0].seeders, r[0].imdb),
            (123, Some(4), Some(42))
        );
        assert_eq!(r[0].published, Some(1_200_787_200));
    }

    #[test]
    fn asks_by_id_then_by_name() {
        let caps = Caps {
            movie: Some(vec!["q".into(), "imdbid".into()]),
            tv: Some(vec!["q".into(), "season".into(), "ep".into()]),
        };
        let m = title(Kind::Movie, "Ocean's Eleven: X", 2001);
        let q = queries(
            &ix(),
            &caps,
            &Query {
                title: &m,
                season: None,
                date: None,
            },
        );
        assert_eq!(q.len(), 2);
        assert!(q[0].contains(&("imdbid", "0000042".into())));
        assert!(q[1].contains(&("q", "Oceans Eleven X 2001".into())));
        let t = title(Kind::Tv, "Show", 2001);
        let q = queries(
            &ix(),
            &caps,
            &Query {
                title: &t,
                season: Some((1, Some(2))),
                date: Some("2024-05-01"),
            },
        );
        assert_eq!(q.len(), 2, "no usable id");
        assert!(q[0].contains(&("q", "Show S01E02".into())));
        assert!(q[1].contains(&("q", "Show 2024 05 01".into())));
        assert!(q[0].contains(&("cat", "5000".into())));
    }
}
