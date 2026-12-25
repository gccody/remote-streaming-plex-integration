//! Finding titles, requesting them, and looking after the library.

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use rusqlite::params;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

use super::{Api, AppState, Body, Me, ok};
use crate::manager::auth::{Permission, User};
use crate::manager::db::{Item, Kind, Local, PLAYABLE, RequestRow, RequestStatus, Storage, Title};
use crate::manager::error::{ApiError, bad, conflict, forbidden, not_found, upstream};
use crate::manager::meta::{self, Listing};
use crate::manager::requests::{Asked, NewRequest};
use crate::manager::{Manager, today};

// ------------------------------------------------------------------ discover

#[derive(Deserialize)]
pub struct PageQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    page: u32,
}

pub async fn discover(
    State(m): AppState,
    _: Me,
    Path(list): Path<Listing>,
    Query(p): Query<PageQuery>,
) -> Api {
    let cfg = &m.settings().metadata;
    let page = m.meta.list(cfg, list, p.page).await.map_err(upstream)?;
    with_states(&m, page)
}

pub async fn search(State(m): AppState, _: Me, Query(p): Query<PageQuery>) -> Api {
    let q = p.q.trim();
    if q.is_empty() {
        return Err(bad("search for what?").into());
    }
    let cfg = &m.settings().metadata;
    let page = m.meta.search(cfg, q, p.page).await.map_err(upstream)?;
    with_states(&m, page)
}

/// Add to each card what we have of it.
fn with_states(m: &Manager, page: meta::Page) -> Api {
    let ids: Vec<u64> = page.results.iter().map(|c| c.tmdb).collect();
    let states = states(m, &ids)?;
    let mut v = json!(page);
    for (card, out) in page
        .results
        .iter()
        .zip(v["results"].as_array_mut().into_iter().flatten())
    {
        out["state"] = json!(states.get(&(card.kind, card.tmdb)));
    }
    Ok(Json(v))
}

