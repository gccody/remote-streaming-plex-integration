//! The SABnzbd API, as far as Sonarr and Radarr use it.
//!
//! `addfile` (or `addurl`) starts a grab; `queue` shows grabs still looking
//! for their stream; `history` shows finished ones, with the job folder
//! holding the link as their `storage`; `delete` on either forgets them.

use std::collections::HashMap;
use std::sync::Arc;

use axum::response::Response;
use bytes::Bytes;
use serde_json::{Value, json};
use tracing::warn;
use url::Url;

use super::newznab::release_of;
use super::{Arr, Job, Status, Want, respond};
use crate::catalog::unix_now;

type Params = HashMap<String, String>;

/// Reported to the *arrs, which want a recent SABnzbd.
const VERSION: &str = "4.3.3";
/// Categories offered besides the ones jobs already use: the defaults of
/// Sonarr (`tv`) and Radarr (`movies`) and the usual alternatives.
const CATEGORIES: &[&str] = &["*", "tv", "movies", "sonarr", "radarr"];

pub async fn handle(
    arr: &Arc<Arr>,
    p: &Params,
    upload: Option<(Option<String>, Bytes)>,
) -> Response {
    let mode = p.get("mode").map_or("", String::as_str);
    if mode == "version" {
        return ok(json!({ "version": VERSION }));
    }
    if !arr.key_ok(p) {
        return ok(json!({ "status": false, "error": "API Key Incorrect" }));
    }
    let name = p.get("name").map_or("", String::as_str);
    let value = p.get("value").map_or("", String::as_str);
    let del_files = p.get("del_files").is_some_and(|v| v == "1");
    match mode {
        "auth" => ok(json!({ "auth": "apikey" })),
        "get_config" => ok(json!({ "config": config(arr) })),
        "get_cats" => ok(json!({ "categories": categories(arr) })),
        "fullstatus" | "status" => ok(json!({
            "status": {
                "completedir": arr.cfg.complete_dir,
                "paused": false,
                "version": VERSION,
            }
        })),
        "queue" if name == "delete" => delete(arr, value, del_files),
        "history" if name == "delete" => delete(arr, value, del_files),
        "queue" => ok(json!({ "queue": queue(arr, p) })),
        "history" => ok(json!({ "history": history(arr, p) })),
        "addfile" => {
            let Some((file, data)) = upload else {
                return ok(json!({ "status": false, "error": "no file" }));
            };
            let title = p
                .get("nzbname")
                .filter(|n| !n.is_empty())
                .cloned()
                .or_else(|| file.map(|f| f.trim_end_matches(".nzb").to_string()));
            add(arr, &String::from_utf8_lossy(&data), title, p)
        }
        "addurl" => {
            // A link to our own NZB names the release in its query.
            let release = Url::parse(name).ok().and_then(|u| {
                let q: HashMap<String, String> = u.query_pairs().into_owned().collect();
                let (want, tvdb) = Want::parse_id(q.get("id")?)?;
                Some((want, tvdb, q.get("title").cloned()))
            });
            match release {
                Some((want, tvdb, title)) => {
                    let title = p.get("nzbname").cloned().or(title);
                    added(arr, want, tvdb, title, p)
                }
                None => ok(json!({ "status": false, "error": "not a plexstream release" })),
            }
        }
        // Accepted and ignored: nothing to pause or re-sort.
        "pause"
        | "resume"
        | "change_cat"
        | "change_script"
        | "change_complete_action"
        | "set_config"
        | "restart"
        | "speedlimit" => ok(json!({ "status": true })),
        _ => ok(json!({ "status": false, "error": format!("not supported: {mode}") })),
    }
}

fn add(arr: &Arc<Arr>, nzb: &str, title: Option<String>, p: &Params) -> Response {
    match release_of(nzb) {
        Ok((want, tvdb)) => {
            let title = title.or_else(|| {
                let m = regex::Regex::new(r#"<meta type="name">([^<]+)</meta>"#).ok()?;
                Some(m.captures(nzb)?[1].to_string())
            });
            added(arr, want, tvdb, title, p)
        }
        Err(e) => {
            warn!("addfile: {e:#}");
            ok(json!({ "status": false, "error": format!("{e:#}") }))
        }
    }
}

fn added(
    arr: &Arc<Arr>,
    want: Want,
    tvdb: Option<u64>,
    title: Option<String>,
    p: &Params,
) -> Response {
    let title = title.unwrap_or_else(|| want.id(tvdb));
    let cat = p.get("cat").map_or("*", String::as_str);
    let id = arr.add(want, tvdb, &title, cat);
    ok(json!({ "status": true, "nzo_ids": [id] }))
}

fn delete(arr: &Arc<Arr>, ids: &str, del_files: bool) -> Response {
    let mut any = false;
    for id in ids.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        any |= arr.remove(id, del_files);
    }
    ok(json!({ "status": any, "nzo_ids": ids.split(',').collect::<Vec<_>>() }))
}

