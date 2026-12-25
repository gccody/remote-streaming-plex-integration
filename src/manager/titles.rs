//! Titles and their items: adding them, following new episodes, switching
//! between online and local, deleting, and general housekeeping.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use futures::{StreamExt, TryStreamExt};
use rusqlite::params;
use tracing::{info, warn};

use super::acquire::BACK_TO;
use super::db::{Item, Kind, Local, Online, Storage, Title};
use super::error::{bad, not_found, upstream};
use super::meta::{Details, Episode};
use super::{KEEP_EVENTS, Manager, auth};
use crate::catalog::unix_now;

/// How often running shows are checked for new episodes.
const REFRESH_AIRING: u64 = 6 * 3600;
/// ...and everything else, for corrected names and dates.
const REFRESH_ENDED: u64 = 7 * 86_400;

/// Housekeeping, every ten minutes.
pub async fn run(m: Arc<Manager>) {
    tokio::time::sleep(Duration::from_secs(20)).await;
    loop {
        if let Err(e) = m.refresh_due().await {
            warn!("refreshing titles: {e:#}");
        }
        if let Err(e) = m.tidy() {
            warn!("housekeeping: {e:#}");
        }
        tokio::time::sleep(Duration::from_secs(600)).await;
    }
}

/// How [`Manager::upsert`] adds things.
pub(super) struct Adding {
    /// Where new items live; only ever turns a title from online to local.
    pub storage: Storage,
    /// New seasons are wanted as well.
    pub all_seasons: bool,
    /// Whether new items get a stream.
    pub online: Online,
    /// Only update this title. It may have been deleted meanwhile.
    pub only: Option<i64>,
}

impl Manager {
    /// Metadata of a title and the episodes of the given seasons (None =
    /// all of them).
    pub(super) async fn look_up(
        &self,
        kind: Kind,
        tmdb: u64,
        seasons: Option<&[u32]>,
    ) -> Result<(Details, Vec<Episode>)> {
        let cfg = &self.settings().metadata;
        let d = self.meta.details(cfg, kind, tmdb).await.map_err(upstream)?;
        let numbers: Vec<u32> = d
            .seasons
            .iter()
            .map(|s| s.number)
            .filter(|n| seasons.is_none_or(|w| w.contains(n)))
            .collect();
        let episodes: Vec<Vec<Episode>> = futures::stream::iter(numbers)
            .map(|n| self.meta.season(cfg, tmdb, n))
            .buffered(4)
            .try_collect()
            .await
            .map_err(upstream)?;
        Ok((d, episodes.into_iter().flatten().collect()))
    }

    /// Create or update a title and its items. Items that exist keep their
    /// state.
    pub(super) fn upsert(&self, d: &Details, episodes: &[Episode], how: &Adding) -> Result<Title> {
        let now = unix_now();
        let (c, storage) = (&d.card, how.storage);
        {
            let mut conn = self.db.conn();
            let tx = conn.transaction()?;
            if let Some(id) = how.only {
                let there: i64 =
                    tx.query_row("SELECT COUNT(*) FROM titles WHERE id = ?", [id], |r| {
                        r.get(0)
                    })?;
                if there == 0 {
                    return Err(not_found("title"));
                }
            }
            tx.execute(
                "INSERT INTO titles (kind, tmdb, name, storage, added) VALUES (?, ?, ?, ?, ?)
                 ON CONFLICT (kind, tmdb) DO NOTHING",
                params![c.kind, c.tmdb, c.name, storage, now],
            )?;
            tx.execute(
                "UPDATE titles SET tvdb = COALESCE(?, tvdb), imdb = COALESCE(?, imdb), name = ?,
                   original_name = ?, year = ?, overview = ?, poster = ?, backdrop = ?,
                   released = ?, runtime = ?, language = ?, status = ?, refreshed = ?,
                   all_seasons = all_seasons OR ?,
                   storage = CASE WHEN ? = 'local' THEN 'local' ELSE storage END
                 WHERE kind = ? AND tmdb = ?",
                params![
                    d.tvdb,
                    d.imdb,
                    c.name,
                    d.original_name,
                    c.year,
                    c.overview,
                    c.poster,
                    c.backdrop,
                    d.released,
                    d.runtime,
                    d.language,
                    d.status,
                    now,
                    how.all_seasons,
                    storage,
                    c.kind,
                    c.tmdb
                ],
            )?;
            let id: i64 = tx.query_row(
                "SELECT id FROM titles WHERE kind = ? AND tmdb = ?",
                params![c.kind, c.tmdb],
                |r| r.get(0),
            )?;
            let mut add = tx.prepare(
                "INSERT INTO items (title_id, season, episode, name, date, runtime, storage, local, wanted_since, online)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, CASE ?7 WHEN 'local' THEN 'wanted' ELSE 'none' END, ?8, ?9)
                 ON CONFLICT (title_id, season, episode) DO UPDATE SET
                   name = ?4, date = ?5, runtime = COALESCE(?6, runtime)",
            )?;
            match c.kind {
                Kind::Movie => {
                    add.execute(params![
                        id, 0, 0, c.name, d.released, d.runtime, storage, now, how.online
                    ])?;
                }
                Kind::Tv => {
                    for e in episodes {
                        add.execute(params![
                            id,
                            e.season,
                            e.episode,
                            e.name,
                            e.date,
                            e.runtime.or(d.runtime),
                            storage,
                            now,
                            how.online
                        ])?;
                    }
                }
            }
            drop(add);
            tx.commit()?;
        }
        self.db
            .title_by_tmdb(c.kind, c.tmdb)?
            .context("the title vanished")
    }

