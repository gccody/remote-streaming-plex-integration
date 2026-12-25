//! First stage: find an item's stream, mount it and link it into the
//! library, so it can be watched within seconds. Also looks after streams
//! that are there already.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::params;
use tokio::sync::Semaphore;
use tracing::{debug, info, warn};
use url::Url;

use super::db::{Item, Kind, Online, Storage, Title};
use super::settings::CustomOnline;
use super::{Claimed, Manager, backoff, mount_rel, today};
use crate::catalog::unix_now;
use crate::http::Headers;
use crate::naming;
use crate::resolve::Resolve;
use crate::stream::Stored;

/// Lookups running at once. The HTTP layer limits requests per host itself.
const PARALLEL: usize = 6;
/// The longest finding and probing one stream may take.
const TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// First retry of a title nobody has.
const RETRY: u64 = 1800;
/// Failed re-checks before a stream counts as lost.
const LOST_AFTER: u32 = 4;

pub async fn run(m: Arc<Manager>) {
    let slots = Arc::new(Semaphore::new(PARALLEL));
    loop {
        if let Err(e) = m.recheck_broken() {
            warn!("checking streams: {e:#}");
        }
        match m.online_due() {
            Ok(items) => {
                for i in items {
                    let slot = slots.clone().acquire_owned().await.expect("never closed");
                    let m = m.clone();
                    tokio::spawn(async move {
                        let _slot = slot;
                        let Some(_claim) = Claimed::new(&m.busy.online, i.id) else {
                            return;
                        };
                        if let Err(e) = m.find_online(i.id).await {
                            warn!("item {}: {e:#}", i.id);
                        }
                    });
                }
            }
            Err(e) => warn!("listing streams to look up: {e:#}"),
        }
        tokio::select! {
            () = m.wake.online.notified() => {}
            () = tokio::time::sleep(Duration::from_secs(30)) => {}
        }
    }
}

impl Manager {
    fn online_due(&self) -> Result<Vec<Item>> {
        if !self.settings().online.enabled {
            return Ok(Vec::new());
        }
        let now = unix_now();
        let mut due = self.db.items(
            "WHERE online = 'pending' AND online_next <= ? AND (date IS NULL OR date <= ?)
             ORDER BY online_tries, id LIMIT 100",
            params![now, today()],
        )?;
        // Links age: look at each stream again now and then, and at once when
        // it broke.
        due.extend(self.db.items(
            "WHERE online = 'ready' AND online_next <= ? ORDER BY online_next LIMIT 20",
            [now],
        )?);
        let busy = self.busy.online.lock().unwrap();
        due.retain(|i| !busy.contains(&i.id));
        Ok(due)
    }

