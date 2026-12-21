//! fmoviess / soap2dayhd / 123moviesfree / yesmovies: one network with shared
//! site ids and its own player hosts (netoda.tech, ployan.live, ployan.me).
//!
//! Catalog: the listing pages give `{slug}-{id}` items; `/searching?q=`
//! gives each one's title, year, type and episode count. TV seasons are
//! separate items (`show-season-2-1234`).
//!
//! Streams: `GET {player}/get/{hex salt}-{hex iv}-{hex ct}` where ct is
//! AES-256-GCM of `"{id}+{episode}+{server}+{unix time}"` under
//! PBKDF2-SHA256("player", salt, 1000). Server 1 answers `mode: "direct"`
//! with a token for `{player}/hls/{token}/master.m3u8` (1080p MPEG-TS whose
//! segment URLs don't expire). Server 2 reveals the TMDB id, which is used
//! with the shared providers when server 1 has nothing.

use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{Context, Result, anyhow, bail};
use futures::StreamExt;
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tracing::debug;
use url::Url;

use super::Ctx;
use crate::http::{Headers, Http};
use crate::naming::Media;
use crate::resolve::{self, Candidate, DEFAULT_PROVIDERS, Resolve};
use crate::sources::Discovered;

/// Listing paths per site (`{page}` = 1, 2, ...), movies then series.
fn listings(home: &str) -> (&'static str, &'static str) {
    if home.contains("yesmovies") {
        ("movie/filter/movies/{page}/", "movie/filter/series/{page}/")
    } else if home.contains("soap2day") {
        ("movies/{page}/", "series/{page}/")
    } else {
        ("movies/{page}/", "tv-series/{page}/")
    }
}

struct Entry {
    slug: String,
    id: u64,
    title: String,
    year: Option<u16>,
    tv: bool,
    episodes: u32,
}

pub async fn list(ctx: &Ctx<'_>, _player: &str) -> Result<Vec<Discovered>> {
    let (movies, series) = listings(ctx.preset.home);
    let item =
        Regex::new(r#"href="?[^ >"]*/(?:film|movie|season)/([a-z0-9-]+?-(\d+))(?:/|\.html)"#)?;
    let season_re = Regex::new(r"(?i)^(.*?)\s*-\s*season\s*(\d+)$")?;

    // Slugs in listing order, movies and series alternating.
    let mut lists = Vec::new();
    for (path, wanted) in [(movies, ctx.movies), (series, ctx.shows)] {
        if !wanted {
            continue;
        }
        let mut slugs = Vec::new();
        let mut seen = HashSet::new();
        for page in 1..=50u32 {
            // Page 1 is the bare listing path.
            let url = if page == 1 {
                path.replace("{page}/", "")
            } else {
                path.replace("{page}", &page.to_string())
            };
            let html = match ctx.get(&url).await {
                Ok(h) => h,
                Err(e) if page > 1 => {
                    debug!("{}: {e:#}", ctx.preset.id);
                    break;
                }
                Err(e) => return Err(e),
            };
            let before = slugs.len();
            for c in item.captures_iter(&html) {
                if seen.insert(c[1].to_string()) {
                    slugs.push(c[1].to_string());
                }
            }
            if slugs.len() == before || slugs.len() >= ctx.limit {
                break;
            }
        }
        lists.push(slugs);
    }
    let mut slugs = Vec::new();
    let longest = lists.iter().map(Vec::len).max().unwrap_or(0);
    for i in 0..longest {
        slugs.extend(lists.iter().filter_map(|l| l.get(i).cloned()));
    }
    if slugs.is_empty() {
        bail!("no items on the listing pages");
    }

    // Metadata for each slug from the search API.
    let entries = futures::stream::iter(slugs)
        .map(|slug| async move { lookup(ctx, &slug).await.map_err(|e| (slug, e)) })
        .buffered(6)
        .collect::<Vec<_>>()
        .await;

    let mut out = Vec::new();
    for e in entries {
        let e = match e {
            Ok(e) => e,
            Err((slug, e)) => {
                debug!("{}: {slug}: {e:#}", ctx.preset.id);
                continue;
            }
        };
        let page = ctx.url(&format!("#item/{}", e.slug))?;
        if !e.tv {
            out.push(Discovered::resolved(
                Media::movie(&e.title, e.year),
                page,
                site_resolve(ctx, e.id, 1),
            ));
        } else {
            let (show, season) = season_re
                .captures(&e.title)
                .map(|c| (c[1].to_string(), c[2].parse().unwrap_or(1)))
                .unwrap_or((e.title.clone(), 1));
            for ep in 1..=e.episodes.max(1) {
                let mut id = page.clone();
                id.set_fragment(Some(&format!("item/{}/{ep}", e.slug)));
                out.push(Discovered::resolved(
                    Media::episode(&show, season, ep),
                    id,
                    site_resolve(ctx, e.id, ep),
                ));
            }
        }
        if out.len() >= ctx.limit {
            break;
        }
    }
    Ok(out)
}

fn site_resolve(ctx: &Ctx<'_>, id: u64, ep: u32) -> Resolve {
    Resolve::Site {
        preset: ctx.preset.id.to_string(),
        key: format!("{id}+{ep}"),
    }
}

async fn lookup(ctx: &Ctx<'_>, slug: &str) -> Result<Entry> {
    let (words, id) = slug.rsplit_once('-').ok_or_else(|| anyhow!("bad slug"))?;
    let id: u64 = id.parse()?;
    let mut url = ctx.url("searching")?;
    url.query_pairs_mut()
        .append_pair("q", &words.replace('-', " "))
        .append_pair("limit", "50")
        .append_pair("offset", "0");
    let v: Value = serde_json::from_str(&ctx.http.get_text(&url, ctx.headers).await?)?;
    let hit = v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|d| d["s"].as_str() == Some(slug))
        .ok_or_else(|| anyhow!("not found by search"))?;
    Ok(Entry {
        slug: slug.to_string(),
        id,
        title: hit["t"].as_str().unwrap_or(words).to_string(),
        year: hit["y"].as_u64().and_then(|y| u16::try_from(y).ok()),
        tv: hit["d"].as_str() == Some("s"),
        episodes: hit["e"]
            .as_u64()
            .and_then(|e| u32::try_from(e).ok())
            .unwrap_or(1),
    })
}