    /// Look for new episodes and changed dates.
    pub(super) async fn refresh_title(&self, t: &Title) -> Result<()> {
        let have = self.db.title_items(t.id)?;
        let seasons: BTreeSet<u32> = have.iter().map(|i| i.season).collect();
        let seasons: Vec<u32> = seasons.into_iter().collect();
        let wanted = (!t.all_seasons).then_some(&seasons[..]);
        self.meta.clear();
        let (d, mut episodes) = self.look_up(t.kind, t.tmdb, wanted).await?;
        if !t.monitored {
            // Only update what is there.
            episodes.retain(|e| {
                have.iter()
                    .any(|i| (i.season, i.episode) == (e.season, e.episode))
            });
        }
        self.upsert(
            &d,
            &episodes,
            &Adding {
                storage: t.storage,
                all_seasons: false,
                online: Online::Pending,
                only: Some(t.id),
            },
        )?;
        let now = self.db.title_items(t.id)?.len();
        if now > have.len() {
            self.announce(
                "new_episodes",
                None,
                Some(t),
                &match now - have.len() {
                    1 => "a new episode is listed".to_owned(),
                    n => format!("{n} new episodes are listed"),
                },
            );
            self.wake.online.notify_one();
            self.wake.acquire.notify_one();
        }
        Ok(())
    }

    async fn refresh_due(&self) -> Result<()> {
        let now = unix_now();
        let due = self.db.titles(
            "WHERE refreshed < CASE
               WHEN kind = 'tv' AND monitored AND status NOT IN ('Ended', 'Canceled') THEN ?
               ELSE ? END
             ORDER BY refreshed LIMIT 50",
            params![
                now.saturating_sub(REFRESH_AIRING),
                now.saturating_sub(REFRESH_ENDED)
            ],
        )?;
        for t in due {
            if let Err(e) = self.refresh_title(&t).await {
                warn!("refreshing {}: {e:#}", t.label());
                // Not again right away.
                self.db.exec(
                    "UPDATE titles SET refreshed = ? WHERE id = ?",
                    params![now - REFRESH_AIRING.min(now) + 3600, t.id],
                )?;
            }
        }
        Ok(())
    }

    /// Forget what is no longer needed.
    fn tidy(&self) -> Result<()> {
        let now = unix_now();
        let old = now.saturating_sub(KEEP_EVENTS);
        self.db.exec("DELETE FROM events WHERE at < ?", [old])?;
        self.db
            .exec("DELETE FROM sessions WHERE expires < ?", [now])?;
        self.db.exec(
            "DELETE FROM downloads WHERE state IN ('done', 'failed') AND finished < ?",
            [old],
        )?;
        let items = self.db.items("WHERE online_file IS NOT NULL", [])?;
        // A probe running now has written its files but not its row.
        if self.busy.online.lock().unwrap().is_empty() {
            self.streams
                .prune(items.iter().filter_map(|i| i.online_file.as_ref()));
        }
        Ok(())
    }

