//! Gestdown, an open proxy to Addic7ed: TV shows only, no account.

use anyhow::{Context, Result, bail};
use reqwest::StatusCode;
use serde_json::Value;

use super::{Candidate, Wanted, send};
use crate::manager::db::Kind;
use crate::manager::settings::Gestdown;

pub const NAME: &str = "gestdown";

fn base(cfg: &Gestdown) -> &str {
    cfg.url.trim_end_matches('/')
}

/// GET JSON; None when there is nothing (404), or not yet (423: it is
/// fetching the show and will have it later).
async fn get(client: &reqwest::Client, url: String) -> Result<Option<Value>> {
    let r = client
        .get(url)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    match r.status() {
        StatusCode::NOT_FOUND | StatusCode::LOCKED => Ok(None),
        s if !s.is_success() => bail!("HTTP {s}"),
        _ => Ok(Some(r.json().await?)),
    }
}

pub async fn test(client: &reqwest::Client, cfg: &Gestdown) -> Result<String> {
    get(client, format!("{}/shows/external/tvdb/81189", base(cfg)))
        .await?
        .context("unexpected answer")?;
    Ok("reachable".into())
}

pub async fn search(
    client: &reqwest::Client,
    cfg: &Gestdown,
    w: &Wanted<'_>,
) -> Result<Vec<Candidate>> {
    let (Kind::Tv, Some(tvdb)) = (w.title.kind, w.title.tvdb) else {
        return Ok(Vec::new());
    };
    let Some(shows) = get(client, format!("{}/shows/external/tvdb/{tvdb}", base(cfg))).await?
    else {
        return Ok(Vec::new());
    };
    let Some(id) = shows["shows"][0]["id"].as_str() else {
        return Ok(Vec::new());
    };
    let url = format!(
        "{}/subtitles/get/{id}/{}/{}/{}",
        base(cfg),
        w.item.season,
        w.item.episode,
        w.lang
    );
    Ok(get(client, url)
        .await?
        .map(|v| read(&v, w))
        .unwrap_or_default())
}

fn read(v: &Value, w: &Wanted<'_>) -> Vec<Candidate> {
    v["matchingSubtitles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["completed"].as_bool() != Some(false))
        .filter_map(|s| {
            let hi = s["hearingImpaired"].as_bool() == Some(true);
            Some(Candidate {
                score: w.score(
                    s["version"].as_str().unwrap_or(""),
                    hi,
                    s["downloadCount"].as_u64().unwrap_or(0),
                ),
                hearing_impaired: hi,
                id: s["downloadUri"].as_str()?.to_owned(),
            })
        })
        .collect()
}

pub async fn fetch(client: &reqwest::Client, cfg: &Gestdown, path: &str) -> Result<Vec<u8>> {
    let r = send(client.get(format!("{}{path}", base(cfg)))).await?;
    Ok(r.bytes().await?.to_vec())
}
