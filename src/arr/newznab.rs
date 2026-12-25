//! The Newznab indexer Sonarr and Radarr search.
//!
//! - `t=caps`: what can be searched (TV by TMDB/TVDB id, season, episode;
//!   movies by TMDB id; names).
//! - `t=tvsearch` / `t=movie` / `t=search`: one release per movie or aired
//!   episode that a provider offers. With no query (the *arrs' RSS sync), the
//!   latest episodes of shows grabbed before.
//! - `t=get&id=...`: the "NZB" of a release, which only names the title.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use anyhow::{Result, anyhow};
use axum::response::Response;
use regex::Regex;
use tracing::{debug, info, warn};

use super::{Arr, Status, Want, respond};
use crate::catalog::unix_now;
use crate::dates::{parse_date, rfc2822};

type Params = HashMap<String, String>;

/// Most episodes one search answers with.
const MAX_RESULTS: usize = 300;
/// The RSS feed lists episodes aired this many days ago at most.
const RSS_DAYS: u64 = 14;
/// Shows the RSS feed follows (most recently grabbed first).
const RSS_SHOWS: usize = 50;

/// A release as the indexer lists it.
struct Release {
    want: Want,
    tvdb: Option<u64>,
    imdb: Option<String>,
    title: String,
    size: u64,
    /// Unix seconds.
    published: u64,
}

pub async fn handle(arr: &Arc<Arr>, p: &Params, base: &str) -> Response {
    let t = p.get("t").map_or("", String::as_str);
    if t == "caps" {
        return xml(caps());
    }
    if !arr.key_ok(p) {
        return error(100, "Incorrect user credentials");
    }
    let result = match t {
        "get" => return get(p),
        "tvsearch" | "tv-search" => search_tv(arr, p).await,
        "movie" | "movie-search" => search_movie(arr, p).await,
        "search" => search_any(arr, p).await,
        _ => return error(202, &format!("No such function ({t})")),
    };
    // The *arrs page with offset; everything comes on the first page.
    let offset: usize = p.get("offset").and_then(|o| o.parse().ok()).unwrap_or(0);
    match result {
        Ok(mut releases) => {
            if offset > 0 {
                releases.clear();
            }
            let real = releases.len();
            // An empty feed fails the *arrs' "Test" of the indexer.
            if releases.is_empty() && offset == 0 && is_feed(p) {
                return xml(feed(arr, base, &[], true));
            }
            debug!("{t} {:?}: {real} releases", query_summary(p));
            xml(feed(arr, base, &releases, false))
        }
        Err(e) => {
            warn!("{t} {:?}: {e:#}", query_summary(p));
            error(900, &format!("{e:#}"))
        }
    }
}

fn query_summary(p: &Params) -> Vec<String> {
    let mut v: Vec<String> = p
        .iter()
        .filter(|(k, _)| !matches!(k.as_str(), "apikey" | "extended" | "limit" | "offset" | "t"))
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    v.sort();
    v
}

/// A request with nothing to look for: the RSS sync (or a connection test).
fn is_feed(p: &Params) -> bool {
    ["q", "tvdbid", "tmdbid", "imdbid", "season", "ep"]
        .iter()
        .all(|k| p.get(*k).is_none_or(|v| v.trim().is_empty()))
}

fn param<T: std::str::FromStr>(p: &Params, k: &str) -> Option<T> {
    p.get(k)?
        .trim()
        .trim_start_matches(['S', 's', 'E', 'e'])
        .parse()
        .ok()
}

static EPISODE_IN_QUERY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(.*?)\s*\bs(\d{1,3})(?:\s*e(\d{1,4}))?\b").expect("valid regex")
});

