//! SABnzbd. It unpacks and repairs by itself, so a finished job is ready.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use reqwest::multipart::{Form, Part};
use serde_json::Value;

use super::{Added, Client, Fetched, Status};

fn url(c: &Client) -> String {
    if c.base().ends_with("/api") {
        c.base().to_owned()
    } else {
        format!("{}/api", c.base())
    }
}

fn check(v: Value) -> Result<Value> {
    if let Some(e) = v["error"].as_str() {
        bail!("SABnzbd: {e}");
    }
    Ok(v)
}

async fn call(c: &Client, params: &[(&str, &str)]) -> Result<Value> {
    let r = c
        .http
        .get(url(c))
        .query(&[("output", "json"), ("apikey", &c.cfg.api_key)])
        .query(params)
        .send()
        .await
        .map_err(|e| anyhow!("can't reach SABnzbd: {}", e.without_url()))?;
    let status = r.status();
    let text = r.text().await.context("SABnzbd's answer")?;
    if !status.is_success() {
        bail!("SABnzbd: HTTP {status} {}", text.trim());
    }
    check(serde_json::from_str(&text).map_err(|_| anyhow!("SABnzbd: {}", text.trim()))?)
}

pub async fn test(c: &Client) -> Result<String> {
    let v = call(c, &[("mode", "version")]).await?;
    // `version` needs no key; the queue does.
    call(c, &[("mode", "queue"), ("limit", "1")]).await?;
    Ok(format!("SABnzbd {}", v["version"].as_str().unwrap_or("?")))
}

pub async fn add(c: &Client, what: &Fetched, name: &str) -> Result<Added> {
    let Fetched::File(nzb) = what else {
        bail!("SABnzbd can't fetch torrents");
    };
    // An indexer's error page isn't an NZB.
    if !String::from_utf8_lossy(&nzb[..nzb.len().min(4096)]).contains("<nzb") {
        bail!("the indexer didn't send an NZB file");
    }
    let mut form = Form::new()
        .text("mode", "addfile")
        .text("output", "json")
        .text("apikey", c.cfg.api_key.clone())
        .text("nzbname", name.to_owned())
        .part(
            "name",
            Part::stream(nzb.clone())
                .file_name(format!("{name}.nzb"))
                .mime_str("application/x-nzb")?,
        );
    if !c.cfg.category.is_empty() {
        form = form.text("cat", c.cfg.category.clone());
    }
    let r = c
        .http
        .post(url(c))
        .multipart(form)
        .send()
        .await
        .map_err(|e| anyhow!("can't reach SABnzbd: {}", e.without_url()))?;
    let text = r.text().await.context("SABnzbd's answer")?;
    let v = check(serde_json::from_str(&text).map_err(|_| anyhow!("SABnzbd: {}", text.trim()))?)?;
    v["nzo_ids"][0]
        .as_str()
        .map(|id| Added {
            id: id.to_owned(),
            existed: false,
        })
        .ok_or_else(|| anyhow!("SABnzbd didn't accept the NZB"))
}

pub async fn status(c: &Client, id: &str) -> Result<Status> {
    let queue = call(c, &[("mode", "queue"), ("nzo_ids", id)]).await?;
    if let Some(s) = slot(&queue["queue"], id) {
        let percent = s["percentage"]
            .as_str()
            .and_then(|p| p.parse::<f64>().ok())
            .unwrap_or(0.0);
        return Ok(Status::Active {
            progress: percent / 100.0,
            // (The queue as a whole can be paused, too.)
            waiting: s["status"].as_str() != Some("Downloading")
                || queue["queue"]["paused"].as_bool() == Some(true),
        });
    }
    let history = call(c, &[("mode", "history"), ("nzo_ids", id)]).await?;
    Ok(slot(&history["history"], id).map_or(Status::Gone, read_history))
}

fn slot<'a>(v: &'a Value, id: &str) -> Option<&'a Value> {
    v["slots"]
        .as_array()?
        .iter()
        .find(|s| s["nzo_id"].as_str() == Some(id))
}

