//! Shared HTTP client, page fetching and stream probing.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use reqwest::StatusCode;
use reqwest::header::{
    CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, RANGE,
};
use url::Url;

use crate::config::HttpConfig;

pub type Headers = BTreeMap<String, String>;

#[derive(Clone)]
pub struct Http {
    pub client: reqwest::Client,
}

/// What a probe learned about a stream URL.
#[derive(Debug, Clone)]
pub struct Probe {
    pub size: u64,
    pub content_type: Option<String>,
}

impl Http {
    pub fn new(cfg: &HttpConfig) -> Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent(&cfg.user_agent)
            .connect_timeout(Duration::from_secs(cfg.connect_timeout_secs))
            .read_timeout(Duration::from_secs(cfg.read_timeout_secs))
            .pool_max_idle_per_host(16)
            .build()?;
        Ok(Self { client })
    }

    pub fn header_map(headers: &Headers) -> Result<HeaderMap> {
        let mut map = HeaderMap::new();
        for (k, v) in headers {
            map.insert(
                HeaderName::from_bytes(k.as_bytes())
                    .with_context(|| format!("header name {k:?}"))?,
                HeaderValue::from_str(v).with_context(|| format!("header value for {k:?}"))?,
            );
        }
        Ok(map)
    }

    pub async fn get_text(&self, url: &Url, headers: &Headers) -> Result<String> {
        let resp = self
            .client
            .get(url.clone())
            .headers(Self::header_map(headers)?)
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            bail!("GET {url}: HTTP {status}");
        }
        Ok(resp.text().await?)
    }

    /// Find a stream's size and make sure the server honours Range requests:
    /// Plex seeks constantly, so a stream without ranges can't back a file.
    pub async fn probe(&self, url: &Url, headers: &Headers) -> Result<Probe> {
        let resp = self
            .client
            .get(url.clone())
            .headers(Self::header_map(headers)?)
            .header(RANGE, "bytes=0-0")
            .send()
            .await
            .with_context(|| format!("probing {url}"))?;
        let status = resp.status();
        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        if let Some(ct) = &content_type {
            let ct = ct.to_ascii_lowercase();
            if ct.contains("mpegurl") || ct.starts_with("text/html") {
                bail!(
                    "{url} is {ct}, not a video file (HLS playlists and web pages are not supported)"
                );
            }
        }
        match status {
            StatusCode::PARTIAL_CONTENT => {
                let range = resp
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| anyhow!("{url}: 206 without Content-Range"))?;
                let size = parse_content_range_total(range)
                    .ok_or_else(|| anyhow!("{url}: unusable Content-Range {range:?}"))?;
                Ok(Probe { size, content_type })
            }
            StatusCode::OK => {
                let len = resp
                    .headers()
                    .get(CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("?");
                bail!(
                    "{url}: server ignores Range requests (HTTP 200, length {len}); it can't be seeked"
                )
            }
            s => bail!("{url}: HTTP {s}"),
        }
    }
}

/// `bytes 0-0/12345` -> 12345
fn parse_content_range_total(v: &str) -> Option<u64> {
    let total = v.trim().strip_prefix("bytes")?.trim().split('/').nth(1)?;
    total.trim().parse().ok().filter(|&n| n > 0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn content_range() {
        assert_eq!(
            super::parse_content_range_total("bytes 0-0/12345"),
            Some(12345)
        );
        assert_eq!(super::parse_content_range_total("bytes 0-0/*"), None);
    }
}
