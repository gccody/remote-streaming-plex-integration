//! hdtoday24 (now hdtoday.zip): listing pages name titles by site ids; the
//! TMDB id only shows up in the embed links its server list hands out:
//!
//! - movie: `ajax/episode/list/<id>` -> server `data-id`s
//! - show: `ajax/season/list/<id>` -> season -> `ajax/season/episodes/<season>`
//!   -> episode -> `ajax/episode/servers/<episode>` -> server `data-id`s
//! - `ajax/episode/sources/<server>` -> `{"link":"https://vixsrc.to/tv/<tmdb>/1/1"}`

use std::collections::HashSet;
use std::sync::LazyLock;

use anyhow::{Result, anyhow};
use futures::StreamExt;
use regex::Regex;
use serde_json::Value;
use tracing::debug;

use super::Ctx;
use super::tmdb::{Media, Title};

/// Never read more than this many listing pages.
const MAX_PAGES: u32 = 100;

static CARD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"href="[^"]*/(?P<kind>movie|tv)/[^"/]+-(?P<id>[A-Za-z0-9]+)""#).unwrap()
});
static DATA_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"data-id="(?P<id>[A-Za-z0-9]+)""#).unwrap());
static TMDB: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/(?:movie|tv)/(?P<id>\d+)|[?&]tmdb=(?P<q>\d+)").unwrap());

pub async fn list(ctx: &Ctx<'_>, template: &str, kind: Media) -> Result<Vec<Title>> {
    let mut out: Vec<Title> = Vec::new();
    let mut seen = HashSet::new();
    for page in 1..=MAX_PAGES {
        let url = template.replace("{page}", &page.to_string());
        let text = match ctx.get(&url).await {
            Ok(t) => t,
            Err(e) if page > 1 => {
                debug!("hdtoday24: stopping at {url}: {e:#}");
                break;
            }
            Err(e) => return Err(e),
        };
        let items: Vec<(bool, String)> = CARD
            .captures_iter(&text)
            .map(|c| (&c["kind"] == "tv", c["id"].to_string()))
            .filter(|(tv, _)| match kind {
                Media::Movie => !tv,
                Media::Tv => *tv,
                Media::Infer => true,
            })
            .filter(|item| seen.insert(item.clone()))
            .collect();
        if items.is_empty() {
            break;
        }
        let found: Vec<Option<Title>> = futures::stream::iter(items)
            .map(|(tv, id)| async move {
                match tmdb_id(ctx, tv, &id).await {
                    Ok(t) => Some(Title::new(t, tv)),
                    Err(e) => {
                        debug!("hdtoday24 {id}: {e:#}");
                        None
                    }
                }
            })
            .buffered(6)
            .collect()
            .await;
        out.extend(found.into_iter().flatten());
        if out.len() >= ctx.limit || !template.contains("{page}") {
            break;
        }
    }
    Ok(out)
}

fn data_ids(html: &str) -> Vec<String> {
    DATA_ID
        .captures_iter(html)
        .map(|c| c["id"].to_string())
        .collect()
}

async fn first_id(ctx: &Ctx<'_>, path: &str) -> Result<String> {
    data_ids(&ctx.get(path).await?)
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("nothing listed at {path}"))
}

/// Walk the server list to an embed link and read the TMDB id from it.
async fn tmdb_id(ctx: &Ctx<'_>, tv: bool, id: &str) -> Result<u64> {
    let servers = if tv {
        let season = first_id(ctx, &format!("ajax/season/list/{id}")).await?;
        let episode = first_id(ctx, &format!("ajax/season/episodes/{season}")).await?;
        data_ids(&ctx.get(&format!("ajax/episode/servers/{episode}")).await?)
    } else {
        data_ids(&ctx.get(&format!("ajax/episode/list/{id}")).await?)
    };
    for server in servers.iter().take(4) {
        let Ok(text) = ctx.get(&format!("ajax/episode/sources/{server}")).await else {
            continue;
        };
        let link = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v["link"].as_str().map(str::to_string))
            .unwrap_or_default();
        if let Some(n) = tmdb_in_link(&link) {
            return Ok(n);
        }
    }
    Err(anyhow!("no embed link with a TMDB id"))
}

fn tmdb_in_link(link: &str) -> Option<u64> {
    let c = TMDB.captures(link)?;
    c.name("id").or_else(|| c.name("q"))?.as_str().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_cards_and_links() {
        let html = r#"<a href="https://hdtoday.zip/tv/eshref-tek-yKGkDTEzOnM2" title="x">
            <a href="https://hdtoday.zip/movie/the-avengers-QWGKC8yqKBB">"#;
        let ids: Vec<_> = CARD
            .captures_iter(html)
            .map(|c| (c["kind"].to_string(), c["id"].to_string()))
            .collect();
        assert_eq!(
            ids,
            [
                ("tv".to_string(), "yKGkDTEzOnM2".to_string()),
                ("movie".to_string(), "QWGKC8yqKBB".to_string())
            ]
        );
        assert_eq!(
            tmdb_in_link("https://vixsrc.to/tv/337372/1/1"),
            Some(337372)
        );
        assert_eq!(
            tmdb_in_link("https://vidsrcme.ru/embed/movie?tmdb=24428"),
            Some(24428)
        );
        assert_eq!(tmdb_in_link("https://example.com/"), None);
    }
}