async fn search_tv(arr: &Arc<Arr>, p: &Params) -> Result<Vec<Release>> {
    let mut season: Option<u32> = param(p, "season");
    let mut ep: Option<u32> = param(p, "ep");
    let tvdb: Option<u64> = param(p, "tvdbid");
    let tmdb = if let Some(id) = param::<u64>(p, "tmdbid") {
        Some(id)
    } else if let Some(t) = tvdb {
        Some(arr.meta.tvdb_to_tmdb(t).await?)
    } else if let Some(q) = p.get("q").filter(|q| !q.trim().is_empty()) {
        let mut name = q.trim().to_string();
        if let Some(c) = EPISODE_IN_QUERY.captures(q) {
            name = c[1].to_string();
            season = season.or_else(|| c[2].parse().ok());
            ep = ep.or_else(|| c.get(3).and_then(|m| m.as_str().parse().ok()));
        }
        arr.meta.search(&name, true).await?.first().copied()
    } else {
        return rss_tv(arr).await;
    };
    let Some(tmdb) = tmdb else {
        return Ok(Vec::new());
    };
    // Daily shows (season = year, ep = "MM/DD") aren't numbered like TMDB.
    if p.get("ep").is_some_and(|e| e.contains('/')) {
        return Ok(Vec::new());
    }
    episodes(arr, tmdb, tvdb, season, ep, &Feed::default()).await
}

/// What the RSS feed leaves out of [`episodes`].
#[derive(Default)]
struct Feed {
    /// Aired before this (unix seconds).
    aired_before: u64,
    /// Grabbed already.
    grabbed: HashSet<Want>,
}

/// Releases for the aired episodes of a show: one, a season, or all.
async fn episodes(
    arr: &Arc<Arr>,
    tmdb: u64,
    tvdb: Option<u64>,
    season: Option<u32>,
    ep: Option<u32>,
    feed: &Feed,
) -> Result<Vec<Release>> {
    let show = arr.meta.show(tmdb).await?;
    let seasons: Vec<u32> = match season {
        Some(s) => vec![s],
        None => show.seasons.clone(),
    };
    let today = unix_now();
    let mut found = Vec::new();
    for s in seasons {
        let eps = match arr.meta.season(tmdb, s).await {
            Ok(e) => e,
            Err(e) => {
                debug!("TMDB {tmdb} season {s}: {e:#}");
                continue;
            }
        };
        for e in eps {
            if ep.is_some_and(|want| want != e.episode) {
                continue;
            }
            let Some(aired) = e.date.as_deref().and_then(parse_date) else {
                continue;
            };
            let want = Want::Episode {
                tmdb,
                season: e.season,
                episode: e.episode,
            };
            if aired > today || aired < feed.aired_before || feed.grabbed.contains(&want) {
                continue;
            }
            found.push((e, aired));
            if found.len() >= MAX_RESULTS {
                break;
            }
        }
    }
    let wants: Vec<Want> = found
        .iter()
        .map(|(e, _)| Want::Episode {
            tmdb,
            season: e.season,
            episode: e.episode,
        })
        .collect();
    let offered: HashSet<Want> = arr.filter_offered(wants).await.into_iter().collect();
    let releases: Vec<Release> = found
        .into_iter()
        .filter_map(|(e, aired)| {
            let want = Want::Episode {
                tmdb,
                season: e.season,
                episode: e.episode,
            };
            offered.contains(&want).then(|| Release {
                want,
                tvdb,
                imdb: show.imdb.clone(),
                title: format!(
                    "{}.S{:02}E{:02}.{}-plexstream",
                    dotted(&show.title),
                    e.season,
                    e.episode,
                    arr.cfg.quality
                ),
                size: size(arr, e.runtime.or(show.runtime).unwrap_or(45)),
                published: aired,
            })
        })
        .collect();
    let what = match (season, ep) {
        (Some(s), Some(e)) => format!("S{s:02}E{e:02}"),
        (Some(s), None) => format!("season {s}"),
        _ => "all seasons".into(),
    };
    let n = releases.len();
    // The feed runs every 15 minutes: only searches are worth a line.
    if feed.aired_before > 0 {
        debug!("feed: {} {what}: {n} new releases", show.title);
    } else {
        info!("search: {} {what}: {n} releases", show.title);
    }
    Ok(releases)
}