/// `key` = `{id}+{episode}`.
pub async fn resolve(http: &Http, player: &str, key: &str) -> Result<Vec<Candidate>> {
    let player = Url::parse(player)?;
    match get(http, &player, key, 1).await {
        Ok((mode, info)) if mode == "direct" => {
            let url = player.join(&format!("hls/{info}/master.m3u8"))?;
            return Ok(vec![Candidate::new(url, "server 1")]);
        }
        Ok((mode, _)) => debug!("ployan {key}: server 1 is {mode}"),
        Err(e) => debug!("ployan {key}: server 1: {e:#}"),
    }
    // Server 2 names the TMDB title: use the shared providers.
    let (_, info) = get(http, &player, key, 2).await?;
    let plain = String::from_utf8(decrypt(&info)?)?;
    let (tmdb, ep) = parse_embed(&plain).ok_or_else(|| anyhow!("unexpected embed {plain:?}"))?;
    debug!("ployan {key}: trying TMDB {tmdb} {ep:?} with the shared providers");
    Ok(resolve::tmdb_candidates(http, tmdb, ep, DEFAULT_PROVIDERS).await)
}

/// `movie/{tmdb}-{ts}` or `tv/{tmdb}/{s}-{e}-{ts}`.
fn parse_embed(s: &str) -> Option<(u64, Option<(u32, u32)>)> {
    if let Some(rest) = s.strip_prefix("movie/") {
        return Some((rest.split('-').next()?.parse().ok()?, None));
    }
    let rest = s.strip_prefix("tv/")?;
    let (id, rest) = rest.split_once('/')?;
    let mut it = rest.split('-');
    let season = it.next()?.parse().ok()?;
    let episode = it.next()?.parse().ok()?;
    Some((id.parse().ok()?, Some((season, episode))))
}

/// Ask the player host for `key` on `server`: returns (mode, info).
async fn get(http: &Http, player: &Url, key: &str, server: u32) -> Result<(String, String)> {
    let (id, ep) = key
        .split_once('+')
        .ok_or_else(|| anyhow!("bad key {key:?}"))?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let token = encrypt(&format!("{id}+{ep}+{server}+{now}"))?;
    let url = player.join(&format!("get/{token}"))?;
    let v: Value = serde_json::from_str(&http.get_text(&url, &Headers::new()).await?)
        .context("player answer")?;
    let mode = v["mode"].as_str().unwrap_or("").to_string();
    let info = v["info"]
        .as_str()
        .filter(|i| !i.is_empty())
        .ok_or_else(|| anyhow!("no stream ({v})"))?
        .to_string();
    Ok((mode, info))
}

fn key_for(salt: &[u8]) -> [u8; 32] {
    let mut key = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(b"player", salt, 1000, &mut key);
    key
}

/// Fresh random-looking bytes (they only need to be unique).
fn nonce_bytes(n: usize) -> Vec<u8> {
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut out = Vec::new();
    let mut counter = 0u32;
    while out.len() < n {
        let mut h = Sha256::new();
        h.update(seed.to_le_bytes());
        h.update(counter.to_le_bytes());
        h.update(std::process::id().to_le_bytes());
        out.extend_from_slice(&h.finalize());
        counter += 1;
    }
    out.truncate(n);
    out
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn encrypt(plain: &str) -> Result<String> {
    let salt = nonce_bytes(8);
    let iv = nonce_bytes(20)[8..].to_vec();
    let cipher = Aes256Gcm::new_from_slice(&key_for(&salt)).map_err(|e| anyhow!("{e}"))?;
    let ct = cipher
        .encrypt(Nonce::from_slice(&iv), plain.as_bytes())
        .map_err(|_| anyhow!("encryption failed"))?;
    Ok(format!("{}-{}-{}", hex(&salt), hex(&iv), hex(&ct)))
}

fn decrypt(token: &str) -> Result<Vec<u8>> {
    let mut parts = token.split('-');
    let (Some(salt), Some(iv), Some(ct)) = (parts.next(), parts.next(), parts.next()) else {
        bail!("bad token");
    };
    let (salt, iv, ct) = (
        resolve::hex_decode(salt)?,
        resolve::hex_decode(iv)?,
        resolve::hex_decode(ct)?,
    );
    let cipher = Aes256Gcm::new_from_slice(&key_for(&salt)).map_err(|e| anyhow!("{e}"))?;
    cipher
        .decrypt(Nonce::from_slice(&iv), ct.as_slice())
        .map_err(|_| anyhow!("decryption failed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_round_trip() {
        let t = encrypt("10325+1+1+1797800000").unwrap();
        assert_eq!(t.split('-').count(), 3);
        assert_eq!(decrypt(&t).unwrap(), b"10325+1+1+1797800000");
    }

    #[test]
    fn parses_embed_info() {
        assert_eq!(parse_embed("movie/44414-1797800000"), Some((44414, None)));
        assert_eq!(
            parse_embed("tv/256711/2-1-1797800000"),
            Some((256711, Some((2, 1))))
        );
        assert_eq!(parse_embed("https://vidara.to/e/x-1"), None);
    }
}