/// Jobs of the requested category (`cat`), oldest first.
fn jobs(arr: &Arr, p: &Params, done: bool) -> Vec<Job> {
    let cat = p.get("category").or_else(|| p.get("cat"));
    let mut v: Vec<Job> = arr
        .jobs
        .lock()
        .unwrap()
        .values()
        .filter(|j| !j.hidden)
        .filter(|j| matches!(j.status, Status::Completed | Status::Failed) == done)
        .filter(|j| cat.is_none_or(|c| c == "*" || c.is_empty() || *c == j.category))
        .cloned()
        .collect();
    v.sort_by_key(|j| j.added);
    v
}

fn queue(arr: &Arr, p: &Params) -> Value {
    let slots: Vec<Value> = jobs(arr, p, false)
        .iter()
        .enumerate()
        .map(|(i, j)| {
            json!({
                "index": i,
                "nzo_id": j.id,
                "filename": j.title,
                "cat": j.category,
                "status": if j.status == Status::Queued { "Queued" } else { "Downloading" },
                "priority": "Normal",
                // Unknown until the stream is probed; nothing is transferred.
                "mb": "1.00",
                "mbleft": "1.00",
                "percentage": "0",
                "timeleft": "0:00:30",
            })
        })
        .collect();
    json!({
        "paused": false,
        "my_home": arr.cfg.complete_dir,
        "noofslots": slots.len(),
        "noofslots_total": slots.len(),
        "slots": slots,
    })
}

fn history(arr: &Arr, p: &Params) -> Value {
    let now = unix_now();
    let slots: Vec<Value> = jobs(arr, p, true)
        .iter()
        .rev()
        .map(|j| {
            let failed = j.status == Status::Failed;
            json!({
                "nzo_id": j.id,
                "name": j.title,
                "nzb_name": format!("{}.nzb", j.title),
                "category": j.category,
                "status": if failed { "Failed" } else { "Completed" },
                "fail_message": j.error.clone().unwrap_or_default(),
                "bytes": j.file.as_ref().map_or(0, |f| f.size),
                "download_time": j.finished.max(j.added) - j.added,
                "completed": if j.finished > 0 { j.finished } else { now },
                "storage": arr.job_dir(j),
            })
        })
        .collect();
    json!({
        "noofslots": slots.len(),
        "slots": slots,
    })
}

fn categories(arr: &Arr) -> Vec<String> {
    let mut cats: Vec<String> = CATEGORIES.iter().map(|c| (*c).to_owned()).collect();
    for j in arr.jobs.lock().unwrap().values() {
        if !cats.contains(&j.category) && !j.category.is_empty() {
            cats.push(j.category.clone());
        }
    }
    cats
}

fn config(arr: &Arr) -> Value {
    let cats: Vec<Value> = categories(arr)
        .iter()
        .enumerate()
        .map(|(i, c)| {
            json!({
                "name": c,
                "order": i,
                "pp": "3",
                "script": "None",
                // Relative: under complete_dir, as the job folders are.
                "dir": if c == "*" { String::new() } else { c.clone() },
                "newzbin": "",
                "priority": 0,
            })
        })
        .collect();
    json!({
        "misc": {
            "complete_dir": arr.cfg.complete_dir,
            "download_dir": arr.cfg.complete_dir,
            "enable_tv_sorting": false,
            "tv_categories": [],
            "enable_movie_sorting": false,
            "movie_categories": [],
            "enable_date_sorting": false,
            "date_categories": [],
            "pre_check": false,
            "history_retention": "",
            "history_retention_option": "all",
            "history_retention_number": 0,
        },
        "categories": cats,
        "sorters": [],
    })
}

fn ok(v: Value) -> Response {
    respond("application/json", v.to_string())
}