/// The RSS feed: recently aired episodes of shows grabbed before, so new
/// episodes get grabbed without a manual search. Episodes grabbed already
/// are left out: the *arrs see the stream's real quality once imported,
/// and an upgrade-hungry profile would grab the same stream over and over.
async fn rss_tv(arr: &Arc<Arr>) -> Result<Vec<Release>> {
    let mut feed = Feed {
        aired_before: unix_now().saturating_sub(RSS_DAYS * 86_400),
        grabbed: HashSet::new(),
    };
    let shows: Vec<(u64, Option<u64>)> = {
        let jobs = arr.jobs.lock().unwrap();
        feed.grabbed = jobs
            .values()
            .filter(|j| j.status != Status::Failed)
            .map(|j| j.want)
            .collect();
        let mut seen = HashSet::new();
        let mut by_recent: Vec<_> = jobs.values().collect();
        by_recent.sort_by_key(|j| std::cmp::Reverse(j.added));
        by_recent
            .into_iter()
            .filter_map(|j| match j.want {
                Want::Episode { tmdb, .. } => seen.insert(tmdb).then_some((tmdb, j.tvdb)),
                Want::Movie { .. } => None,
            })
            .take(RSS_SHOWS)
            .collect()
    };
    let mut out = Vec::new();
    for (tmdb, tvdb) in shows {
        let Ok(show) = arr.meta.show(tmdb).await else {
            continue;
        };
        let Some((last_season, _)) = show.last else {
            continue;
        };
        let recent = match episodes(arr, tmdb, tvdb, Some(last_season), None, &feed).await {
            Ok(r) => r,
            Err(e) => {
                debug!("feed: TMDB {tmdb}: {e:#}");
                continue;
            }
        };
        out.extend(recent);
    }
    Ok(out)
}

async fn search_movie(arr: &Arc<Arr>, p: &Params) -> Result<Vec<Release>> {
    let tmdb = if let Some(id) = param::<u64>(p, "tmdbid") {
        Some(id)
    } else if let Some(q) = p.get("q").filter(|q| !q.trim().is_empty()) {
        arr.meta.search(q.trim(), false).await?.first().copied()
    } else {
        // No feed for movies: Radarr searches when a movie is added.
        return Ok(Vec::new());
    };
    let Some(tmdb) = tmdb else {
        return Ok(Vec::new());
    };
    let movie = arr.meta.movie(tmdb).await?;
    let released = movie.date.as_deref().and_then(parse_date);
    if released.is_none_or(|d| d > unix_now()) {
        info!("search: {} isn't out yet", movie.title);
        return Ok(Vec::new());
    }
    let want = Want::Movie { tmdb };
    if !arr.offered(want).await {
        info!("search: {}: no provider has it", movie.title);
        return Ok(Vec::new());
    }
    let year = movie.year.map(|y| format!(".{y}")).unwrap_or_default();
    info!("search: {}: 1 release", movie.title);
    Ok(vec![Release {
        want,
        tvdb: None,
        imdb: movie.imdb.clone(),
        title: format!(
            "{}{year}.{}-plexstream",
            dotted(&movie.title),
            arr.cfg.quality
        ),
        size: size(arr, movie.runtime.unwrap_or(100)),
        published: released.unwrap_or(0),
    }])
}

/// `t=search`: by category, else by whether the query names an episode.
async fn search_any(arr: &Arc<Arr>, p: &Params) -> Result<Vec<Release>> {
    let cats = p.get("cat").map_or("", String::as_str);
    let tv = cats.split(',').any(|c| c.trim().starts_with('5'));
    let movies = cats.split(',').any(|c| c.trim().starts_with('2'));
    let q = p.get("q").map_or("", String::as_str);
    if tv && !movies || EPISODE_IN_QUERY.is_match(q) {
        return search_tv(arr, p).await;
    }
    if movies && !tv || q.trim().is_empty() {
        return search_movie(arr, p).await;
    }
    let mut out = search_movie(arr, p).await?;
    out.extend(search_tv(arr, p).await?);
    Ok(out)
}

