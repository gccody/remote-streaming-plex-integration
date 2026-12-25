//! Title metadata: search, listings, details and episode lists.
//!
//! From TMDB when an API key is set, else from an open mirror of it. Both
//! are turned into the same types here, so nothing else knows the difference.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use moka::future::Cache;
use reqwest::StatusCode;
use serde::Serialize;
use serde_json::Value;
use url::Url;

use super::db::Kind;
use super::error::{Refusal, not_found};
use super::settings::Metadata;

const TMDB: &str = "https://api.themoviedb.org/3";
const MIRROR: &str = "https://cno.to/api";
const SKYHOOK: &str = "https://skyhook.sonarr.tv/v1/tvdb/search/en/";

/// A title in a list.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Card {
    pub kind: Kind,
    pub tmdb: u64,
    pub name: String,
    pub year: Option<u16>,
    pub poster: Option<String>,
    pub backdrop: Option<String>,
    pub overview: String,
    pub rating: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Page {
    pub page: u32,
    pub pages: u32,
    pub results: Vec<Card>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Season {
    pub number: u32,
    pub name: String,
    pub episodes: u32,
    pub year: Option<u16>,
    pub poster: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Details {
    #[serde(flatten)]
    pub card: Card,
    pub original_name: Option<String>,
    pub imdb: Option<String>,
    pub tvdb: Option<u64>,
    /// Minutes (per episode for shows).
    pub runtime: Option<u32>,
    /// `YYYY-MM-DD`: released, or first aired.
    pub released: Option<String>,
    /// Original language (ISO 639-1).
    pub language: Option<String>,
    pub genres: Vec<String>,
    /// `Released`, `Returning Series`, `Ended`...
    pub status: String,
    /// Specials excluded.
    pub seasons: Vec<Season>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Episode {
    pub season: u32,
    pub episode: u32,
    pub name: String,
    pub date: Option<String>,
    pub runtime: Option<u32>,
}

/// Listings the discover page offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Listing {
    Trending,
    Movies,
    Tv,
    Upcoming,
}

pub struct Meta {
    client: reqwest::Client,
    cache: Cache<String, Arc<Value>>,
}

impl Meta {
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            client,
            cache: Cache::builder()
                .max_capacity(2000)
                .time_to_live(Duration::from_secs(3600))
                .build(),
        }
    }

    /// Forget cached answers (after the settings changed, or to refresh).
    pub fn clear(&self) {
        self.cache.invalidate_all();
    }

    async fn get(&self, url: Url, token: Option<&str>) -> Result<Arc<Value>> {
        let key = url.to_string();
        let fetch = async {
            // Errors never show the query: it can hold the API key.
            let shown = format!("{}{}", url.host_str().unwrap_or(""), url.path());
            for attempt in 1..=3u64 {
                let mut req = self
                    .client
                    .get(url.clone())
                    .timeout(Duration::from_secs(20));
                if let Some(t) = token {
                    req = req.bearer_auth(t);
                }
                let resp = match req.send().await {
                    Ok(r) => r,
                    Err(e) if attempt < 3 && (e.is_connect() || e.is_timeout()) => {
                        tokio::time::sleep(Duration::from_millis(500 * attempt)).await;
                        continue;
                    }
                    Err(e) => return Err(anyhow!("{shown}: {}", e.without_url())),
                };
                match resp.status() {
                    StatusCode::TOO_MANY_REQUESTS if attempt < 3 => {
                        tokio::time::sleep(Duration::from_secs(attempt)).await;
                    }
                    StatusCode::UNAUTHORIZED => bail!("TMDB refused the API key"),
                    StatusCode::NOT_FOUND => return Err(not_found("the title")),
                    s if !s.is_success() => bail!("{shown}: HTTP {s}"),
                    _ => {
                        let v: Value = resp
                            .json()
                            .await
                            .map_err(|e| anyhow!("{shown}: {}", e.without_url()))?;
                        if let Some(e) = v["error"].as_str() {
                            bail!("{shown}: {e}");
                        }
                        return Ok(Arc::new(v));
                    }
                }
            }
            bail!("{shown}: too many requests")
        };
        self.cache
            .try_get_with(key, fetch)
            .await
            // The cache shares errors; a refusal must stay one.
            .map_err(|e| match e.downcast_ref::<Refusal>() {
                Some(Refusal(status, msg)) => Refusal(*status, msg.clone()).into(),
                None => anyhow!("{e:#}"),
            })
    }

    /// One API call: `path` like `movie/550`.
    async fn api(&self, cfg: &Metadata, path: &str, query: &[(&str, &str)]) -> Result<Arc<Value>> {
        let official = is_official(cfg);
        let base = match (official, cfg.url.trim_end_matches('/')) {
            (true, "") => TMDB,
            (true, custom) => custom,
            (false, _) => MIRROR,
        };
        let mut url =
            Url::parse(&format!("{base}/{path}")).with_context(|| format!("{base}/{path}"))?;
        // v4 tokens are JWTs; v3 keys go in the query.
        let bearer = official && cfg.api_key.contains('.');
        if !query.is_empty() || official && !bearer {
            let mut q = url.query_pairs_mut();
            for (k, v) in query {
                q.append_pair(k, v);
            }
            if official && !bearer {
                q.append_pair("api_key", &cfg.api_key);
            }
        }
        self.get(url, bearer.then_some(cfg.api_key.as_str())).await
    }

    pub async fn search(&self, cfg: &Metadata, query: &str, page: u32) -> Result<Page> {
        let page = page.max(1).to_string();
        let v = if is_official(cfg) {
            let q = [
                ("query", query),
                ("page", &page),
                ("include_adult", "false"),
            ];
            self.api(cfg, "search/multi", &q).await?
        } else {
            self.api(cfg, "search", &[("q", query), ("page", &page)])
                .await?
        };
        Ok(read_page(&v, None))
    }

    pub async fn list(&self, cfg: &Metadata, list: Listing, page: u32) -> Result<Page> {
        let page = page.max(1).to_string();
        if is_official(cfg) {
            let (path, kind) = match list {
                Listing::Trending => ("trending/all/week", None),
                Listing::Movies => ("movie/popular", Some(Kind::Movie)),
                Listing::Tv => ("tv/popular", Some(Kind::Tv)),
                Listing::Upcoming => ("movie/upcoming", Some(Kind::Movie)),
            };
            let v = self.api(cfg, path, &[("page", &page)]).await?;
            return Ok(read_page(&v, kind));
        }
        let browse = |kind: &'static str| {
            let page = page.clone();
            async move {
                self.api(cfg, "browse", &[("type", kind), ("page", &page)])
                    .await
            }
        };
        match list {
            // The mirror has no such lists: mix what is popular.
            Listing::Trending | Listing::Upcoming => {
                let (m, t) = tokio::try_join!(browse("movie"), browse("tv"))?;
                let (m, t) = (read_page(&m, None), read_page(&t, None));
                let mut results = Vec::new();
                let (mut a, mut b) = (m.results.into_iter(), t.results.into_iter());
                loop {
                    let pair = (a.next(), b.next());
                    if let (None, None) = pair {
                        break;
                    }
                    results.extend(pair.0);
                    results.extend(pair.1);
                }
                Ok(Page {
                    page: m.page,
                    pages: m.pages,
                    results,
                })
            }
            Listing::Movies => Ok(read_page(&*browse("movie").await?, None)),
            Listing::Tv => Ok(read_page(&*browse("tv").await?, None)),
        }
    }

    pub async fn details(&self, cfg: &Metadata, kind: Kind, tmdb: u64) -> Result<Details> {
        let path = format!("{}/{tmdb}", kind.as_str());
        let v = if is_official(cfg) {
            let q = [("append_to_response", "external_ids")];
            self.api(cfg, &path, &q).await?
        } else {
            self.api(cfg, &path, &[]).await?
        };
        let mut d = read_details(&v, kind)?;
        if kind == Kind::Tv && d.tvdb.is_none() {
            // Many indexers know shows by TVDB id only.
            d.tvdb = self.tvdb_id(tmdb).await;
        }
        Ok(d)
    }

    async fn tvdb_id(&self, tmdb: u64) -> Option<u64> {
        let mut url = Url::parse(SKYHOOK).ok()?;
        url.query_pairs_mut()
            .append_pair("term", &format!("tmdb:{tmdb}"));
        let v = self.get(url, None).await.ok()?;
        v.as_array()?
            .iter()
            .find(|s| s["tmdbId"].as_u64() == Some(tmdb))?["tvdbId"]
            .as_u64()
    }

    pub async fn season(&self, cfg: &Metadata, tmdb: u64, season: u32) -> Result<Vec<Episode>> {
        let v = self
            .api(cfg, &format!("tv/{tmdb}/season/{season}"), &[])
            .await?;
        Ok(v["episodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| {
                Some(Episode {
                    season,
                    episode: num(&e["episode"]).or_else(|| num(&e["episode_number"]))?,
                    name: text(&e["title"])
                        .or_else(|| text(&e["name"]))
                        .unwrap_or_default(),
                    date: text(&e["date"]).or_else(|| text(&e["air_date"])),
                    runtime: num(&e["runtime"]).filter(|&r| r > 0),
                })
            })
            .collect())
    }
}

