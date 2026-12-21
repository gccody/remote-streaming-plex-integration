//! mapple.fun's catalog: its TMDB proxy (`/api/tmdb/<TMDB v3 path>`), which
//! wants an `x-api-key` minted with `POST /api/tmdb-key` in a session that
//! visited a page first. Keys are short-lived, so a 401/403 mints a new one.
//! Streams come from the [`Provider::Mapple`](crate::resolve::Provider)
//! resolver.

use anyhow::{Context, Result, anyhow, bail};
use reqwest::StatusCode;
use tokio::sync::Mutex;

use super::Ctx;
use crate::resolve::{MAPPLE, mapple_post, mapple_visit};

pub struct Catalog<'a> {
    ctx: &'a Ctx<'a>,
    client: reqwest::Client,
    key: Mutex<String>,
}

impl<'a> Catalog<'a> {
    pub async fn new(ctx: &'a Ctx<'a>) -> Result<Self> {
        let client = ctx.http.session()?;
        mapple_visit(&client, &format!("{MAPPLE}/")).await?;
        let key = mint(&client).await?;
        Ok(Self {
            ctx,
            client,
            key: Mutex::new(key),
        })
    }

    pub async fn get(&self, path: &str) -> Result<String> {
        let url = self.ctx.url(path)?;
        for attempt in 0..2 {
            let key = self.key.lock().await.clone();
            let resp = self
                .client
                .get(url.clone())
                .header("x-api-key", key)
                .header("Referer", format!("{MAPPLE}/"))
                .header("Accept", "application/json")
                .send()
                .await
                .with_context(|| format!("GET {url}"))?;
            let status = resp.status();
            if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) && attempt == 0 {
                *self.key.lock().await = mint(&self.client).await?;
                continue;
            }
            if !status.is_success() {
                bail!("GET {url}: HTTP {status}");
            }
            return Ok(resp.text().await?);
        }
        bail!("GET {url}: key rejected")
    }
}

async fn mint(client: &reqwest::Client) -> Result<String> {
    let v = mapple_post(
        client,
        &format!("{MAPPLE}/"),
        "/api/tmdb-key",
        &serde_json::json!({}),
    )
    .await?;
    v["key"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("mapple: no TMDB key in {v}"))
}