    /// Streams that failed while someone watched are looked up again now.
    fn recheck_broken(&self) -> Result<()> {
        let broken: Vec<i64> = self
            .entries
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, (_, e))| e.is_broken())
            .map(|(id, _)| *id)
            .collect();
        for id in broken {
            if let Some(e) = self.entry(id) {
                // Once per failure.
                e.read_done(true);
            }
            info!("the stream of item {id} broke; looking for another");
            self.db.exec(
                "UPDATE items SET online_next = 0 WHERE id = ? AND online = 'ready'",
                [id],
            )?;
        }
        Ok(())
    }

    async fn find_online(&self, id: i64) -> Result<()> {
        let Some(i) = self.db.item(id)? else {
            return Ok(());
        };
        let t = self.db.title(i.title_id)?.context("no title")?;
        let found = match tokio::time::timeout(TIMEOUT, self.first_stream(&t, &i)).await {
            Ok(r) => r,
            Err(_) => Err(anyhow!("no stream within {} min", TIMEOUT.as_secs() / 60)),
        };
        // Things may have changed meanwhile (deleted, or saved locally).
        let _shelf = self.shelf.lock().await;
        let Some(i) = self.db.item(id)? else {
            return Ok(());
        };
        if i.online == Online::Retired {
            return Ok(());
        }
        let now = unix_now();
        match found {
            Ok(f) => {
                debug!("{} via {}: {} bytes", t.label(), f.label, f.size);
                let first = i.online != Online::Ready;
                let next = match self.recheck {
                    0 => i64::MAX as u64,
                    r => now + r,
                };
                self.db.exec(
                    "UPDATE items SET online = 'ready', online_file = ?, online_error = NULL,
                       online_tries = 0, online_next = ? WHERE id = ?",
                    params![serde_json::to_string(&f)?, next, id],
                )?;
                (self.host.publish)();
                if let Err(e) = self.link_online(&t, &i, &f) {
                    let e = format!("{e:#}");
                    warn!("linking {}: {e}", t.label());
                    self.db.exec(
                        "UPDATE items SET online_error = ?, online_tries = ?, online_next = ?
                         WHERE id = ?",
                        params![
                            e,
                            i.online_tries + 1,
                            now + backoff(900, i.online_tries),
                            id
                        ],
                    )?;
                    return Ok(());
                }
                if (first || i.library_path.is_none()) && !i.has_file() {
                    self.announce_ready(&t, &i, "online", "can be streamed");
                }
                // An online copy may be what the next stage waits for.
                self.wake.acquire.notify_one();
            }
            Err(e) => {
                let tries = i.online_tries + 1;
                let e = format!("{e:#}");
                warn!("no stream for {} {:?}: {e}", t.label(), i.number(t.kind));
                let lost = i.online == Online::Ready && tries >= LOST_AFTER;
                self.db.exec(
                    "UPDATE items SET online_error = ?, online_tries = ?, online_next = ? WHERE id = ?",
                    params![e, tries, now + backoff(RETRY, tries - 1), id],
                )?;
                if lost {
                    self.db.exec(
                        "UPDATE items SET online = 'pending', online_file = NULL WHERE id = ?",
                        [id],
                    )?;
                    if !i.has_file() {
                        self.remove_from_library(&i)?;
                    }
                    (self.host.publish)();
                    self.wake.plex.notify_one();
                    self.announce("failed", None, Some(&t), "its stream is gone");
                }
                // Whoever waits for it to copy from should know.
                self.wake.acquire.notify_one();
            }
        }
        Ok(())
    }

    /// Point the library at the stream, unless it has something better.
    fn link_online(&self, t: &Title, i: &Item, f: &Stored) -> Result<()> {
        if i.has_file() && i.storage == Storage::Local {
            return Ok(());
        }
        let path = self.library.path(t, &[i], &f.ext);
        let target = self.mount_path.join(mount_rel(i, f));
        let text = path.to_string_lossy().into_owned();
        let same = i.library_path.as_deref() == Some(&text) && !i.has_file();
        if same && std::fs::read_link(&path).is_ok_and(|to| to == target) {
            return Ok(());
        }
        // First the new link, then away with what it replaces.
        self.library.link(&target, &path, self.owns(&path)?)?;
        self.db.exec(
            "UPDATE items SET library_path = ?, local_media = NULL,
               local = CASE WHEN storage = 'online' THEN 'none' ELSE local END WHERE id = ?",
            params![text, i.id],
        )?;
        if !same {
            // Its subtitles were made for the other file.
            self.db.exec(
                "UPDATE items SET subs = '[]', subs_tries = 0, subs_next = 0 WHERE id = ?",
                [i.id],
            )?;
            self.delete_unused(t.id, &[i], &[])?;
        }
        self.wake.plex.notify_one();
        self.wake.process.notify_one();
        Ok(())
    }

    /// Say that an item can be watched: once per movie, once per season.
    pub(super) fn announce_ready(&self, t: &Title, i: &Item, event: &'static str, text: &str) {
        match t.kind {
            Kind::Movie => self.announce(event, None, Some(t), text),
            Kind::Tv => {
                let waiting = self.db.count(
                    &format!(
                        "SELECT COUNT(*) FROM items WHERE title_id = ? AND season = ?
                         AND (date IS NULL OR date <= ?) AND {}",
                        match event {
                            "online" => "online = 'pending' AND online_tries = 0",
                            _ => "storage = 'local' AND local NOT IN ('done', 'failed')",
                        }
                    ),
                    params![t.id, i.season, today()],
                );
                let text = match waiting {
                    Ok(0) => format!("season {} {text}", i.season),
                    _ => {
                        let n = format!("s{:02}e{:02}", i.season, i.episode);
                        // Not worth a message each.
                        self.db.event(
                            "episode",
                            None,
                            Some(t.id),
                            &format!("{}: {n} {text}", t.label()),
                        );
                        return;
                    }
                };
                self.announce(event, None, Some(t), &text);
            }
        }
    }

    /// The first source with a playable stream: one's own servers, the
    /// configured `[[sources]]`, then the built-in providers.
    async fn first_stream(&self, t: &Title, i: &Item) -> Result<Stored> {
        let cfg = &self.settings().online;
        let mut errors = Vec::new();
        for c in &cfg.custom {
            let Some(url) = fill(c, t, i) else { continue };
            let r = Resolve::Direct {
                url,
                headers: c.headers.clone(),
            };
            match self.streams.probe(r).await {
                Ok(mut s) => {
                    s.label = c.name.clone();
                    return Ok(s);
                }
                Err(e) => errors.push(format!("{}: {e:#}", c.name)),
            }
        }
        if cfg.use_sources
            && let Some(r) = self.in_sources(t, i)
        {
            match self.streams.probe(r).await {
                Ok(mut s) => {
                    s.label = "sources".into();
                    return Ok(s);
                }
                Err(e) => errors.push(format!("sources: {e:#}")),
            }
        }
        if !cfg.providers.is_empty() {
            let r = Resolve::Tmdb {
                tmdb: t.tmdb,
                episode: i.number(t.kind),
                providers: cfg.providers.clone(),
                runtime: i.runtime.or(t.runtime),
            };
            match self.streams.probe(r).await {
                Ok(s) => return Ok(s),
                Err(e) => errors.push(format!("{e:#}")),
            }
        }
        if errors.is_empty() {
            bail!("no online source has it");
        }
        bail!("{}", errors.join("; "))
    }

    /// The file of a configured source with this title's name and year.
    fn in_sources(&self, t: &Title, i: &Item) -> Option<Resolve> {
        let years = [t.year, None];
        let wanted: Vec<_> = years
            .iter()
            .map(|y| {
                let media = match (t.kind, y) {
                    (Kind::Movie, y) => naming::Media::movie(&t.name, *y),
                    (Kind::Tv, Some(y)) => {
                        naming::Media::episode(&format!("{} ({y})", t.name), i.season, i.episode)
                    }
                    (Kind::Tv, None) => naming::Media::episode(&t.name, i.season, i.episode),
                };
                lower(&naming::virtual_path(&media, "", None).with_extension(""))
            })
            .collect();
        let files = (self.host.sources)();
        wanted.iter().find_map(|w| {
            let (_, f) = files
                .iter()
                .find(|(p, _)| lower(&p.with_extension("")) == *w)?;
            Some(f.resolve.clone().unwrap_or_else(|| Resolve::Direct {
                url: f.stream().clone(),
                headers: plain(f.headers()),
            }))
        })
    }
}