/// Whether TMDB itself is asked. The mirror has fewer lists.
pub fn is_official(cfg: &Metadata) -> bool {
    !cfg.api_key.is_empty()
}

/// A list from either API. `kind` is for lists that don't name it per entry.
fn read_page(v: &Value, kind: Option<Kind>) -> Page {
    let results = v["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let kind = kind.or_else(|| {
                match r["type"].as_str().or_else(|| r["media_type"].as_str())? {
                    "movie" => Some(Kind::Movie),
                    "tv" => Some(Kind::Tv),
                    _ => None,
                }
            })?;
            read_card(r, kind)
        })
        .collect();
    Page {
        page: num(&v["page"]).unwrap_or(1),
        pages: num(&v["totalPages"])
            .or_else(|| num(&v["total_pages"]))
            .unwrap_or(1)
            .min(500),
        results,
    }
}

fn read_card(v: &Value, kind: Kind) -> Option<Card> {
    let date = date(v);
    Some(Card {
        kind,
        tmdb: v["id"].as_u64()?,
        name: text(&v["title"]).or_else(|| text(&v["name"]))?,
        year: num(&v["year"])
            .and_then(|y| u16::try_from(y).ok())
            .or_else(|| date.as_deref()?.get(..4)?.parse().ok()),
        poster: text(&v["poster"]).or_else(|| text(&v["poster_path"])),
        backdrop: text(&v["backdrop"]).or_else(|| text(&v["backdrop_path"])),
        overview: text(&v["overview"]).unwrap_or_default(),
        rating: v["rating"]
            .as_f64()
            .or_else(|| v["vote_average"].as_f64())
            .unwrap_or(0.0),
    })
}