/// The "NZB" of a release: valid enough for the *arrs to pass it on to the
/// download client, which only reads the release id from it.
fn get(p: &Params) -> Response {
    let Some(id) = p.get("id").filter(|id| Want::parse_id(id).is_some()) else {
        return error(300, "No such item");
    };
    let title = p.get("title").cloned().unwrap_or_else(|| id.clone());
    let nzb = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE nzb PUBLIC "-//newzBin//DTD NZB 1.1//EN" "http://www.newzbin.com/DTD/nzb/nzb-1.1.dtd">
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
 <head>
  <meta type="plexstream">{id}</meta>
  <meta type="name">{title}</meta>
 </head>
 <file poster="plexstream" date="{date}" subject="&quot;{title}.mkv&quot; yEnc (1/1)">
  <groups><group>alt.binaries.plexstream</group></groups>
  <segments><segment bytes="1" number="1">{id}@plexstream</segment></segments>
 </file>
</nzb>
"#,
        id = esc(id),
        title = esc(&title),
        date = unix_now(),
    );
    respond("application/x-nzb", nzb)
}

/// Read the release id back out of an NZB made by [`get`].
pub fn release_of(nzb: &str) -> Result<(Want, Option<u64>)> {
    static META: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"<meta type="plexstream">([^<]+)</meta>"#).expect("valid regex")
    });
    let id = META
        .captures(nzb)
        .map(|c| c[1].to_string())
        .ok_or_else(|| anyhow!("not a plexstream NZB"))?;
    Want::parse_id(&id).ok_or_else(|| anyhow!("bad release id {id:?}"))
}

fn size(arr: &Arr, minutes: u32) -> u64 {
    u64::from(minutes.max(1)) * arr.cfg.mb_per_minute.max(1) * (1 << 20)
}

/// `Marvel's Agents of S.H.I.E.L.D.` -> `Marvels.Agents.of.S.H.I.E.L.D`.
fn dotted(title: &str) -> String {
    let mut out = String::new();
    for c in title.chars() {
        match c {
            '\'' | '’' | '`' => {}
            '&' => out.push_str(".and."),
            c if c.is_alphanumeric() => out.push(c),
            _ => out.push('.'),
        }
    }
    let mut collapsed = String::with_capacity(out.len());
    for c in out.chars() {
        if c == '.' && collapsed.ends_with('.') {
            continue;
        }
        collapsed.push(c);
    }
    collapsed.trim_matches('.').to_string()
}

fn categories(r: &Release, quality: &str) -> [u32; 2] {
    let uhd = quality.contains("2160") || quality.to_ascii_lowercase().contains("4k");
    match (r.want, uhd) {
        (Want::Movie { .. }, false) => [2000, 2040],
        (Want::Movie { .. }, true) => [2000, 2045],
        (Want::Episode { .. }, false) => [5000, 5040],
        (Want::Episode { .. }, true) => [5000, 5045],
    }
}

