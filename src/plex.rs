//! Asks Plex to rescan the libraries that live inside the mount.

use std::path::Path;

use anyhow::{Context, Result, bail};
use serde_json::Value;
use tracing::{info, warn};

use crate::config::PlexConfig;

pub async fn scan(client: &reqwest::Client, cfg: &PlexConfig, mount: &Path) -> Result<()> {
    let Some(token) = cfg
        .token
        .clone()
        .or_else(|| std::env::var("PLEX_TOKEN").ok())
    else {
        bail!("no Plex token (set plex.token or PLEX_TOKEN)");
    };
    let base = cfg.url.trim_end_matches('/');
    let sections: Value = client
        .get(format!("{base}/library/sections"))
        .header("Accept", "application/json")
        .header("X-Plex-Token", &token)
        .send()
        .await
        .context("listing Plex libraries")?
        .error_for_status()?
        .json()
        .await?;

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
        for loc in dir["Location"].as_array().into_iter().flatten() {
            let Some(path) = loc["path"].as_str() else {
                continue;
            };
            if path != mount && !path.starts_with(&format!("{mount}/")) {
                continue;
            }
            client
                .get(format!("{base}/library/sections/{key}/refresh"))
                .query(&[("path", path)])
                .header("X-Plex-Token", &token)
                .send()
                .await?
                .error_for_status()
                .with_context(|| format!("scanning library {title:?}"))?;
            info!("asked Plex to scan {title:?} at {path}");
            scanned += 1;
        }
    }
    if scanned == 0 {
        warn!(
            "no Plex library has a folder inside {mount}; add one for Movies and one for TV Shows"
        );
    }
    Ok(())
}