fn date(v: &Value) -> Option<String> {
    ["date", "release_date", "first_air_date"]
        .iter()
        .find_map(|k| text(&v[*k]))
}

fn read_details(v: &Value, kind: Kind) -> Result<Details> {
    let card = read_card(v, kind).ok_or_else(|| anyhow!("unexpected metadata response"))?;
    let ids = &v["external_ids"];
    let seasons = v["seasonList"]
        .as_array()
        .or_else(|| v["seasons"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|s| {
            let number = num(&s["number"]).or_else(|| num(&s["season_number"]))?;
            let episodes = num(&s["episodes"])
                .or_else(|| num(&s["episode_count"]))
                .unwrap_or(0);
            (number > 0 && episodes > 0).then(|| Season {
                number,
                name: text(&s["name"]).unwrap_or_else(|| format!("Season {number}")),
                episodes,
                year: num(&s["year"])
                    .and_then(|y| u16::try_from(y).ok())
                    .or_else(|| s["air_date"].as_str()?.get(..4)?.parse().ok()),
                poster: text(&s["poster"]).or_else(|| text(&s["poster_path"])),
            })
        })
        .collect();
    let runtime = num(&v["runtime"])
        .or_else(|| num(v["episode_run_time"].get(0)?))
        .or_else(|| num(&v["last_episode_to_air"]["runtime"]))
        .filter(|&r| r > 0);
    Ok(Details {
        original_name: text(&v["original_title"])
            .or_else(|| text(&v["original_name"]))
            .filter(|n| *n != card.name),
        imdb: text(&v["imdbId"])
            .or_else(|| text(&v["imdb_id"]))
            .or_else(|| text(&ids["imdb_id"])),
        tvdb: ids["tvdb_id"].as_u64(),
        runtime,
        released: date(v),
        language: text(&v["originalLanguage"]).or_else(|| text(&v["original_language"])),
        genres: v["genres"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|g| text(g).or_else(|| text(&g["name"])))
            .collect(),
        status: text(&v["status"]).unwrap_or_default(),
        seasons,
        card,
    })
}

fn text(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

fn num(v: &Value) -> Option<u32> {
    v.as_u64().and_then(|n| u32::try_from(n).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_tmdb_and_the_mirror_alike() {
        let tmdb = json!({
            "id": 1396, "name": "Breaking Bad", "original_name": "Breaking Bad",
            "first_air_date": "2008-01-20", "poster_path": "/p.jpg", "backdrop_path": null,
            "overview": "x", "vote_average": 8.9, "episode_run_time": [47],
            "original_language": "en", "genres": [{ "id": 18, "name": "Drama" }],
            "status": "Ended", "external_ids": { "imdb_id": "tt0903747", "tvdb_id": 81189 },
            "seasons": [
                { "season_number": 0, "episode_count": 9, "name": "Specials" },
                { "season_number": 1, "episode_count": 7, "name": "Season 1", "air_date": "2008-01-20", "poster_path": "/s.jpg" }
            ]
        });
        let mirror = json!({
            "id": 1396, "title": "Breaking Bad", "year": 2008, "date": "2008-01-20",
            "poster": "/p.jpg", "overview": "x", "rating": 8.9, "runtime": 47,
            "originalLanguage": "en", "genres": ["Drama"], "status": "Ended", "seasons": 5,
            "imdbId": "tt0903747",
            "seasonList": [{ "number": 1, "name": "Season 1", "episodes": 7, "year": 2008, "poster": "/s.jpg" }]
        });
        let a = read_details(&tmdb, Kind::Tv).unwrap();
        let b = read_details(&mirror, Kind::Tv).unwrap();
        assert_eq!(a.tvdb, Some(81189));
        let same = |d: &Details| {
            let mut v = serde_json::to_value(d).unwrap();
            v["tvdb"] = Value::Null;
            v
        };
        assert_eq!(same(&a), same(&b));
        assert_eq!(a.seasons.len(), 1, "no specials");
    }

    #[test]
    fn lists_skip_people() {
        let v = json!({ "page": 1, "total_pages": 900, "results": [
            { "media_type": "person", "id": 1, "name": "A" },
            { "media_type": "movie", "id": 2, "title": "M", "release_date": "2010-09-30" },
            { "type": "tv", "id": 3, "title": "T", "year": 2011 }
        ]});
        let p = read_page(&v, None);
        assert_eq!(p.pages, 500);
        assert_eq!(p.results.len(), 2);
        assert_eq!(p.results[0].year, Some(2010));
        assert_eq!(p.results[1].kind, Kind::Tv);
    }
}