fn lower(p: &Path) -> String {
    p.to_string_lossy().to_lowercase()
}

fn plain(h: &reqwest::header::HeaderMap) -> Headers {
    h.iter()
        .filter_map(|(k, v)| Some((k.to_string(), v.to_str().ok()?.to_owned())))
        .collect()
}

/// Fill in a URL template. None if the server doesn't do this kind, or the
/// template needs something this title doesn't have.
fn fill(c: &CustomOnline, t: &Title, i: &Item) -> Option<Url> {
    let template = match t.kind {
        Kind::Movie => &c.movie_url,
        Kind::Tv => &c.episode_url,
    };
    if template.is_empty() {
        return None;
    }
    let mut s = template.clone();
    let values = [
        ("{tmdb}", Some(t.tmdb.to_string())),
        ("{tvdb}", t.tvdb.map(|n| n.to_string())),
        ("{imdb}", t.imdb.clone()),
        ("{year}", t.year.map(|n| n.to_string())),
        ("{season}", Some(i.season.to_string())),
        ("{episode}", Some(i.episode.to_string())),
        ("{season2}", Some(format!("{:02}", i.season))),
        ("{episode2}", Some(format!("{:02}", i.episode))),
        ("{title}", Some(encode(&t.name))),
    ];
    for (k, v) in values {
        if s.contains(k) {
            s = s.replace(k, &v?);
        }
    }
    Url::parse(&s).ok()
}

/// Percent-encode for any part of a URL.
fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::release::tests::{item, title};

    #[test]
    fn fills_templates() {
        let c = CustomOnline {
            movie_url: "http://nas/m/{tmdb}/{title}.mp4?y={year}".into(),
            episode_url: "http://nas/{tvdb}/S{season2}E{episode2}".into(),
            ..CustomOnline::default()
        };
        let m = title(Kind::Movie, "Big & Bunny", 2008);
        assert_eq!(
            fill(&c, &m, &item(1, 0, 0)).unwrap().as_str(),
            "http://nas/m/1/Big%20%26%20Bunny.mp4?y=2008"
        );
        let mut s = title(Kind::Tv, "Show", 2008);
        assert_eq!(fill(&c, &s, &item(1, 1, 2)), None, "no TVDB id");
        s.tvdb = Some(9);
        assert_eq!(
            fill(&c, &s, &item(1, 1, 2)).unwrap().as_str(),
            "http://nas/9/S01E02"
        );
    }
}