fn feed(arr: &Arr, base: &str, releases: &[Release], placeholder: bool) -> String {
    let mut items = String::new();
    let key = &arr.api_key;
    for r in releases {
        let id = r.want.id(r.tvdb);
        let link = format!(
            "{base}?t=get&id={}&title={}&apikey={}",
            enc(&id),
            enc(&r.title),
            enc(key)
        );
        let cats = categories(r, &arr.cfg.quality);
        let mut attrs = format!(
            r#"<newznab:attr name="category" value="{}"/><newznab:attr name="category" value="{}"/><newznab:attr name="size" value="{}"/><newznab:attr name="tmdbid" value="{}"/>"#,
            cats[0],
            cats[1],
            r.size,
            r.want.tmdb()
        );
        if let Some(t) = r.tvdb {
            attrs += &format!(r#"<newznab:attr name="tvdbid" value="{t}"/>"#);
        }
        if let Some(imdb) = &r.imdb {
            let digits = imdb.trim_start_matches("tt");
            attrs += &format!(r#"<newznab:attr name="imdb" value="{}"/>"#, esc(digits));
        }
        if let Some((s, e)) = r.want.episode() {
            attrs += &format!(
                r#"<newznab:attr name="season" value="S{s:02}"/><newznab:attr name="episode" value="E{e:02}"/>"#
            );
        }
        items += &format!(
            r#"
  <item>
   <title>{title}</title>
   <guid isPermaLink="false">plexstream-{id}</guid>
   <link>{link}</link>
   <comments>{link}</comments>
   <pubDate>{date}</pubDate>
   <category>{cat}</category>
   <description>{title}</description>
   <enclosure url="{link}" length="{size}" type="application/x-nzb"/>
   {attrs}
  </item>"#,
            title = esc(&r.title),
            id = esc(&id),
            link = esc(&link),
            date = rfc2822(r.published),
            cat = cats[1],
            size = r.size,
        );
    }
    if placeholder {
        // Not a parseable release: the *arrs skip it, but the feed isn't empty.
        items += &format!(
            r#"
  <item>
   <title>plexstream-feed</title>
   <guid isPermaLink="false">plexstream-feed</guid>
   <link>{base}</link>
   <pubDate>{}</pubDate>
   <enclosure url="{base}" length="1" type="application/x-nzb"/>
   <newznab:attr name="category" value="5000"/><newznab:attr name="category" value="2000"/><newznab:attr name="size" value="1"/>
  </item>"#,
            rfc2822(unix_now())
        );
    }
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:atom="http://www.w3.org/2005/Atom" xmlns:newznab="http://www.newznab.com/DTD/2010/feeds/attributes/">
 <channel>
  <title>plexstream</title>
  <description>plexstream streams</description>
  <newznab:response offset="0" total="{n}"/>{items}
 </channel>
</rss>
"#,
        n = releases.len()
    )
}

fn caps() -> String {
    r#"<?xml version="1.0" encoding="UTF-8"?>
<caps>
 <server version="1.0" title="plexstream" strapline="streams, not downloads"/>
 <limits max="300" default="300"/>
 <searching>
  <search available="yes" supportedParams="q"/>
  <tv-search available="yes" supportedParams="q,season,ep,tvdbid,tmdbid"/>
  <movie-search available="yes" supportedParams="q,tmdbid"/>
 </searching>
 <categories>
  <category id="2000" name="Movies">
   <subcat id="2040" name="Movies/HD"/>
   <subcat id="2045" name="Movies/UHD"/>
  </category>
  <category id="5000" name="TV">
   <subcat id="5040" name="TV/HD"/>
   <subcat id="5045" name="TV/UHD"/>
  </category>
 </categories>
</caps>
"#
    .to_string()
}

fn error(code: u32, description: &str) -> Response {
    xml(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<error code="{code}" description="{}"/>
"#,
        esc(description)
    ))
}

fn xml(body: String) -> Response {
    respond("application/xml; charset=utf-8", body)
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_names() {
        assert_eq!(
            dotted("Marvel's Agents of S.H.I.E.L.D."),
            "Marvels.Agents.of.S.H.I.E.L.D"
        );
        assert_eq!(dotted("Law & Order: SVU"), "Law.and.Order.SVU");
        assert_eq!(dotted("Shōgun"), "Shōgun");
        assert_eq!(dotted("  WALL·E "), "WALL.E");
    }

    #[test]
    fn queries_with_episodes() {
        let c = EPISODE_IN_QUERY.captures("Breaking Bad S02E03").unwrap();
        assert_eq!(&c[1], "Breaking Bad");
        assert_eq!(&c[2], "02");
        assert_eq!(&c[3], "03");
        let c = EPISODE_IN_QUERY.captures("Breaking Bad s02").unwrap();
        assert!(c.get(3).is_none());
        assert!(!EPISODE_IN_QUERY.is_match("Fight Club"));
    }

    #[test]
    fn nzb_carries_the_release() {
        let nzb = r#"<nzb><head><meta type="plexstream">tv-1396-1-2-81189</meta></head></nzb>"#;
        let (want, tvdb) = release_of(nzb).unwrap();
        assert_eq!(
            want,
            Want::Episode {
                tmdb: 1396,
                season: 1,
                episode: 2
            }
        );
        assert_eq!(tvdb, Some(81189));
        assert!(release_of("<nzb/>").is_err());
    }
}