fn read_history(s: &Value) -> Status {
    match s["status"].as_str().unwrap_or("") {
        "Completed" => Status::Complete {
            path: PathBuf::from(s["storage"].as_str().unwrap_or("")),
            seeding: false,
        },
        "Failed" => Status::Failed(
            s["fail_message"]
                .as_str()
                .filter(|m| !m.is_empty())
                .unwrap_or("SABnzbd couldn't complete it")
                .into(),
        ),
        // Verifying, repairing, unpacking...
        _ => Status::Active {
            progress: 1.0,
            waiting: true,
        },
    }
}

/// The folder of a finished job (SABnzbd names the file in it if there is
/// just one). It can be set to put jobs straight into the category's folder;
/// that must never be deleted, so only what carries the job's name counts.
fn own_files(s: &Value) -> Option<PathBuf> {
    let path = Path::new(s["storage"].as_str()?);
    let job = s["name"].as_str().filter(|n| !n.is_empty())?;
    let own = |p: &&Path| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(job))
    };
    let folder = path.parent().filter(own);
    folder.or(Some(path).filter(own)).map(Path::to_owned)
}

pub async fn remove(c: &Client, id: &str) -> Result<()> {
    let history = call(c, &[("mode", "history"), ("nzo_ids", id)]).await?;
    let files = slot(&history["history"], id)
        .filter(|s| s["status"].as_str() == Some("Completed"))
        .and_then(own_files);
    for mode in ["queue", "history"] {
        call(
            c,
            &[
                ("mode", mode),
                ("name", "delete"),
                ("value", id),
                ("del_files", "1"),
                // Really delete, don't archive.
                ("archive", "0"),
            ],
        )
        .await?;
    }
    // `del_files` only covers failed jobs; the rest is up to whoever used it.
    if let Some(path) = files.map(|p| c.local(p)) {
        let gone = match tokio::fs::symlink_metadata(&path).await {
            Ok(m) if m.is_dir() => tokio::fs::remove_dir_all(&path).await,
            Ok(_) => tokio::fs::remove_file(&path).await,
            Err(e) => Err(e),
        };
        match gone {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("deleting {}", path.display()));
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_history() {
        let h = |s: Value| read_history(&s);
        assert_eq!(
            h(json!({ "status": "Completed", "storage": "/d/x" })),
            Status::Complete {
                path: "/d/x".into(),
                seeding: false
            }
        );
        assert_eq!(
            h(json!({ "status": "Failed", "fail_message": "no articles" })),
            Status::Failed("no articles".into())
        );
        assert_eq!(
            h(json!({ "status": "Extracting" })),
            Status::Active {
                progress: 1.0,
                waiting: true
            }
        );
        let q = json!({ "slots": [{ "nzo_id": "a" }, { "nzo_id": "b", "n": 1 }] });
        assert_eq!(slot(&q, "b").unwrap()["n"], 1);
        assert!(slot(&q, "c").is_none());
    }

    #[test]
    fn only_deletes_what_is_the_jobs() {
        let f = |storage: &str| own_files(&json!({ "name": "A.Film-X", "storage": storage }));
        assert_eq!(f("/done/tv/A.Film-X"), Some("/done/tv/A.Film-X".into()));
        assert_eq!(f("/done/tv/A.Film-X.1"), Some("/done/tv/A.Film-X.1".into()));
        assert_eq!(
            f("/done/tv/A.Film-X.mkv"),
            Some("/done/tv/A.Film-X.mkv".into())
        );
        assert_eq!(
            f("/done/tv/A.Film-X/a.mkv"),
            Some("/done/tv/A.Film-X".into())
        );
        assert_eq!(
            f("/done/tv/A.Film-X/A.Film-X.mkv"),
            Some("/done/tv/A.Film-X".into())
        );
        assert_eq!(f("/done/tv"), None);
        assert_eq!(f("/"), None);
        assert_eq!(f(""), None);
        assert_eq!(
            own_files(&json!({ "name": "", "storage": "/done/x" })),
            None
        );
    }
}
