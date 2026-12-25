//! Transmission (its classic RPC protocol, which 4.x still speaks).

use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use reqwest::StatusCode;
use serde_json::{Value, json};

use super::torrent::info_hash;
use super::{Added, Client, Fetched, Status};

const SESSION: &str = "X-Transmission-Session-Id";

async fn rpc(c: &Client, method: &str, arguments: Value) -> Result<Value> {
    let url = if c.base().ends_with("/rpc") {
        c.base().to_owned()
    } else {
        format!("{}/transmission/rpc", c.base())
    };
    let body = json!({ "method": method, "arguments": arguments });
    let mut session = String::new();
    for _ in 0..2 {
        let mut req = c.http.post(&url).json(&body).header(SESSION, &session);
        if !c.cfg.username.is_empty() {
            req = req.basic_auth(&c.cfg.username, Some(&c.cfg.password));
        }
        let r = req
            .send()
            .await
            .map_err(|e| anyhow!("can't reach Transmission: {}", e.without_url()))?;
        match r.status() {
            // It hands out a session id and wants the request again with it.
            StatusCode::CONFLICT => {
                session = r
                    .headers()
                    .get(SESSION)
                    .and_then(|v| v.to_str().ok())
                    .context("Transmission sent no session id")?
                    .to_owned();
            }
            StatusCode::UNAUTHORIZED => bail!("Transmission refused the username or password"),
            s if !s.is_success() => bail!("Transmission: HTTP {s}"),
            _ => {
                let v: Value = r.json().await.context("Transmission's answer")?;
                return match v["result"].as_str() {
                    Some("success") => Ok(v["arguments"].clone()),
                    e => bail!("Transmission: {}", e.unwrap_or("unexpected answer")),
                };
            }
        }
    }
    bail!("Transmission keeps refusing the session id")
}

pub async fn test(c: &Client) -> Result<String> {
    let v = rpc(c, "session-get", json!({ "fields": ["version"] })).await?;
    Ok(format!(
        "Transmission {}",
        v["version"].as_str().unwrap_or("?")
    ))
}

pub async fn add(c: &Client, what: &Fetched) -> Result<Added> {
    let hash = info_hash(what)?;
    let mut args = match what {
        Fetched::Magnet(m) => json!({ "filename": m }),
        Fetched::File(b) => {
            json!({ "metainfo": base64::engine::general_purpose::STANDARD.encode(b) })
        }
    };
    if !c.cfg.category.is_empty() {
        args["labels"] = json!([c.cfg.category]);
    }
    let v = rpc(c, "torrent-add", args).await?;
    let id = |k: &str| v[k]["hashString"].as_str().map(str::to_ascii_lowercase);
    let duplicate = id("torrent-duplicate");
    Ok(Added {
        existed: duplicate.is_some(),
        id: duplicate.or_else(|| id("torrent-added")).unwrap_or(hash),
    })
}

pub async fn status(c: &Client, hash: &str) -> Result<Status> {
    let fields = [
        "hashString",
        "name",
        "status",
        "percentDone",
        "error",
        "errorString",
        "downloadDir",
    ];
    let v = rpc(c, "torrent-get", json!({ "ids": [hash], "fields": fields })).await?;
    Ok(v["torrents"].get(0).map_or(Status::Gone, read))
}

fn read(t: &Value) -> Status {
    let progress = t["percentDone"].as_f64().unwrap_or(0.0);
    // 1 and 2 are tracker trouble, which passes; 3 is a local error.
    if t["error"].as_u64() == Some(3) {
        return Status::Stuck(format!(
            "Transmission: {}",
            t["errorString"].as_str().unwrap_or("local error")
        ));
    }
    // 0 stopped, 1-2 checking, 3-4 downloading, 5-6 seeding.
    let status = t["status"].as_u64().unwrap_or(0);
    if progress >= 1.0 && matches!(status, 0 | 5 | 6) {
        return Status::Complete {
            path: PathBuf::from(t["downloadDir"].as_str().unwrap_or(""))
                .join(t["name"].as_str().unwrap_or("")),
            seeding: status != 0,
        };
    }
    Status::Active {
        progress,
        waiting: status < 4,
    }
}

pub async fn remove(c: &Client, hash: &str) -> Result<()> {
    rpc(
        c,
        "torrent-remove",
        json!({ "ids": [hash], "delete-local-data": true }),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_states() {
        let t = |status: u64, done: f64, error: u64| {
            read(
                &json!({ "status": status, "percentDone": done, "error": error,
                "errorString": "No data found", "downloadDir": "/d", "name": "x" }),
            )
        };
        let active = |progress, waiting| Status::Active { progress, waiting };
        assert_eq!(t(4, 0.5, 1), active(0.5, false));
        assert_eq!(t(2, 1.0, 0), active(1.0, true));
        assert_eq!(t(0, 0.5, 0), active(0.5, true));
        let done = |seeding| Status::Complete {
            path: "/d/x".into(),
            seeding,
        };
        assert_eq!(t(6, 1.0, 0), done(true));
        assert_eq!(t(0, 1.0, 0), done(false));
        assert!(matches!(t(0, 1.0, 3), Status::Stuck(e) if e.contains("No data found")));
    }
}