/// `available`, `partial`, `coming` (approved) or `requested`, by title.
fn states(m: &Manager, ids: &[u64]) -> anyhow::Result<HashMap<(Kind, u64), &'static str>> {
    // Numbers only, so this is safe to put in the query.
    let ids: Vec<String> = ids.iter().map(u64::to_string).collect();
    let ids = ids.join(",");
    let mut out = HashMap::new();
    for key in m.db.list(
        &format!("SELECT kind, tmdb FROM requests WHERE status = 'pending' AND tmdb IN ({ids})"),
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )? {
        out.insert(key, "requested");
    }
    for (key, playable, total) in m.db.list(
        &format!(
            "SELECT t.kind, t.tmdb,
               SUM({PLAYABLE}) AS playable,
               COUNT(*) AS total
             FROM titles t JOIN items i ON i.title_id = t.id
             WHERE t.tmdb IN ({ids}) AND (i.date IS NULL OR i.date <= ? OR t.kind = 'movie')
             GROUP BY t.id"
        ),
        [today()],
        |r| {
            Ok((
                (r.get(0)?, r.get(1)?),
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        },
    )? {
        let state = match playable {
            0 => "coming",
            n if n < total => "partial",
            _ => "available",
        };
        out.insert(key, state);
    }
    Ok(out)
}

/// What the database knows, in the shape of the metadata.
fn stored_details(m: &Manager, t: &Title) -> anyhow::Result<Value> {
    let mut v = json!(t);
    let mut seasons: Vec<(u32, u32)> = Vec::new();
    for i in m.db.title_items(t.id)?.iter().filter(|i| i.season > 0) {
        match seasons.last_mut() {
            Some((n, count)) if *n == i.season => *count += 1,
            _ => seasons.push((i.season, 1)),
        }
    }
    v["rating"] = json!(0);
    v["genres"] = json!([]);
    v["seasons"] = seasons
        .iter()
        .map(|(n, count)| json!({ "number": n, "name": format!("Season {n}"), "episodes": count }))
        .collect();
    Ok(v)
}

/// All about a title, in the library or not.
pub async fn media(State(m): AppState, Me(u): Me, Path((kind, tmdb)): Path<(Kind, u64)>) -> Api {
    let cfg = &m.settings().metadata;
    let mut v = match m.meta.details(cfg, kind, tmdb).await {
        Ok(d) => json!(d),
        // What is in the library can be managed while the metadata is away.
        Err(e) => match m.db.title_by_tmdb(kind, tmdb)? {
            Some(t) => stored_details(&m, &t)?,
            None => return Err(upstream(e).into()),
        },
    };
    v["state"] = json!(states(&m, &[tmdb])?.get(&(kind, tmdb)));
    v["library_id"] = Value::Null;
    if let Some(t) = m.db.title_by_tmdb(kind, tmdb)? {
        v["library_id"] = json!(t.id);
        v["all_seasons"] = json!(t.all_seasons);
        v["storage"] = json!(t.storage);
        let items = m.db.title_items(t.id)?;
        for s in v["seasons"].as_array_mut().into_iter().flatten() {
            let n = s["number"].as_u64().unwrap_or(0);
            let of: Vec<&Item> = items.iter().filter(|i| u64::from(i.season) == n).collect();
            s["have"] = json!(of.iter().filter(|i| i.playable()).count());
            s["listed"] = json!(!of.is_empty());
            s["local"] = json!(!of.is_empty() && of.iter().all(|i| i.storage == Storage::Local));
        }
    }
    let pending = m.db.list(
        "SELECT * FROM requests WHERE kind = ? AND tmdb = ? AND status = 'pending'",
        params![kind, tmdb],
        RequestRow::read,
    )?;
    v["pending"] = json!(
        pending
            .iter()
            .map(|r| json!({ "id": r.id, "seasons": r.seasons, "mine": r.user_id == u.id }))
            .collect::<Vec<_>>()
    );
    Ok(Json(v))
}

pub async fn season(
    State(m): AppState,
    _: Me,
    Path((kind, tmdb, n)): Path<(Kind, u64, u32)>,
) -> Api {
    if kind != Kind::Tv {
        return Err(not_found("season").into());
    }
    let cfg = &m.settings().metadata;
    let list = m.meta.season(cfg, tmdb, n).await.map_err(upstream)?;
    Ok(Json(json!(list)))
}

// ------------------------------------------------------------------ requests

#[derive(Deserialize)]
pub struct RequestQuery {
    status: Option<RequestStatus>,
}

/// Everyone's requests for those who decide on them, else one's own.
pub async fn requests(State(m): AppState, Me(u): Me, Query(q): Query<RequestQuery>) -> Api {
    let decides = m.decides(&u);
    let rows = m.db.list(
        "SELECT * FROM requests WHERE (?1 IS NULL OR status = ?1) AND (?2 OR user_id = ?3)
         ORDER BY status = 'pending' DESC, id DESC LIMIT 500",
        params![q.status, decides, u.id],
        RequestRow::read,
    )?;
    let names: HashMap<i64, String> =
        m.db.list("SELECT id, username FROM users", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .into_iter()
        .collect();
    let ids: Vec<u64> = rows.iter().map(|r| r.tmdb).collect();
    let states = states(&m, &ids)?;
    let steps = m.chain_names()?;
    let mut out = Vec::new();
    for r in &rows {
        let mut v = json!(r);
        v["user"] = json!(names.get(&r.user_id));
        v["mine"] = json!(r.user_id == u.id);
        v["may_decide"] = json!(m.may_decide(&u, r));
        v["approvals"] = json!(m.approvals(r.id)?);
        v["state"] = json!(states.get(&(r.kind, r.tmdb)));
        if r.status == RequestStatus::Pending {
            v["waiting_for"] = json!(steps.get(r.step as usize));
        }
        out.push(v);
    }
    Ok(Json(json!({ "requests": out, "steps": m.steps() })))
}

pub async fn create_request(State(m): AppState, Me(u): Me, Body(new): Body<NewRequest>) -> Api {
    Ok(Json(json!(m.create_request(&u, new).await?)))
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Decision {
    note: Option<String>,
    storage: Option<Storage>,
}

pub async fn decide(
    State(m): AppState,
    Me(u): Me,
    Path((id, decision)): Path<(i64, String)>,
    Body(d): Body<Decision>,
) -> Api {
    let approve = match decision.as_str() {
        "approve" => true,
        "deny" => false,
        _ => return Err(not_found("decision").into()),
    };
    let r = m
        .decide(&u, id, approve, d.note.as_deref(), d.storage)
        .await?;
    Ok(Json(json!(r)))
}

pub async fn delete_request(State(m): AppState, Me(u): Me, Path(id): Path<i64>) -> Api {
    m.delete_request(&u, id)?;
    Ok(ok())
}

// ------------------------------------------------------------------- library

pub async fn library(State(m): AppState, _: Me) -> Api {
    let list = m.db.list(
        &format!(
            "SELECT t.*,
           COUNT(i.id) AS items,
           COALESCE(SUM(i.date IS NULL OR i.date <= ?1 OR t.kind = 'movie'), 0) AS out,
           COALESCE(SUM({PLAYABLE}), 0) AS playable,
           COALESCE(SUM(i.local_media IS NOT NULL), 0) AS saved,
           COALESCE(SUM(i.local IN ('downloading', 'downloaded', 'processing')), 0) AS working,
           COALESCE(SUM(i.local = 'failed'), 0) AS failed,
           COALESCE(SUM(json_extract(i.local_media, '$.size')), 0) AS size
         FROM titles t LEFT JOIN items i ON i.title_id = t.id
         GROUP BY t.id ORDER BY t.name COLLATE NOCASE"
        ),
        [today()],
        |r| {
            Ok(json!({
                "id": r.get::<_, i64>("id")?,
                "kind": r.get::<_, Kind>("kind")?,
                "tmdb": r.get::<_, u64>("tmdb")?,
                "name": r.get::<_, String>("name")?,
                "year": r.get::<_, Option<u16>>("year")?,
                "poster": r.get::<_, Option<String>>("poster")?,
                "storage": r.get::<_, Storage>("storage")?,
                "added": r.get::<_, u64>("added")?,
                "items": r.get::<_, u32>("items")?,
                "out": r.get::<_, u32>("out")?,
                "playable": r.get::<_, u32>("playable")?,
                "saved": r.get::<_, u32>("saved")?,
                "working": r.get::<_, u32>("working")?,
                "failed": r.get::<_, u32>("failed")?,
                "size": r.get::<_, u64>("size")?,
            }))
        },
    )?;
    Ok(Json(json!(list)))
}

fn find(m: &Manager, id: i64) -> anyhow::Result<Title> {
    m.db.title(id)?.ok_or_else(|| not_found("title"))
}

/// The part of a title for which `u` may choose where it is kept: what they
/// asked for themselves, or all of it.
fn may_choose(m: &Manager, u: &User, t: &Title) -> anyhow::Result<Asked> {
    if u.can(Permission::ManageLibrary) {
        return Ok(Asked::Everything);
    }
    if u.can(Permission::ChooseStorage) {
        return m.requested_by(u, t.kind, t.tmdb);
    }
    Ok(Asked::Seasons(Default::default()))
}

pub async fn title(State(m): AppState, Me(u): Me, Path(id): Path<i64>) -> Api {
    let t = find(&m, id)?;
    let manages = u.can(Permission::ManageLibrary);
    let mut v = json!(t);
    let choice = may_choose(&m, &u, &t)?;
    let rows = m.db.title_items(id)?;
    let mut items = json!(rows);
    for (v, i) in items.as_array_mut().into_iter().flatten().zip(&rows) {
        v["playable"] = json!(i.playable());
        v["may_choose_storage"] = json!(choice.covers(i.season));
    }
    if !manages {
        // File names and errors are the managers' business.
        for i in items.as_array_mut().into_iter().flatten() {
            for k in ["library_path", "local_error", "online_error"] {
                i[k] = Value::Null;
            }
            for s in i["subs"].as_array_mut().into_iter().flatten() {
                s["path"] = Value::Null;
            }
        }
    }
    v["items"] = items;
    v["may_choose_storage"] = json!(!choice.nothing());
    v["may_manage"] = json!(manages);
    if manages {
        v["downloads"] =
            json!(m.db.downloads("WHERE title_id = ? ORDER BY id DESC LIMIT 20", [id])?);
        v["blocklist"] = json!(m.db.list(
            "SELECT release, reason, at FROM blocklist WHERE title_id = ? ORDER BY id DESC",
            [id],
            |r| {
                Ok(json!({
                    "release": r.get::<_, String>(0)?,
                    "reason": r.get::<_, String>(1)?,
                    "at": r.get::<_, u64>(2)?,
                }))
            },
        )?);
        let s = m.settings();
        let names: Vec<&str> = s.profiles.0.iter().map(|p| p.name.as_str()).collect();
        v["profiles"] = json!(names);
    }
    Ok(Json(v))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TitlePatch {
    monitored: Option<bool>,
    all_seasons: Option<bool>,
    /// Empty = the default one.
    profile: Option<String>,
}

pub async fn update_title(
    State(m): AppState,
    Me(u): Me,
    Path(id): Path<i64>,
    Body(p): Body<TitlePatch>,
) -> Api {
    u.need(Permission::ManageLibrary)?;
    let t = find(&m, id)?;
    if let Some(name) = &p.profile {
        let s = m.settings();
        if !name.is_empty() && !s.profiles.0.iter().any(|x| x.name == *name) {
            return Err(bad(format!("there is no quality profile {name:?}")).into());
        }
        let name = (!name.is_empty()).then_some(name);
        m.db.exec(
            "UPDATE titles SET profile = ? WHERE id = ?",
            params![name, id],
        )?;
    }
    if let Some(v) = p.monitored {
        m.db.exec(
            "UPDATE titles SET monitored = ? WHERE id = ?",
            params![v, id],
        )?;
    }
    if let Some(v) = p.all_seasons {
        m.db.exec(
            "UPDATE titles SET all_seasons = ? WHERE id = ?",
            params![v, id],
        )?;
        if v && !t.all_seasons {
            m.refresh_title(&find(&m, id)?).await?;
        }
    }
    Ok(ok())
}

pub async fn delete_title(State(m): AppState, Me(u): Me, Path(id): Path<i64>) -> Api {
    u.need(Permission::ManageLibrary)?;
    let t = m.delete_title(id).await?;
    m.db.event(
        "deleted",
        u.row_id(),
        None,
        &format!("{}: deleted by {}", t.label(), u.username),
    );
    Ok(ok())
}

/// Which items of a title: some, some seasons, or all of them.
#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Selection {
    items: Option<Vec<i64>>,
    seasons: Option<Vec<u32>>,
}

impl Selection {
    fn is_all(&self) -> bool {
        self.items.is_none() && self.seasons.is_none()
    }

    fn of(&self, m: &Manager, title: i64) -> anyhow::Result<Vec<Item>> {
        let mut items = m.db.title_items(title)?;
        items.retain(|i| {
            self.items.as_ref().is_none_or(|l| l.contains(&i.id))
                && self.seasons.as_ref().is_none_or(|l| l.contains(&i.season))
        });
        if items.is_empty() {
            return Err(not_found("item"));
        }
        Ok(items)
    }
}

#[derive(Deserialize)]
pub struct StorageChoice {
    storage: Storage,
    #[serde(flatten)]
    which: Selection,
}

pub async fn set_storage(
    State(m): AppState,
    Me(u): Me,
    Path(id): Path<i64>,
    Body(c): Body<StorageChoice>,
) -> Api {
    let t = find(&m, id)?;
    let choice = may_choose(&m, &u, &t)?;
    if choice.nothing() {
        return Err(forbidden("you can't choose where this title is kept").into());
    }
    let mut items = c.which.of(&m, id)?;
    if c.which.is_all() {
        items.retain(|i| choice.covers(i.season));
    } else if !items.iter().all(|i| choice.covers(i.season)) {
        return Err(forbidden("you can only choose for the seasons you requested").into());
    }
    if c.which.is_all() && choice == Asked::Everything {
        m.db.exec(
            "UPDATE titles SET storage = ? WHERE id = ?",
            params![c.storage, id],
        )?;
    }
    m.set_storage(&items, c.storage).await?;
    let text = match c.storage {
        Storage::Local => "to be kept on the server",
        Storage::Online => "to be online only",
    };
    m.db.event(
        "storage",
        u.row_id(),
        Some(id),
        &format!(
            "{}: {text} ({} files, {})",
            t.label(),
            items.len(),
            u.username
        ),
    );
    Ok(ok())
}

pub async fn retry(
    State(m): AppState,
    Me(u): Me,
    Path(id): Path<i64>,
    Body(s): Body<Selection>,
) -> Api {
    u.need(Permission::ManageLibrary)?;
    m.retry(&s.of(&m, id)?)?;
    Ok(ok())
}

pub async fn refresh(State(m): AppState, Me(u): Me, Path(id): Path<i64>) -> Api {
    u.need(Permission::ManageLibrary)?;
    m.refresh_title(&find(&m, id)?).await?;
    Ok(ok())
}

pub async fn convert(
    State(m): AppState,
    Me(u): Me,
    Path(id): Path<i64>,
    Body(s): Body<Selection>,
) -> Api {
    u.need(Permission::ManageLibrary)?;
    let n = m.convert_again(&s.of(&m, id)?)?;
    if n == 0 {
        return Err(conflict("no saved file here that isn't being worked on already").into());
    }
    Ok(Json(json!({ "queued": n })))
}

#[derive(Deserialize)]
pub struct ReleaseQuery {
    item: Option<i64>,
    season: Option<u32>,
}

/// Search the indexers by hand.
pub async fn releases(
    State(m): AppState,
    Me(u): Me,
    Path(id): Path<i64>,
    Query(q): Query<ReleaseQuery>,
) -> Api {
    u.need(Permission::ManageLibrary)?;
    let t = find(&m, id)?;
    let items: Vec<Item> =
        m.db.title_items(id)?
            .into_iter()
            .filter(|i| q.item.is_none_or(|n| n == i.id) && q.season.is_none_or(|n| n == i.season))
            .collect();
    let season = match (t.kind, &items[..]) {
        (_, []) => return Err(not_found("item").into()),
        (Kind::Movie, _) => None,
        (Kind::Tv, [i]) if q.item.is_some() => Some((i.season, Some(i.episode))),
        (Kind::Tv, _) => match q.season {
            Some(n) => Some((n, None)),
            None => return Err(bad("pick a season or an episode").into()),
        },
    };
    if !m.can_search() {
        return Err(bad(
            "set up an indexer, and a download client for its kind of releases, first",
        )
        .into());
    }
    let (judged, errors) = m.search_releases(&t, season, &items).await?;
    let search = crate::manager::auth::random_hex(12);
    let mut list = json!(judged);
    for (n, r) in list.as_array_mut().into_iter().flatten().enumerate() {
        // The link can hold the indexer's API key.
        if let Some(r) = r.as_object_mut() {
            r.remove("link");
            r.insert("n".into(), json!(n));
        }
    }
    m.searches.insert(search.clone(), Arc::new(judged)).await;
    Ok(Json(
        json!({ "search": search, "releases": list, "errors": errors }),
    ))
}

#[derive(Deserialize)]
pub struct Pick {
    search: String,
    n: usize,
}

pub async fn grab(State(m): AppState, Me(u): Me, Path(id): Path<i64>, Body(p): Body<Pick>) -> Api {
    u.need(Permission::ManageLibrary)?;
    let t = find(&m, id)?;
    let found = m.searches.get(&p.search).await;
    let Some(j) = found.as_ref().and_then(|l| l.get(p.n)) else {
        return Err(bad("that search expired; search again").into());
    };
    if j.covers.is_empty() {
        return Err(bad("that release holds nothing of this title").into());
    }
    let d = m.grab_by_hand(&t, j).await.map_err(upstream)?;
    Ok(Json(json!({ "download": d })))
}

pub async fn subtitles(
    State(m): AppState,
    Me(u): Me,
    Path(id): Path<i64>,
    Body(s): Body<Selection>,
) -> Api {
    u.need(Permission::ManageLibrary)?;
    if m.settings().subtitles.languages.is_empty() {
        return Err(bad("no subtitle languages are set").into());
    }
    let items = s.of(&m, id)?;
    let mut found = 0;
    for i in items.iter().filter(|i| i.library_path.is_some()).take(50) {
        found += m.fetch_subtitles(i).await.map_err(upstream)?;
    }
    Ok(Json(json!({ "found": found })))
}

pub async fn clear_blocklist(State(m): AppState, Me(u): Me, Path(id): Path<i64>) -> Api {
    u.need(Permission::ManageLibrary)?;
    m.db.exec("DELETE FROM blocklist WHERE title_id = ?", [id])?;
    Ok(ok())
}

// ------------------------------------------------------------------ activity

/// What is going on: downloads, conversions, and what waits for something.
pub async fn queue(State(m): AppState, Me(u): Me) -> Api {
    u.need(Permission::ManageLibrary)?;
    let titles: HashMap<i64, Title> =
        m.db.titles("", [])?
            .into_iter()
            .map(|t| (t.id, t))
            .collect();
    let named = |mut v: Value, title: i64| {
        if let Some(t) = titles.get(&title) {
            v["title"] = json!({ "tmdb": t.tmdb, "label": t.label(), "kind": t.kind });
        }
        v
    };
    let items = |filter: &str| -> Result<Vec<Value>, ApiError> {
        Ok(m.db
            .items(filter, [])?
            .into_iter()
            .map(|i| named(json!(i), i.title_id))
            .collect())
    };
    let downloads: Vec<Value> =
        m.db.downloads(
            "WHERE state IN ('active', 'importing', 'seeding') ORDER BY id",
            [],
        )?
        .into_iter()
        .map(|d| named(json!(d), d.title_id))
        .collect();
    Ok(Json(json!({
        "downloads": downloads,
        "converting": items("WHERE local = 'processing' ORDER BY id")?,
        "queued": items("WHERE local = 'downloaded' ORDER BY download_id, id LIMIT 200")?,
        "waiting": items(
            "WHERE local IN ('wanted', 'failed') AND local_error IS NOT NULL
             ORDER BY local = 'failed' DESC, title_id, season, episode LIMIT 200",
        )?,
        "no_stream": items(
            "WHERE online = 'pending' AND online_error IS NOT NULL
             ORDER BY title_id, season, episode LIMIT 200",
        )?,
    })))
}

#[derive(Deserialize)]
pub struct CancelQuery {
    #[serde(default)]
    block: bool,
}

pub async fn cancel_download(
    State(m): AppState,
    Me(u): Me,
    Path(id): Path<i64>,
    Query(q): Query<CancelQuery>,
) -> Api {
    u.need(Permission::ManageLibrary)?;
    m.cancel_download(id, q.block).await?;
    Ok(ok())
}

#[derive(Deserialize)]
pub struct EventQuery {
    /// Only events older than this id.
    before: Option<i64>,
    title: Option<i64>,
}

pub async fn history(State(m): AppState, Me(u): Me, Query(q): Query<EventQuery>) -> Api {
    u.need(Permission::ManageLibrary)?;
    let list = m.db.list(
        "SELECT * FROM events WHERE (?1 IS NULL OR id < ?1) AND (?2 IS NULL OR title_id = ?2)
         ORDER BY id DESC LIMIT 100",
        params![q.before, q.title],
        |r| {
            Ok(json!({
                "id": r.get::<_, i64>("id")?,
                "at": r.get::<_, u64>("at")?,
                "kind": r.get::<_, String>("kind")?,
                "title_id": r.get::<_, Option<i64>>("title_id")?,
                "message": r.get::<_, String>("message")?,
            }))
        },
    )?;
    Ok(Json(json!(list)))
}

#[derive(Deserialize)]
pub struct Range {
    from: String,
    to: String,
}

/// What comes out between two dates (`YYYY-MM-DD`).
pub async fn calendar(State(m): AppState, _: Me, Query(r): Query<Range>) -> Api {
    let list = m.db.list(
        &format!("SELECT i.season, i.episode, i.name AS episode_name, i.date, t.id, t.tmdb, t.kind, t.name, t.poster,
           {PLAYABLE} AS playable
         FROM items i JOIN titles t ON t.id = i.title_id
         WHERE i.date BETWEEN ? AND ? ORDER BY i.date, t.name, i.season, i.episode LIMIT 1000"),
        params![r.from, r.to],
        |r| {
            Ok(json!({
                "title_id": r.get::<_, i64>("id")?,
                "tmdb": r.get::<_, u64>("tmdb")?,
                "kind": r.get::<_, Kind>("kind")?,
                "name": r.get::<_, String>("name")?,
                "poster": r.get::<_, Option<String>>("poster")?,
                "season": r.get::<_, u32>("season")?,
                "episode": r.get::<_, u32>("episode")?,
                "episode_name": r.get::<_, String>("episode_name")?,
                "date": r.get::<_, String>("date")?,
                "playable": r.get::<_, bool>("playable")?,
            }))
        },
    )?;
    Ok(Json(json!(list)))
}

impl Manager {
    /// Whether this person ever decides on requests.
    pub(super) fn decides(&self, u: &User) -> bool {
        u.can(Permission::ApproveRequests)
            || self.settings().requests.approval_chain.contains(&u.role.id)
    }

    /// Queue saved files for another conversion, say with new settings.
    /// Until one is done the old file stays.
    pub(super) fn convert_again(&self, items: &[Item]) -> anyhow::Result<usize> {
        let mut n = 0;
        for i in items {
            if i.local == Local::Done && i.has_file() {
                // With the other episodes in the same file.
                n += self.db.exec(
                    "UPDATE items SET local = 'downloaded', source_path = library_path,
                       download_id = NULL, local_next = 0, local_tries = 0, local_error = NULL
                     WHERE title_id = ? AND library_path = ? AND local = 'done'
                       AND storage = 'local'",
                    params![i.title_id, i.library_path],
                )?;
            }
        }
        self.wake.process.notify_one();
        Ok(n)
    }
}
