//! qBittorrent 4.1+ (Web API v2).

use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use reqwest::multipart::{Form, Part};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde_json::Value;

use super::torrent::info_hash;
use super::{Added, Client, Fetched, Status};

fn request(c: &Client, method: Method, path: &str) -> RequestBuilder {
    c.http
        .request(method, format!("{}/api/v2/{path}", c.base()))
        // Its CSRF check wants to see its own address.
        .header("Referer", c.base())
}

async fn send(req: RequestBuilder) -> Result<Response> {
    req.send()
        .await
        .map_err(|e| anyhow!("can't reach qBittorrent: {}", e.without_url()))
}

async fn login(c: &Client) -> Result<()> {
    let form = [("username", &c.cfg.username), ("password", &c.cfg.password)];
    let r = send(request(c, Method::POST, "auth/login").form(&form)).await?;
    match r.status() {
        StatusCode::FORBIDDEN => bail!("qBittorrent banned this address after too many failures"),
        StatusCode::UNAUTHORIZED => bail!("qBittorrent refused the username or password"),
        s if !s.is_success() => bail!("qBittorrent sign-in: HTTP {s}"),
        // Before 5.2 a refusal is a 200, too.
        _ if r.text().await?.trim() == "Fails." => {
            bail!("qBittorrent refused the username or password")
        }
        _ => Ok(()),
    }
}

/// Send a request, signing in first when asked to. (`build` because a
/// request can't be sent twice.)
async fn call(c: &Client, build: impl Fn() -> Result<RequestBuilder>) -> Result<Response> {
    let r = send(build()?).await?;
    if !matches!(r.status(), StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED) {
        return Ok(r);
    }
    login(c).await?;
    send(build()?).await
}

pub async fn test(c: &Client) -> Result<String> {
    // Always sign in, so a wrong password shows even where local addresses
    // may do without one.
    if !c.cfg.username.is_empty() {
        login(c).await?;
    }
    let r = call(c, || Ok(request(c, Method::GET, "app/version")))
        .await?
        .error_for_status()
        .map_err(reqwest::Error::without_url)?;
    Ok(format!("qBittorrent {}", r.text().await?.trim()))
}

pub async fn add(c: &Client, what: &Fetched) -> Result<Added> {
    let hash = info_hash(what)?;
    // Added before (by hand, or right before a crash): use that one.
    if status(c, &hash).await? != Status::Gone {
        return Ok(Added {
            id: hash,
            existed: true,
        });
    }
    let r = call(c, || {
        let mut form = Form::new();
        form = match what {
            Fetched::Magnet(m) => form.text("urls", m.clone()),
            Fetched::File(b) => form.part(
                "torrents",
                Part::stream(b.clone())
                    .file_name("release.torrent")
                    .mime_str("application/x-bittorrent")?,
            ),
        };
        if !c.cfg.category.is_empty() {
            form = form.text("category", c.cfg.category.clone());
        }
        Ok(request(c, Method::POST, "torrents/add").multipart(form))
    })
    .await?;
    let http = r.status();
    let text = r.text().await.unwrap_or_default();
    if !http.is_success() || text.trim() == "Fails." {
        bail!("qBittorrent didn't accept the torrent (HTTP {http})");
    }
    Ok(Added {
        id: hash,
        existed: false,
    })
}

pub async fn status(c: &Client, hash: &str) -> Result<Status> {
    let r = call(c, || {
        Ok(request(c, Method::GET, "torrents/info").query(&[("hashes", hash)]))
    })
    .await?
    .error_for_status()
    .map_err(|e| anyhow!("qBittorrent: {}", e.without_url()))?;
    let v: Value = r.json().await.context("qBittorrent's answer")?;
    Ok(v.get(0).map_or(Status::Gone, read))
}

fn read(t: &Value) -> Status {
    let state = t["state"].as_str().unwrap_or("");
    let progress = t["progress"].as_f64().unwrap_or(0.0);
    let done = |seeding| Status::Complete {
        path: PathBuf::from(t["content_path"].as_str().unwrap_or("")),
        seeding,
    };
    match state {
        "error" => Status::Stuck("qBittorrent reports an error (disk full, or no access?)".into()),
        "missingFiles" => Status::Stuck("qBittorrent misses its files (disk not mounted?)".into()),
        "uploading" | "stalledUP" | "forcedUP" | "queuedUP" => done(true),
        // `paused` until 4.6, `stopped` since 5.0.
        "pausedUP" | "stoppedUP" => done(false),
        "pausedDL" | "stoppedDL" | "queuedDL" | "checkingDL" | "checkingUP"
        | "checkingResumeData" | "allocating" | "moving" => Status::Active {
            progress,
            waiting: true,
        },
        _ => Status::Active {
            progress,
            waiting: false,
        },
    }
}

pub async fn remove(c: &Client, hash: &str) -> Result<()> {
    let form = [("hashes", hash), ("deleteFiles", "true")];
    call(c, || {
        Ok(request(c, Method::POST, "torrents/delete").form(&form))
    })
    .await?
    .error_for_status()
    .map_err(|e| anyhow!("qBittorrent: {}", e.without_url()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_states() {
        let t = |s: &str| read(&json!({ "state": s, "progress": 0.5, "content_path": "/d/x" }));
        let active = |waiting| Status::Active {
            progress: 0.5,
            waiting,
        };
        assert_eq!(t("metaDL"), active(false));
        assert_eq!(t("stalledDL"), active(false));
        assert_eq!(t("moving"), active(true));
        assert_eq!(t("checkingUP"), active(true));
        assert_eq!(t("queuedDL"), active(true));
        assert_eq!(t("stoppedDL"), active(true));
        let done = |seeding| Status::Complete {
            path: "/d/x".into(),
            seeding,
        };
        assert_eq!(t("stalledUP"), done(true));
        assert_eq!(t("stoppedUP"), done(false));
        assert_eq!(t("pausedUP"), done(false));
        assert!(matches!(t("missingFiles"), Status::Stuck(_)));
    }
}
