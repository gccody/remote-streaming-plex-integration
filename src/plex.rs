//! Asks Plex to rescan the libraries that live inside the mount.

use std::path::Path;

use anyhow::{Context, Result, bail};
use reqwest::StatusCode;
use serde_json::Value;
use tracing::{info, warn};

use crate::config::PlexConfig;

/// Returns how many libraries are being scanned.
pub async fn scan(client: &reqwest::Client, cfg: &PlexConfig, mount: &Path) -> Result<usize> {
    // Without a token, Plex must list our network under "allowedNetworks".
    let token = cfg
        .token
        .clone()
        .or_else(|| std::env::var("PLEX_TOKEN").ok())
        .filter(|t| !t.trim().is_empty());
    let get = |url: String| {
        let req = client.get(url);
        match &token {
            Some(t) => req.header("X-Plex-Token", t),
            None => req,
        }
    };
    let base = cfg.url.trim_end_matches('/');
    let resp = get(format!("{base}/library/sections"))
        .header("Accept", "application/json")
        .send()
        .await
        .context("listing Plex libraries")?;
    if resp.status() == StatusCode::UNAUTHORIZED {
        bail!(
            "Plex refused the request: set plex.token / PLEX_TOKEN, or add this host to Plex's \"List of IP addresses and networks that are allowed without auth\""
        );
    }
    let sections: Value = resp.error_for_status()?.json().await?;

    let mount = mount.to_string_lossy();
    let mut scanned = 0;
    let dirs = sections["MediaContainer"]["Directory"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for dir in &dirs {
        let Some(key) = dir["key"].as_str() else {
            continue;
        };
        let title = dir["title"].as_str().unwrap_or(key);
        let inside = dir["Location"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|loc| loc["path"].as_str())
            .any(|path| path == mount || path.starts_with(&format!("{mount}/")));
        if !inside {
            continue;
        }
        // A whole-library scan, not one limited with ?path=: Plex ignores a
        // path-limited scan of a folder it has never seen (a library created
        // while the mount was down), and still skips unchanged folders.
        get(format!("{base}/library/sections/{key}/refresh"))
            .send()
            .await?
            .error_for_status()
            .with_context(|| format!("scanning library {title:?}"))?;
        info!("asked Plex to scan {title:?}");
        scanned += 1;
    }
    if scanned == 0 {
        warn!(
            "no Plex library has a folder inside {mount}; add one for Movies and one for TV Shows"
        );
    }
    Ok(scanned)
}
