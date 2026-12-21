//! TMDB titles: metadata and expansion into playable items.
//!
//! Listers produce [`Title`]s (a TMDB id, movie or show, maybe a name). Here
//! they become one item per movie and one per episode, each resolved through
//! the site's providers. Names, years and season/episode counts come from
//! cno.to's open TMDB mirror (`/api/movie/{id}`, `/api/tv/{id}`) when the
//! site didn't provide them.

use std::collections::HashSet;

use anyhow::{Result, anyhow};
use futures::StreamExt;
use serde_json::Value;
use tracing::{debug, info, warn};
use url::Url;

use super::Ctx;
use crate::http::Headers;
use crate::naming::Media as Named;
use crate::resolve::{DEFAULT_PROVIDERS, Provider, Resolve};
use crate::sources::Discovered;

/// What a catalog page lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Media {
    Movie,
    Tv,
    /// Decide per item (from a `kind` regex group or a JSON media type).
    Infer,
}

/// A title found in a site's catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Title {
    pub tmdb: u64,
    pub tv: bool,
    pub name: Option<String>,
    pub year: Option<u16>,
    /// The listing named one episode (season, episode) rather than a show.
    pub episode: Option<(u32, u32)>,
}

impl Title {
    pub fn new(tmdb: u64, tv: bool) -> Self {
        Self {
            tmdb,
            tv,
            name: None,
            year: None,
            episode: None,
        }
    }
}

/// `movie`, `tv`, `series`, `show`... -> is it TV?
pub fn is_tv_word(s: &str) -> Option<bool> {
    let s = s.to_ascii_lowercase();
    if s.contains("tv") || s.contains("serie") || s.contains("show") || s.contains("episode") {
        Some(true)
    } else if s.contains("movie") || s.contains("film") {
        Some(false)
    } else {
        None
    }
}

/// Site providers first, then the default ones not already listed.
fn providers(site: &[Provider]) -> Vec<Provider> {
    let mut out = site.to_vec();
    for p in DEFAULT_PROVIDERS {
        if !out.contains(p) {
            out.push(*p);
        }
    }
    out
}

const META: &str = "https://cno.to/api/";

struct Meta {
    name: String,
    year: Option<u16>,
    /// (season number, episode count) for shows, specials excluded.
    seasons: Vec<(u32, u32)>,
    /// The last aired episode, if known.
    last: Option<(u32, u32)>,
    /// Minutes (per episode for shows).
    runtime: Option<u32>,
}

async fn meta(ctx: &Ctx<'_>, t: &Title) -> Result<Meta> {
    let kind = if t.tv { "tv" } else { "movie" };
    let url = Url::parse(&format!("{META}{kind}/{}", t.tmdb))?;
    let v: Value = serde_json::from_str(&ctx.http.get_text(&url, &Headers::new()).await?)?;
    let name = v["title"]
        .as_str()
        .or_else(|| v["name"].as_str())
        .ok_or_else(|| anyhow!("no title for {kind} {}", t.tmdb))?
        .to_string();
    let year = v["year"].as_u64().and_then(|y| u16::try_from(y).ok());
    let seasons = v["seasonList"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| {
            let n = u32::try_from(s["number"].as_u64()?).ok()?;
            let eps = u32::try_from(s["episodes"].as_u64()?).ok()?;
            (n > 0 && eps > 0).then_some((n, eps))
        })
        .collect();
    let last = (|| {
        let l = &v["lastEpisode"];
        let s = l["season"]
            .as_u64()
            .or_else(|| l["season_number"].as_u64())?;
        let e = l["episode"]
            .as_u64()
            .or_else(|| l["episode_number"].as_u64())?;
        Some((u32::try_from(s).ok()?, u32::try_from(e).ok()?))
    })();
    let runtime = v["runtime"].as_u64().and_then(|r| u32::try_from(r).ok());
    Ok(Meta {
        name,
        year,
        seasons,
        last,
        runtime,
    })
}