    /// Choose where items live. Going online keeps the local file until the
    /// stream is there; going local keeps the stream until the file is.
    pub(super) async fn set_storage(&self, items: &[Item], to: Storage) -> Result<()> {
        let now = unix_now();
        for i in items {
            if i.storage == to {
                continue;
            }
            match to {
                Storage::Local => {
                    self.db.exec(
                        &format!("UPDATE items SET storage = 'local',
                           local = CASE WHEN local IN ('none', 'failed') THEN {BACK_TO} ELSE local END,
                           online = CASE WHEN local_media IS NOT NULL THEN 'retired' ELSE online END,
                           online_file = CASE WHEN local_media IS NOT NULL THEN NULL ELSE online_file END,
                           local_error = NULL, local_tries = 0, local_next = 0, wanted_since = ?
                         WHERE id = ?"),
                        params![now, i.id],
                    )?;
                }
                Storage::Online => {
                    self.db.exec(
                        "UPDATE items SET storage = 'online',
                           online = CASE WHEN online = 'retired' THEN 'pending' ELSE online END,
                           online_tries = 0, online_next = CASE WHEN online = 'ready' THEN online_next ELSE 0 END
                         WHERE id = ?",
                        [i.id],
                    )?;
                    if i.local != Local::Done {
                        self.stop_local(i).await?;
                    }
                }
            }
        }
        self.wake.online.notify_one();
        self.wake.acquire.notify_one();
        Ok(())
    }

    /// Give up on getting a local copy, and cancel a download nothing else
    /// waits for.
    async fn stop_local(&self, i: &Item) -> Result<()> {
        self.db.exec(
            "UPDATE items SET local = 'none', local_stage = NULL, local_error = NULL,
               progress = 0, download_id = NULL, source_path = NULL WHERE id = ?",
            [i.id],
        )?;
        match i.download_id {
            Some(d) => self.end_unwanted(d).await,
            None => Ok(()),
        }
    }

    /// Start over with whatever failed or waits for its next try.
    pub(super) fn retry(&self, items: &[Item]) -> Result<()> {
        for i in items {
            if i.online == Online::Pending {
                self.db.exec(
                    "UPDATE items SET online_next = 0, online_tries = 0 WHERE id = ?",
                    [i.id],
                )?;
            }
            if matches!(i.local, Local::Wanted | Local::Failed) {
                self.db.exec(
                    "UPDATE items SET local = 'wanted', local_next = 0, local_tries = 0, bad_files = 0,
                       local_error = NULL WHERE id = ?",
                    [i.id],
                )?;
            }
        }
        self.wake.online.notify_one();
        self.wake.acquire.notify_one();
        Ok(())
    }

    /// Remove a title with everything it has in the library.
    pub(super) async fn delete_title(&self, id: i64) -> Result<Title> {
        let t = self.db.title(id)?.ok_or_else(|| not_found("title"))?;
        if self
            .busy
            .process
            .lock()
            .unwrap()
            .iter()
            .any(|i| matches!(self.db.item(*i), Ok(Some(x)) if x.title_id == id))
        {
            return Err(bad(
                "it is being converted right now; try again when that's done",
            ));
        }
        for d in self.db.downloads(
            "WHERE title_id = ? AND state IN ('active', 'importing', 'seeding')",
            [id],
        )? {
            self.end_download(&d, "the title was deleted", true).await?;
        }
        let _shelf = self.shelf.lock().await;
        for i in &self.db.title_items(id)? {
            self.remove_from_library(i)?;
        }
        self.db.exec("DELETE FROM titles WHERE id = ?", [id])?;
        self.db.exec(
            "DELETE FROM requests WHERE kind = ? AND tmdb = ? AND status <> 'denied'",
            params![t.kind, t.tmdb],
        )?;
        (self.host.publish)();
        self.wake.plex.notify_one();
        info!("deleted {}", t.label());
        Ok(t)
    }

    /// Sign-in with an existing Plex account gives this role.
    pub(super) fn plex_role(&self) -> Result<i64> {
        let roles = auth::roles(&self.db)?;
        self.settings()
            .plex
            .sign_in_role
            .filter(|id| roles.iter().any(|r| r.id == *id))
            // The least powerful one.
            .or_else(|| {
                roles
                    .iter()
                    .min_by_key(|r| (r.can(auth::Permission::Admin), r.permissions.len()))
                    .map(|r| r.id)
            })
            .context("there are no roles")
    }
}
