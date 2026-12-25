//! OpenSubtitles.com (REST API v1). Needs a free API key and account.

use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::{Candidate, Wanted, send};
use crate::manager::db::Kind;
use crate::manager::settings::OpenSubtitles;

pub const NAME: &str = "opensubtitles";

/// The signed-in session, kept until it is refused.
#[derive(Default)]
pub struct Session(Mutex<Option<SignedIn>>);

#[derive(Clone)]
struct SignedIn {
    /// Whose it is.
    account: String,
    token: String,
    /// Where to send requests from now on.
    base: String,
}

fn check(cfg: &OpenSubtitles) -> Result<()> {
    if cfg.api_key.is_empty() || cfg.username.is_empty() || cfg.password.is_empty() {
        bail!("needs an API key, a username and a password");
    }
    Ok(())
}

async fn sign_in(client: &reqwest::Client, s: &Session, cfg: &OpenSubtitles) -> Result<SignedIn> {
    check(cfg)?;
    let account = format!("{}|{}|{}", cfg.url, cfg.api_key, cfg.username);
    if let Some(have) = s.0.lock().unwrap().clone()
        && have.account == account
    {
        return Ok(have);
    }
    let base = cfg.url.trim_end_matches('/').to_owned();
    let v: Value = send(
        client
            .post(format!("{base}/login"))
            .header("Api-Key", &cfg.api_key)
            .header("Accept", "application/json")
            .json(&json!({ "username": cfg.username, "password": cfg.password })),
    )
    .await
    .context("signing in")?
    .json()
    .await?;
    let token = v["token"].as_str().context("no token")?.to_owned();
    // `base_url` is a bare host (VIP accounts get their own).
    let base = match v["base_url"].as_str().filter(|h| !h.is_empty()) {
        Some(host) if cfg.url.starts_with("https://api.opensubtitles.com") => {
            format!("https://{host}/api/v1")
        }
        _ => base,
    };
    let new = SignedIn {
        account,
        token,
        base,
    };
    *s.0.lock().unwrap() = Some(new.clone());
    Ok(new)
}

pub async fn test(client: &reqwest::Client, s: &Session, cfg: &OpenSubtitles) -> Result<String> {
    *s.0.lock().unwrap() = None;
    sign_in(client, s, cfg).await?;
    Ok("signed in".into())
}

pub async fn search(
    client: &reqwest::Client,
    s: &Session,
    cfg: &OpenSubtitles,
    w: &Wanted<'_>,
) -> Result<Vec<Candidate>> {
    let me = sign_in(client, s, cfg).await?;
    // In alphabetical order, or it redirects.
    let mut q: Vec<(&str, String)> = vec![("ai_translated", "exclude".into())];
    if w.title.kind == Kind::Tv {
        q.push(("episode_number", w.item.episode.to_string()));
    }
    q.push(("languages", w.lang.into()));
    if let Some(h) = w.hash {
        q.push(("moviehash", h.into()));
    }
    match w.title.kind {
        Kind::Tv => {
            q.push(("parent_tmdb_id", w.title.tmdb.to_string()));
            q.push(("season_number", w.item.season.to_string()));
        }
        Kind::Movie => q.push(("tmdb_id", w.title.tmdb.to_string())),
    }
    let v: Value = send(
        client
            .get(format!("{}/subtitles", me.base))
            .query(&q)
            .header("Api-Key", &cfg.api_key)
            .header("Accept", "application/json"),
    )
    .await?
    .json()
    .await?;
    Ok(read(&v, w))
}

fn read(v: &Value, w: &Wanted<'_>) -> Vec<Candidate> {
    v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| {
            let a = &d["attributes"];
            let yes = |k: &str| a[k].as_bool() == Some(true);
            if yes("ai_translated") || yes("machine_translated") || yes("foreign_parts_only") {
                return None;
            }
            // Films split over several files don't fit one video.
            let files = a["files"].as_array().filter(|f| f.len() == 1)?;
            let hi = yes("hearing_impaired");
            let mut score = w.score(
                a["release"].as_str().unwrap_or(""),
                hi,
                a["download_count"].as_u64().unwrap_or(0),
            );
            if yes("moviehash_match") {
                score += 1000;
            }
            Some(Candidate {
                score,
                hearing_impaired: hi,
                id: files[0]["file_id"].as_u64()?.to_string(),
            })
        })
        .collect()
}

pub async fn fetch(
    client: &reqwest::Client,
    s: &Session,
    cfg: &OpenSubtitles,
    id: &str,
) -> Result<Vec<u8>> {
    let file_id: u64 = id.parse()?;
    for attempt in 0..2 {
        let me = sign_in(client, s, cfg).await?;
        let r = send(
            client
                .post(format!("{}/download", me.base))
                .header("Api-Key", &cfg.api_key)
                .header("Accept", "application/json")
                .bearer_auth(&me.token)
                .json(&json!({ "file_id": file_id, "sub_format": "srt" })),
        )
        .await;
        let r = match r {
            // The token expired: once more with a new one.
            Err(e) if attempt == 0 && e.to_string().contains("HTTP 401") => {
                *s.0.lock().unwrap() = None;
                continue;
            }
            r => r?,
        };
        let v: Value = r.json().await?;
        let link = v["link"].as_str().context("no download link")?;
        return Ok(send(client.get(link)).await?.bytes().await?.to_vec());
    }
    bail!("couldn't sign in again")
}

#[cfg(test)]
mod tests {
    use super::super::tests::with_wanted;
    use super::*;

    #[test]
    fn ranks_and_filters() {
        let sub = |id: u64, extra: Value| {
            let mut a =
                json!({ "release": "X", "files": [{ "file_id": id }], "download_count": 5 });
            a.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            json!({ "attributes": a })
        };
        let v = json!({ "data": [
            sub(1, json!({})),
            sub(2, json!({ "moviehash_match": true })),
            sub(3, json!({ "ai_translated": true })),
            sub(4, json!({ "foreign_parts_only": true })),
            sub(5, json!({ "files": [{ "file_id": 5 }, { "file_id": 6 }] })),
        ]});
        with_wanted(Kind::Movie, None, |w| {
            let mut c = read(&v, w);
            c.sort_by_key(|c| -c.score);
            assert_eq!(
                c.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
                ["2", "1"]
            );
        });
    }
}
