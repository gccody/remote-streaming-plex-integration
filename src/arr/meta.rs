//! Title metadata for the indexer: names, years, running times and episode
//! lists by TMDB id (cno.to's open TMDB mirror), and TVDB ids mapped to TMDB
//! ids (Sonarr's own metadata service, which Sonarr users reach anyway).

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use moka::future::Cache;
use serde_json::Value;
use url::Url;

use crate::http::{Headers, Http};

const TMDB: &str = "https://cno.to/api/";
const SKYHOOK: &str = "https://skyhook.sonarr.tv/v1/tvdb/shows/en/";

#[derive(Debug, Clone)]
pub struct Movie {
    pub title: String,
    pub year: Option<u16>,
    /// Minutes.
    pub runtime: Option<u32>,
    /// Release date, `YYYY-MM-DD`.
    pub date: Option<String>,
    pub imdb: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Show {
    pub title: String,
    /// Minutes per episode.
    pub runtime: Option<u32>,
    /// Season numbers, specials excluded.
    pub seasons: Vec<u32>,
    /// The last episode aired.
    pub last: Option<(u32, u32)>,
    pub imdb: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Episode {
    pub season: u32,
    pub episode: u32,
    pub runtime: Option<u32>,
    /// Air date, `YYYY-MM-DD`.
    pub date: Option<String>,
}

/// Cached lookups (metadata rarely changes within hours).
pub struct Meta {
    http: Http,
    json: Cache<String, Arc<Value>>,
}

impl Meta {
    pub fn new(http: Http) -> Self {
        Self {
            http,
            json: Cache::builder()
                .max_capacity(4096)
                .time_to_live(Duration::from_secs(3 * 3600))
                .build(),
        }
    }

    async fn get(&self, url: String) -> Result<Arc<Value>> {
        let http = self.http.clone();
        self.json
            .try_get_with(url.clone(), async move {
                let u = Url::parse(&url)?;
                let text = http.get_text(&u, &Headers::new()).await?;
                let v: Value = serde_json::from_str(&text).with_context(|| url.to_string())?;
                if let Some(e) = v["error"].as_str() {
                    return Err(anyhow!("{url}: {e}"));
                }
                Ok(Arc::new(v))
            })
            .await
            .map_err(|e| anyhow!("{e:#}"))
    }

    pub async fn movie(&self, tmdb: u64) -> Result<Movie> {
        let v = self.get(format!("{TMDB}movie/{tmdb}")).await?;
        Ok(Movie {
            title: title(&v)?,
            year: year(&v),
            runtime: num(&v["runtime"]),
            date: v["date"].as_str().map(str::to_owned),
            imdb: v["imdbId"].as_str().map(str::to_owned),
        })
    }

    pub async fn show(&self, tmdb: u64) -> Result<Show> {
        let v = self.get(format!("{TMDB}tv/{tmdb}")).await?;
        let seasons = v["seasonList"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| {
                let n = num(&s["number"])?;
                (n > 0 && num(&s["episodes"]).unwrap_or(0) > 0).then_some(n)
            })
            .collect();
        let l = &v["lastEpisode"];
        let last = num(&l["season"]).zip(num(&l["episode"]));
        Ok(Show {
            title: title(&v)?,
            runtime: num(&v["runtime"]),
            seasons,
            last,
            imdb: v["imdbId"].as_str().map(str::to_owned),
        })
    }

    pub async fn season(&self, tmdb: u64, season: u32) -> Result<Vec<Episode>> {
        let v = self.get(format!("{TMDB}tv/{tmdb}/season/{season}")).await?;
        Ok(v["episodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| {
                Some(Episode {
                    season: num(&e["season"]).unwrap_or(season),
                    episode: num(&e["episode"])?,
                    runtime: num(&e["runtime"]),
                    date: e["date"].as_str().map(str::to_owned),
                })
            })
            .collect())
    }

    /// The TMDB id of a TVDB show.
    pub async fn tvdb_to_tmdb(&self, tvdb: u64) -> Result<u64> {
        let v = self.get(format!("{SKYHOOK}{tvdb}")).await?;
        v["tmdbId"]
            .as_u64()
            .filter(|&id| id > 0)
            .ok_or_else(|| anyhow!("no TMDB id for TVDB {tvdb}"))
    }

    /// TMDB ids of titles named like `query`, best match first.
    pub async fn search(&self, query: &str, tv: bool) -> Result<Vec<u64>> {
        let mut u = Url::parse(&format!("{TMDB}search"))?;
        u.query_pairs_mut().append_pair("q", query);
        let v = self.get(u.to_string()).await?;
        let want = if tv { "tv" } else { "movie" };
        Ok(v["results"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| r["type"].as_str() == Some(want))
            .filter_map(|r| r["id"].as_u64())
            .collect())
    }
}

fn title(v: &Value) -> Result<String> {
    v["title"]
        .as_str()
        .or_else(|| v["name"].as_str())
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("no title"))
}

fn year(v: &Value) -> Option<u16> {
    num(&v["year"]).and_then(|y| u16::try_from(y).ok())
}

fn num(v: &Value) -> Option<u32> {
    v.as_u64().and_then(|n| u32::try_from(n).ok())
}