/// Turn titles into items: one per movie, one per episode of a show. Stops
/// once `ctx.limit` items are collected.
pub async fn expand(ctx: &Ctx<'_>, titles: Vec<Title>, site: &[Provider]) -> Vec<Discovered> {
    let providers = providers(site);
    let mut seen = HashSet::new();
    let titles: Vec<Title> = titles
        .into_iter()
        .filter(|t| if t.tv { ctx.shows } else { ctx.movies })
        .filter(|t| seen.insert((t.tv, t.tmdb, t.episode)))
        .collect();

    // Fetch metadata a few at a time, in catalog order.
    let mut metas = futures::stream::iter(titles)
        .map(|t| async move {
            // Always: besides names it gives the running time, which
            // weeds out preview cuts.
            let m = Some(meta(ctx, &t).await);
            (t, m)
        })
        .buffered(6);

    let mut out = Vec::new();
    while let Some((t, m)) = metas.next().await {
        if out.len() >= ctx.limit {
            break;
        }
        let m = match m {
            Some(Ok(m)) => Some(m),
            Some(Err(e)) => {
                if t.name.is_none() || t.tv && t.episode.is_none() {
                    warn!("{}: skipping TMDB {}: {e:#}", ctx.preset.id, t.tmdb);
                    continue;
                }
                None
            }
            None => None,
        };
        let name = t
            .name
            .clone()
            .filter(|n| !n.is_empty())
            .or_else(|| m.as_ref().map(|m| m.name.clone()))
            .unwrap_or_default();
        let year = t.year.or(m.as_ref().and_then(|m| m.year));
        let id = |path: &str| {
            Url::parse(&format!("{}#tmdb/{path}", ctx.preset.home)).expect("valid id URL")
        };
        if !t.tv {
            out.push(Discovered::resolved(
                Named::movie(&name, year),
                id(&format!("movie/{}", t.tmdb)),
                Resolve::Tmdb {
                    tmdb: t.tmdb,
                    episode: None,
                    providers: providers.clone(),
                    runtime: m.as_ref().and_then(|m| m.runtime),
                },
            ));
            continue;
        }
        let show = match year {
            Some(y) => format!("{name} ({y})"),
            None => name.clone(),
        };
        let episodes: Vec<(u32, u32)> = match (t.episode, &m) {
            (Some(ep), _) => vec![ep],
            (None, Some(m)) => m
                .seasons
                .iter()
                .flat_map(|&(s, n)| (1..=n).map(move |e| (s, e)))
                .filter(|&ep| m.last.is_none_or(|last| ep <= last))
                .collect(),
            (None, None) => vec![],
        };
        debug!("{}: {show}: {} episodes", ctx.preset.id, episodes.len());
        if ctx.max_show_episodes > 0 && episodes.len() > ctx.max_show_episodes {
            info!(
                "{}: skipping {show}: {} episodes (max_show_episodes = {})",
                ctx.preset.id,
                episodes.len(),
                ctx.max_show_episodes
            );
            continue;
        }
        for (s, e) in episodes {
            if out.len() >= ctx.limit {
                break;
            }
            out.push(Discovered::resolved(
                Named::episode(&show, s, e),
                id(&format!("tv/{}/{s}/{e}", t.tmdb)),
                Resolve::Tmdb {
                    tmdb: t.tmdb,
                    episode: Some((s, e)),
                    providers: providers.clone(),
                    runtime: m.as_ref().and_then(|m| m.runtime),
                },
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_providers_come_first() {
        let p = providers(&[Provider::Vidrock]);
        assert_eq!(p[0], Provider::Vidrock);
        assert_eq!(p.len(), DEFAULT_PROVIDERS.len());
    }

    #[test]
    fn tv_words() {
        assert_eq!(is_tv_word("tv"), Some(true));
        assert_eq!(is_tv_word("series"), Some(true));
        assert_eq!(is_tv_word("movie"), Some(false));
        assert_eq!(is_tv_word("x"), None);
    }
}
