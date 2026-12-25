//! Settings, tests of the services they name, and the server's own state.

use axum::Json;
use axum::extract::{Path, State};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::{Api, AppState, Body, Me, ok};
use crate::manager::auth::{self, Permission};
use crate::manager::clients::Client;
use crate::manager::db::Kind;
use crate::manager::error::{bad, conflict, not_found, upstream};
use crate::manager::library::free_space;
use crate::manager::notify::{self, Message};
use crate::manager::settings::{Settings, Webhook};
use crate::manager::{Claimed, adopt, lang};
use crate::resolve::Provider;

pub async fn settings(State(m): AppState, Me(u): Me) -> Api {
    u.need(Permission::Admin)?;
    let events: Vec<Value> = notify::EVENTS
        .iter()
        .map(|(id, text)| json!({ "id": id, "text": text }))
        .collect();
    let languages: Vec<Value> = lang::all()
        .map(|(code, name)| json!({ "code": code, "name": name }))
        .collect();
    Ok(Json(json!({
        "settings": m.settings().masked(),
        "defaults": Settings::default().masked(),
        "events": events,
        "languages": languages,
        "providers": Provider::ALL,
    })))
}

pub async fn save_settings(
    State(m): AppState,
    Me(u): Me,
    Path(section): Path<String>,
    Body(new): Body<Value>,
) -> Api {
    u.need(Permission::Admin)?;
    // Two people saving different sections must not undo each other.
    let _one = m.saving.lock().await;
    let s = m
        .settings()
        .with_section(&section, new)
        .map_err(|e| bad(format!("{e:#}")))?;
    if section == "requests" {
        for id in &s.requests.approval_chain {
            auth::role(&m.db, *id)?;
        }
    }
    let chain = m.settings().requests.approval_chain.clone();
    let new_chain = s.requests.approval_chain != chain;
    m.save_settings(s)?;
    if new_chain {
        // How far a request got in the old chain says nothing about this one.
        m.db.exec("UPDATE requests SET step = 0 WHERE status = 'pending'", [])?;
    }
    m.db.event(
        "settings",
        u.row_id(),
        None,
        &format!("{} changed the {section} settings", u.username),
    );
    Ok(Json(m.settings().masked()[&section].clone()))
}

/// Try out settings that aren't saved yet.
pub async fn test(
    State(m): AppState,
    Me(u): Me,
    Path(what): Path<String>,
    Body(entry): Body<Value>,
) -> Api {
    u.need(Permission::Admin)?;
    fn read<T: DeserializeOwned>(v: Value) -> anyhow::Result<T> {
        serde_json::from_value(v).map_err(|e| bad(e.to_string()))
    }
    let s = m.settings();
    let entry = |section: &str| s.unmask_entry(section, entry.clone());
    let answer = match what.as_str() {
        "indexers" => m.indexers.test(&read(entry(&what)?)?).await,
        "clients" => Client::new(read(entry(&what)?)?)?.test().await,
        "notifications" => {
            let hook: Webhook = read(entry(&what)?)?;
            let hello = Message {
                event: "test",
                title: "plexstream".into(),
                text: "Notifications work.".into(),
            };
            notify::deliver(&m.client, &hook, &hello)
                .await
                .map(|()| "sent".into())
        }
        "metadata" => {
            let cfg = read(entry(&what)?)?;
            m.meta.clear();
            // The Matrix.
            m.meta
                .details(&cfg, Kind::Movie, 603)
                .await
                .map(|d| format!("found {}", d.card.name))
        }
        "plex" => m.test_plex(&read(entry(&what)?)?).await,
        p => match p.strip_prefix("subtitles-") {
            Some(p) => {
                let cfg = read(entry("subtitles")?)?;
                m.subtitles.test(&cfg, p).await
            }
            None => return Err(not_found("test").into()),
        },
    };
    let text = answer.map_err(upstream)?;
    Ok(Json(json!({ "ok": true, "message": text })))
}

pub async fn system(State(m): AppState, Me(u): Me) -> Api {
    u.need(Permission::Admin)?;
    let disk = |p: &std::path::Path| json!({ "path": p, "free": free_space(p).ok() });
    let s = m.settings();
    let count = |sql: &str| m.db.count(sql, []);
    Ok(Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "api_key": *m.api_key.read().unwrap(),
        "library": disk(m.library.root()),
        "work": disk(&m.work_dir),
        "mount": m.mount_path,
        "encoder": m.transcoder.encoder(&s.transcode).await,
        "codec": s.transcode.codec,
        "movies": count("SELECT COUNT(*) FROM titles WHERE kind = 'movie'")?,
        "shows": count("SELECT COUNT(*) FROM titles WHERE kind = 'tv'")?,
        "size": count("SELECT COALESCE(SUM(json_extract(local_media, '$.size')), 0) FROM items")?,
        "plex": m.plex().map(|p| p.url),
    })))
}

/// Replace the API key, after it got into the wrong hands.
pub async fn new_api_key(State(m): AppState, Me(u): Me) -> Api {
    u.need(Permission::Admin)?;
    let key = auth::random_hex(24);
    m.db.set_setting("api_key", &key)?;
    *m.api_key.write().unwrap() = key;
    Ok(ok())
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
pub struct Adopt {
    /// Also convert them to the format of new titles.
    convert: bool,
}

/// Take in the files that are in the library folder already.
pub async fn adopt(State(m): AppState, Me(u): Me, Body(a): Body<Adopt>) -> Api {
    u.need(Permission::Admin)?;
    if Claimed::new(&m.busy.adopt, 0).is_none() {
        return Err(conflict("already looking through the library folder").into());
    }
    let m2 = m.clone();
    tokio::spawn(async move {
        adopt::run(&m2, a.convert).await;
    });
    Ok(ok())
}
