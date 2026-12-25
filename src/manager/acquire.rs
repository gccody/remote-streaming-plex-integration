//! Second stage: get a good copy of an item that is to be kept. Searches the
//! indexers, hands the best release to a download client and watches it; if
//! no indexer has one, saves the online stream instead.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use rusqlite::params;
use tokio::io::AsyncWriteExt;
use tracing::{debug, info, warn};

use super::clients::{Client, Status};
use super::db::{Download, DownloadState, Item, Kind, Local, Online, Protocol, Title};
use super::error::{bad, conflict, not_found};
use super::indexers::Query;
use super::library::{files_under, free_space, is_video};
use super::release::{self, Judged, judge, release_key};
use super::settings::RemoveAfter;
use super::{Claimed, Manager, backoff, today};
use crate::catalog::unix_now;

/// First wait after nothing acceptable was found.
const RETRY: u64 = 3600;
/// Releases tried in a row when grabbing fails.
const GRAB_TRIES: usize = 4;
/// Single episodes looked up per season and round.
const EPISODES_PER_ROUND: usize = 12;
/// Polls a client may not know a download before it counts as removed.
const MAX_MISSES: u32 = 4;
/// Failed downloads of a title in a day after which it's probably not the
/// releases, but something here: slow down, and stop blocking releases.
const MANY_FAILURES: u64 = 3;
/// Bytes read from a stream at once while saving it.
const COPY_CHUNK: u64 = 4 << 20;

pub async fn run(m: Arc<Manager>) {
    loop {
        match m.acquire_due() {
            Ok(titles) => {
                for t in titles {
                    let Some(_claim) = Claimed::new(&m.busy.acquire, t.id) else {
                        continue;
                    };
                    if let Err(e) = m.acquire(&t).await {
                        warn!("getting {}: {e:#}", t.label());
                        // Whatever it was, don't spin on it.
                        let _ = m.db.exec(
                            "UPDATE items SET local_error = ?, local_next = ?
                             WHERE title_id = ? AND local = 'wanted' AND local_next <= ?",
                            params![format!("{e:#}"), unix_now() + 900, t.id, unix_now()],
                        );
                    }
                }
            }
            Err(e) => warn!("listing wanted titles: {e:#}"),
        }
        tokio::select! {
            () = m.wake.acquire.notified() => {}
            () = tokio::time::sleep(Duration::from_secs(20)) => {}
        }
    }
}

/// Follow running downloads.
pub async fn watch_downloads(m: Arc<Manager>) {
    loop {
        if let Err(e) = m.check_downloads().await {
            warn!("checking downloads: {e:#}");
        }
        tokio::select! {
            () = m.wake.downloads.notified() => {}
            () = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
    }
}

const CANCELLED: &str = "cancelled by hand";

const DUE: &str = "storage = 'local' AND local = 'wanted' AND local_next <= ?1
    AND (date IS NULL OR date <= ?2)";

/// Where an item goes when its download is gone: a replacement that failed
/// leaves the local file it was to replace.
pub(super) const BACK_TO: &str = "CASE WHEN local_media IS NOT NULL THEN 'done' ELSE 'wanted' END";

/// What came of looking for a release.
enum Outcome {
    Grabbed,
    /// Nothing acceptable; why.
    Nothing(String),
    /// Couldn't look or download right now; why.
    Trouble(String),
}

impl Manager {
    fn acquire_due(&self) -> Result<Vec<Title>> {
        self.db.titles(
            &format!("WHERE id IN (SELECT title_id FROM items WHERE {DUE}) ORDER BY id"),
            params![unix_now(), today()],
        )
    }

    async fn acquire(&self, t: &Title) -> Result<()> {
        let s = self.settings();
        self.check_space()?;
        let room = || -> Result<bool> {
            let active = self.db.count(
                "SELECT COUNT(*) FROM downloads WHERE state = 'active' AND protocol <> 'online'",
                [],
            )?;
            Ok(active < u64::from(s.downloads.max_active.max(1)))
        };
        let due = self.db.items(
            &format!("WHERE title_id = ?3 AND {DUE} ORDER BY season, episode"),
            params![unix_now(), today(), t.id],
        )?;
        let mut seasons: BTreeMap<u32, Vec<Item>> = BTreeMap::new();
        for i in due {
            seasons.entry(i.season).or_default().push(i);
        }
        for (season, mut wanted) in seasons {
            if !self.can_search() {
                self.settle(t, &wanted, &Outcome::Nothing("no indexer is set up".into()))?;
                continue;
            }
            if !room()? {
                debug!("{}: enough downloads running", t.label());
                return Ok(());
            }
            if t.kind == Kind::Movie {
                let o = self.search_and_grab(t, None, &wanted).await;
                self.settle(t, &wanted, &o)?;
                continue;
            }
            // Several episodes: look for the whole season first.
            if wanted.len() > 2 {
                let o = self.search_and_grab(t, Some((season, None)), &wanted).await;
                if let Outcome::Trouble(_) = o {
                    self.settle(t, &wanted, &o)?;
                    continue;
                }
                wanted = self.still_wanted(&wanted)?;
            }
            for i in wanted.iter().take(EPISODES_PER_ROUND) {
                // A release found for another one may have covered it.
                if self.still_wanted(std::slice::from_ref(i))?.is_empty() {
                    continue;
                }
                if !room()? {
                    return Ok(());
                }
                let q = Some((season, Some(i.episode)));
                let o = self.search_and_grab(t, q, std::slice::from_ref(i)).await;
                self.settle(t, std::slice::from_ref(i), &o)?;
            }
        }
        Ok(())
    }

    fn still_wanted(&self, items: &[Item]) -> Result<Vec<Item>> {
        let mut out = Vec::new();
        for i in items {
            out.extend(self.db.item(i.id)?.filter(|i| i.local == Local::Wanted));
        }
        Ok(out)
    }

    /// Note how a search went, or fall back to the online stream.
    fn settle(&self, t: &Title, items: &[Item], o: &Outcome) -> Result<()> {
        let s = self.settings();
        let now = unix_now();
        let (why, nothing) = match o {
            Outcome::Grabbed => return Ok(()),
            Outcome::Nothing(e) => (e, true),
            Outcome::Trouble(e) => (e, false),
        };
        for i in self.still_wanted(items)? {
            let waited = now.saturating_sub(i.wanted_since)
                >= u64::from(s.downloads.online_fallback_hours) * 3600;
            if nothing && waited && s.downloads.online_fallback && s.online.enabled {
                if i.online == Online::Ready {
                    self.save_stream(t, &i)?;
                    continue;
                }
                if i.online_tries == 0 {
                    // Not looked up yet; that wakes us when it's done.
                    self.db.exec(
                        "UPDATE items SET online = 'pending', local_next = ?,
                           local_error = 'waiting for the online stream' WHERE id = ?",
                        params![now + 300, i.id],
                    )?;
                    self.wake.online.notify_one();
                    continue;
                }
            }
            let next = now + backoff(if nothing { RETRY } else { 900 }, i.local_tries);
            self.db.exec(
                "UPDATE items SET local_error = ?, local_tries = local_tries + 1, local_next = ?
                 WHERE id = ?",
                params![why, next, i.id],
            )?;
        }
        Ok(())
    }

    /// Refuse new work when the disks are nearly full.
    pub(super) fn check_space(&self) -> Result<()> {
        let min = u64::from(self.settings().downloads.min_free_gb) * 1_000_000_000;
        for dir in [self.library.root(), &self.work_dir] {
            let free = free_space(dir)?;
            if free < min {
                bail!("only {:.1} GB free in {}", free as f64 / 1e9, dir.display());
            }
        }
        Ok(())
    }

    // -------------------------------------------------------------- searching

    fn client_for(&self, p: Protocol) -> Option<Client> {
        let s = self.settings();
        let c = s
            .clients
            .iter()
            .find(|c| c.enabled && c.kind.protocol() == p)?;
        Client::new(c.clone()).ok()
    }

    fn client_by_id(&self, id: &str) -> Option<Client> {
        let s = self.settings();
        Client::new(s.clients.iter().find(|c| c.id == id)?.clone()).ok()
    }

    /// Indexers whose releases some client can download.
    fn usable_indexers(&self) -> Vec<super::settings::Indexer> {
        let s = self.settings();
        s.indexers
            .iter()
            .filter(|i| {
                i.enabled
                    && s.clients
                        .iter()
                        .any(|c| c.enabled && c.kind.protocol() == i.protocol)
            })
            .cloned()
            .collect()
    }

    pub(super) fn can_search(&self) -> bool {
        !self.usable_indexers().is_empty()
    }

    /// Search every indexer and judge what they have, best first.
    pub(super) async fn search_releases(
        &self,
        t: &Title,
        season: Option<(u32, Option<u32>)>,
        wanted: &[Item],
    ) -> Result<(Vec<Judged>, Vec<String>)> {
        let date = match (season, wanted) {
            (Some((_, Some(_))), [i]) => i.date.as_deref(),
            _ => None,
        };
        let q = Query {
            title: t,
            season,
            date,
        };
        let (found, errors) = self.indexers.search(&self.usable_indexers(), &q).await;
        let blocked: Vec<String> = self.db.list(
            "SELECT release_key FROM blocklist WHERE title_id = ?",
            [t.id],
            |r| r.get(0),
        )?;
        let profile = self.settings().profiles.get(t.profile.as_deref());
        let all = self.db.title_items(t.id)?;
        let minutes = |s: u32| {
            all.iter()
                .filter(|i| i.season == s)
                .map(|i| i.runtime.or(t.runtime).unwrap_or(0))
                .sum()
        };
        let mut seen = std::collections::HashSet::new();
        let mut judged: Vec<Judged> = found
            .into_iter()
            .filter(|r| seen.insert((r.key(), r.indexer.clone())))
            .map(|r| {
                let block = blocked.contains(&r.key());
                let mut j = judge(r, t, wanted, minutes, &profile, block);
                // Not 20 episodes for one.
                let p = &j.parsed;
                if t.kind == Kind::Tv && p.episodes.is_empty() && p.date.is_none() {
                    let total = all.iter().filter(|i| p.seasons.contains(&i.season)).count();
                    if !j.covers.is_empty() && j.covers.len() * 2 < total {
                        let n = j.covers.len();
                        j.rejected
                            .push(format!("{total} episodes to get {n} of them"));
                    }
                }
                j
            })
            .filter(|j| !j.unrelated)
            .collect();
        judged.sort_by_key(|j| (!j.rejected.is_empty(), -j.score));
        Ok((judged, errors))
    }

    async fn search_and_grab(
        &self,
        t: &Title,
        season: Option<(u32, Option<u32>)>,
        wanted: &[Item],
    ) -> Outcome {
        let (judged, errors) = match self.search_releases(t, season, wanted).await {
            Ok(v) => v,
            Err(e) => return Outcome::Trouble(format!("{e:#}")),
        };
        info!(
            "{} {season:?}: {} releases, {} acceptable",
            t.label(),
            judged.len(),
            judged.iter().filter(|j| j.rejected.is_empty()).count()
        );
        let mut trouble = None;
        for j in judged
            .iter()
            .filter(|j| j.rejected.is_empty())
            .take(GRAB_TRIES)
        {
            match self.grab(t, j, false).await {
                Ok(_) => return Outcome::Grabbed,
                Err(e) => {
                    warn!("grabbing {}: {e:#}", j.release.title);
                    trouble = Some(format!("{e:#}"));
                }
            }
        }
        if let Some(e) = trouble {
            return Outcome::Trouble(e);
        }
        if judged.is_empty() && !errors.is_empty() {
            return Outcome::Trouble(errors.join("; "));
        }
        Outcome::Nothing(match judged.first() {
            None => "no releases found".into(),
            Some(best) => format!(
                "none of {} releases is acceptable (the best is {})",
                judged.len(),
                best.rejected.join(", ")
            ),
        })
    }

    /// Hand a release to its download client.
    async fn grab(&self, t: &Title, j: &Judged, by_hand: bool) -> Result<i64> {
        let r = &j.release;
        // What it covers besides the item it was searched for: the other
        // episode in the same file, the rest of the season.
        let mut covers = j.covers.clone();
        for i in self.db.title_items(t.id)? {
            let wanted = i.local == Local::Wanted || by_hand && i.local == Local::Failed;
            if wanted && !covers.contains(&i.id) && release::matches(&j.parsed, t.kind, &i) {
                covers.push(i.id);
            }
        }
        let client = self
            .client_for(r.protocol)
            .with_context(|| format!("no {} client is set up", r.protocol.as_str()))?;
        // Many indexers count downloads: don't waste one while the client
        // can't take it.
        client.test().await?;
        let file = self.indexers.download(&r.link).await?;
        let added = client.add(&file, &r.title).await?;
        let now = unix_now();
        let (id, waiting) = {
            let mut conn = self.db.conn();
            let tx = conn.transaction()?;
            // The same thing may be on its way already (a season pack, found
            // again for one more episode).
            let same: Vec<(i64, i64, DownloadState, bool)> = tx
                .prepare(
                    "SELECT id, title_id, state, ours FROM downloads WHERE client = ?
                     AND client_ref = ? AND state IN ('active', 'importing', 'seeding')",
                )?
                .query_map(params![client.id(), added.id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            let running = same
                .iter()
                .find(|s| s.1 == t.id && s.2 == DownloadState::Active);
            let id = match running {
                Some(s) => s.0,
                None => {
                    let ours = !added.existed || same.iter().any(|s| s.3);
                    tx.execute(
                        "INSERT INTO downloads (title_id, protocol, client, client_ref, release,
                           release_key, indexer, size, state, added, moved, ours)
                         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'active', ?, ?, ?)",
                        params![
                            t.id,
                            r.protocol,
                            client.id(),
                            added.id,
                            r.title,
                            r.key(),
                            r.indexer,
                            r.size,
                            now,
                            now,
                            ours
                        ],
                    )?;
                    tx.last_insert_rowid()
                }
            };
            // Someone may have changed their mind while we searched.
            let which = if by_hand {
                "local NOT IN ('downloaded', 'processing')"
            } else {
                "local = 'wanted' AND storage = 'local'"
            };
            for item in &covers {
                tx.execute(
                    &format!(
                        "UPDATE items SET storage = 'local', local = 'downloading',
                           download_id = ?, progress = 0, local_error = NULL, local_stage = NULL
                         WHERE id = ? AND {which}"
                    ),
                    params![id, item],
                )?;
            }
            let waiting: i64 = tx.query_row(
                "SELECT COUNT(*) FROM items WHERE download_id = ?",
                [id],
                |r| r.get(0),
            )?;
            tx.commit()?;
            (id, waiting)
        };
        if waiting == 0 {
            self.end_unwanted(id).await?;
            bail!("nothing waits for it any more");
        }
        let text = format!("downloading {} from {}", r.title, r.indexer);
        info!("{}: {text}", t.label());
        self.db.event(
            "grabbed",
            None,
            Some(t.id),
            &format!("{}: {text}", t.label()),
        );
        self.wake.downloads.notify_one();
        Ok(id)
    }

    /// Get a release picked by hand, whatever its flaws.
    pub(super) async fn grab_by_hand(&self, t: &Title, j: &Judged) -> Result<i64> {
        for id in &j.covers {
            let i = self.db.item(*id)?.ok_or_else(|| not_found("item"))?;
            if matches!(i.local, Local::Downloaded | Local::Processing) {
                return Err(conflict("it is being converted right now"));
            }
        }
        let olds: Vec<i64> = self.db.list(
            "SELECT DISTINCT download_id FROM items WHERE title_id = ? AND local = 'downloading'
             AND download_id IS NOT NULL",
            [t.id],
            |r| r.get(0),
        )?;
        let id = self.grab(t, j, true).await?;
        // Replaced downloads nothing waits for any more.
        for old in olds {
            self.end_unwanted(old).await?;
        }
        Ok(id)
    }

    // -------------------------------------------------------------- following

    async fn check_downloads(self: &Arc<Self>) -> Result<()> {
        for d in self
            .db
            .downloads("WHERE state IN ('active', 'importing', 'seeding')", [])?
        {
            let r = match (d.state, d.protocol) {
                (DownloadState::Active, Protocol::Online) => {
                    self.resume_copy(d.id);
                    Ok(())
                }
                (DownloadState::Active, _) => self.follow(&d).await,
                (DownloadState::Importing, _) => self.finish(&d).await,
                _ => self.follow_seeding(&d).await,
            };
            if let Err(e) = r {
                let e = format!("{e:#}");
                if d.error.as_deref() != Some(&e) {
                    warn!("download {}: {e}", d.release);
                }
                // While its client can't be asked, it doesn't stall.
                self.db.exec(
                    "UPDATE downloads SET error = ?, moved = ? WHERE id = ?",
                    params![e, unix_now(), d.id],
                )?;
            }
        }
        Ok(())
    }

    async fn follow(&self, d: &Download) -> Result<()> {
        let client = d.client.as_deref().and_then(|c| self.client_by_id(c));
        let (Some(client), Some(id)) = (client, &d.client_ref) else {
            return self
                .fail_download(d, "its download client was removed", false)
                .await;
        };
        // Unreachable: it may be restarting. Wait.
        let status = client.status(id).await?;
        let now = unix_now();
        match status {
            Status::Gone => {
                self.db.exec(
                    "UPDATE downloads SET misses = misses + 1 WHERE id = ?",
                    [d.id],
                )?;
                if d.misses + 1 >= MAX_MISSES {
                    self.fail_download(d, "it was removed from the download client", true)
                        .await?;
                }
            }
            Status::Failed(e) => self.fail_download(d, &e, true).await?,
            // Another release wouldn't do any better: wait for someone to
            // sort it out.
            Status::Stuck(e) => bail!(e),
            Status::Active { progress, waiting } => {
                let moved = waiting || (progress - d.progress).abs() > 1e-6;
                self.db.exec(
                    "UPDATE downloads SET progress = ?, misses = 0, error = NULL,
                       moved = CASE WHEN ? THEN ? ELSE moved END WHERE id = ?",
                    params![progress, moved, now, d.id],
                )?;
                self.db.exec(
                    "UPDATE items SET progress = ? WHERE download_id = ? AND local = 'downloading'",
                    params![progress, d.id],
                )?;
                let hours = u64::from(self.settings().downloads.stalled_hours);
                if hours > 0 && !moved && now.saturating_sub(d.moved) > hours * 3600 {
                    self.fail_download(d, &format!("no progress for {hours} hours"), true)
                        .await?;
                }
            }
            Status::Complete { path, .. } => self.completed(d, &path).await?,
        }
        Ok(())
    }

    /// A download is there: match its files to the items it was for.
    async fn completed(&self, d: &Download, path: &Path) -> Result<()> {
        let files = files_under(path).with_context(|| {
            format!(
                "can't read the finished download at {} (does the client need a path mapping?)",
                path.display()
            )
        })?;
        let Some(t) = self.db.title(d.title_id)? else {
            return self.end_download(d, "its title was deleted", true).await;
        };
        let items = self.db.items(
            "WHERE download_id = ? AND local = 'downloading' ORDER BY season, episode",
            [d.id],
        )?;
        let matched = match_files(&files, t.kind, &items, &d.release);
        if matched.is_empty() {
            let why = if files.iter().any(|(p, _)| is_video(p)) {
                "it doesn't hold the right episodes"
            } else {
                "there is no video in it"
            };
            return self.fail_download(d, why, true).await;
        }
        for i in &items {
            match matched.iter().find(|(id, _)| *id == i.id) {
                Some((_, file)) => {
                    self.db.exec(
                        "UPDATE items SET local = 'downloaded', source_path = ?, progress = 0,
                           local_error = NULL, local_tries = 0, local_next = 0 WHERE id = ?",
                        params![file.to_string_lossy(), i.id],
                    )?;
                }
                None => {
                    self.db.exec(
                        &format!(
                            "UPDATE items SET local = {BACK_TO}, download_id = NULL, local_next = 0,
                               local_error = 'the season pack lacked it' WHERE id = ?"
                        ),
                        [i.id],
                    )?;
                }
            }
        }
        self.db.exec(
            "UPDATE downloads SET state = 'importing', progress = 1, error = NULL WHERE id = ?",
            [d.id],
        )?;
        info!("{}: downloaded {}", t.label(), d.release);
        self.wake.process.notify_one();
        self.wake.acquire.notify_one();
        Ok(())
    }

    /// Once nothing is left to convert, let go of the download.
    async fn finish(&self, d: &Download) -> Result<()> {
        let left = self
            .db
            .count("SELECT COUNT(*) FROM items WHERE download_id = ? AND local IN ('downloaded', 'processing')", [d.id])?;
        if left > 0 {
            return Ok(());
        }
        let imported = self
            .db
            .count("SELECT COUNT(*) FROM items WHERE download_id = ?", [d.id])?;
        if imported == 0 {
            // Every file turned out to be bad; they are wanted again.
            return self.end_download(d, "couldn't be imported", true).await;
        }
        let after = self.settings().downloads.remove_after;
        match (d.protocol, after) {
            (Protocol::Torrent, RemoveAfter::Seeded) if d.ours => {
                self.db.exec(
                    "UPDATE downloads SET state = 'seeding' WHERE id = ?",
                    [d.id],
                )?;
            }
            (Protocol::Torrent, RemoveAfter::Never) => self.close_download(d, None)?,
            _ => {
                self.remove_files(d).await;
                self.close_download(d, None)?;
            }
        }
        Ok(())
    }

    /// Remove an imported torrent once it has seeded enough.
    async fn follow_seeding(&self, d: &Download) -> Result<()> {
        let client = d.client.as_deref().and_then(|c| self.client_by_id(c));
        let (Some(client), Some(id)) = (client, &d.client_ref) else {
            return self.close_download(d, None);
        };
        match client.status(id).await? {
            Status::Complete { seeding: true, .. } | Status::Active { .. } => Ok(()),
            Status::Gone => self.close_download(d, None),
            _ => {
                if !self.others_use(d)? {
                    client.remove(id).await?;
                }
                self.close_download(d, None)
            }
        }
    }

    fn close_download(&self, d: &Download, error: Option<&str>) -> Result<()> {
        let state = match error {
            Some(_) => DownloadState::Failed,
            None => DownloadState::Done,
        };
        self.db.exec(
            "UPDATE downloads SET state = ?, error = ?, finished = ? WHERE id = ?",
            params![state, error, unix_now(), d.id],
        )?;
        Ok(())
    }

    /// Whether another unfinished download is the same one in the client.
    fn others_use(&self, d: &Download) -> Result<bool> {
        Ok(self.db.count(
            "SELECT COUNT(*) FROM downloads WHERE client = ? AND client_ref = ? AND id <> ?
             AND state IN ('active', 'importing', 'seeding')",
            params![d.client, d.client_ref, d.id],
        )? > 0)
    }

    /// Whether the client still has a download.
    pub(super) async fn has_download(&self, d: &Download) -> Result<bool> {
        let client = d.client.as_deref().and_then(|c| self.client_by_id(c));
        let (Some(client), Some(id)) = (client, &d.client_ref) else {
            return Ok(false);
        };
        Ok(!matches!(
            client.status(id).await?,
            Status::Gone | Status::Failed(_)
        ))
    }

    /// Delete a download's files, through its client if it has one. Not
    /// those of a torrent that was there before we asked for it.
    async fn remove_files(&self, d: &Download) {
        if d.protocol == Protocol::Online {
            let _ = tokio::fs::remove_dir_all(self.copy_dir(d.id)).await;
            return;
        }
        if !d.ours || self.others_use(d).unwrap_or(true) {
            return;
        }
        let client = d.client.as_deref().and_then(|c| self.client_by_id(c));
        if let (Some(c), Some(id)) = (client, &d.client_ref)
            && let Err(e) = c.remove(id).await
        {
            warn!("removing {} from {}: {e:#}", d.release, c.name());
        }
    }

    /// Stop a download. Items still waiting for it are wanted again.
    pub(super) async fn end_download(&self, d: &Download, why: &str, remove: bool) -> Result<()> {
        self.db.exec(
            &format!(
                "UPDATE items SET local = {BACK_TO}, download_id = NULL, source_path = NULL,
                   progress = 0, local_next = ?, local_error = ?
                 WHERE download_id = ? AND local IN ('downloading', 'downloaded')"
            ),
            params![unix_now() + 30, format!("{}: {why}", d.release), d.id],
        )?;
        self.close_download(d, Some(why))?;
        if remove {
            self.remove_files(d).await;
        }
        self.wake.acquire.notify_one();
        Ok(())
    }

    /// Stop a download if no item waits for it any more.
    pub(super) async fn end_unwanted(&self, id: i64) -> Result<()> {
        let waiting = self
            .db
            .count("SELECT COUNT(*) FROM items WHERE download_id = ?", [id])?;
        match self.db.download(id)? {
            Some(d)
                if waiting == 0
                    && matches!(d.state, DownloadState::Active | DownloadState::Importing) =>
            {
                self.end_download(&d, "nothing waits for it any more", true)
                    .await
            }
            _ => Ok(()),
        }
    }

    /// A download failed: never take that release again, look for another.
    pub(super) async fn fail_download(&self, d: &Download, why: &str, block: bool) -> Result<()> {
        warn!("download {} failed: {why}", d.release);
        self.db.event(
            "download_failed",
            None,
            Some(d.title_id),
            &format!("{}: {why}", d.release),
        );
        let failures = self.db.count(
            "SELECT COUNT(*) FROM downloads WHERE title_id = ? AND state = 'failed'
             AND protocol <> 'online' AND finished > ? AND error <> ?",
            params![d.title_id, unix_now().saturating_sub(86_400), CANCELLED],
        )?;
        let by_hand = why == CANCELLED;
        if block && d.protocol != Protocol::Online && (by_hand || failures < MANY_FAILURES) {
            self.block(d.title_id, &d.release, &d.release_key, why)?;
        }
        let waiting = self
            .db
            .items("WHERE download_id = ? AND local = 'downloading'", [d.id])?;
        self.end_download(d, why, true).await?;
        if failures >= MANY_FAILURES && !by_hand {
            let next = unix_now() + backoff(900, (failures - MANY_FAILURES) as u32);
            for i in waiting {
                self.db.exec(
                    "UPDATE items SET local_next = MAX(local_next, ?) WHERE id = ? AND local = 'wanted'",
                    params![next, i.id],
                )?;
            }
        }
        Ok(())
    }

    pub(super) fn block(&self, title: i64, release: &str, key: &str, why: &str) -> Result<()> {
        self.db.exec(
            "INSERT INTO blocklist (title_id, release, release_key, reason, at)
             SELECT id, ?, ?, ?, ? FROM titles WHERE id = ?",
            params![release, key, why, unix_now(), title],
        )?;
        Ok(())
    }

    /// Cancel a download by hand, for good if `block`.
    pub(super) async fn cancel_download(&self, id: i64, block: bool) -> Result<()> {
        let d = self.db.download(id)?.ok_or_else(|| not_found("download"))?;
        if d.state != DownloadState::Active {
            return Err(bad("only running downloads can be cancelled"));
        }
        if block {
            return self.fail_download(&d, CANCELLED, true).await;
        }
        self.end_download(&d, CANCELLED, true).await
    }

    // ----------------------------------------------------- saving the stream

    fn copy_dir(&self, download: i64) -> PathBuf {
        self.work_dir.join("online").join(download.to_string())
    }

    /// Get an item by saving its online stream.
    pub(super) fn save_stream(&self, t: &Title, i: &Item) -> Result<()> {
        let f = i.online_file.as_ref().context("there is no stream")?;
        let name = super::library::stem(t, &[i]);
        let now = unix_now();
        let id = {
            let conn = self.db.conn();
            conn.execute(
                "INSERT INTO downloads (title_id, protocol, release, release_key, indexer, size,
                   state, added, moved) VALUES (?, 'online', ?, ?, ?, ?, 'active', ?, ?)",
                params![
                    t.id,
                    name,
                    release_key(Protocol::Online, &name),
                    f.label,
                    f.size,
                    now,
                    now
                ],
            )?;
            conn.last_insert_rowid()
        };
        self.db.exec(
            "UPDATE items SET local = 'downloading', download_id = ?, progress = 0,
               local_error = NULL WHERE id = ? AND local = 'wanted'",
            params![id, i.id],
        )?;
        info!("{}: saving the online stream ({})", t.label(), f.label);
        self.wake.downloads.notify_one();
        Ok(())
    }

    /// Make sure a stream being saved has a task doing it.
    fn resume_copy(self: &Arc<Self>, id: i64) {
        // Two at once are enough to keep a line busy.
        if self.busy.copy.lock().unwrap().len() >= 2 {
            return;
        }
        if self.busy.copy.lock().unwrap().contains(&id) {
            return;
        }
        let m = self.clone();
        tokio::spawn(async move {
            let Some(_claim) = Claimed::new(&m.busy.copy, id) else {
                return;
            };
            let Ok(Some(d)) = m.db.download(id) else {
                return;
            };
            let r = match m.copy_stream(&d).await {
                Ok(Some(file)) => m.completed(&d, &file).await,
                // Cancelled.
                Ok(None) => Ok(()),
                Err(e) => m.copy_failed(&d, &format!("{e:#}")).await,
            };
            if let Err(e) = r {
                warn!("saving {}: {e:#}", d.release);
            }
        });
    }

    async fn copy_failed(&self, d: &Download, why: &str) -> Result<()> {
        let items = self.db.items("WHERE download_id = ?", [d.id])?;
        self.fail_download(d, why, false).await?;
        for i in items {
            // The stream has a problem: probe it again, and take a break.
            self.db.exec(
                "UPDATE items SET online_next = 0, local_tries = local_tries + 1, local_next = ?
                 WHERE id = ?",
                params![unix_now() + backoff(900, i.local_tries), i.id],
            )?;
        }
        self.wake.online.notify_one();
        Ok(())
    }

    /// Copy a stream to a file, continuing where it stopped before.
    async fn copy_stream(&self, d: &Download) -> Result<Option<PathBuf>> {
        let i = self
            .db
            .items("WHERE download_id = ? LIMIT 1", [d.id])?
            .pop()
            .context("nothing waits for it")?;
        let f = i.online_file.as_ref().context("its stream is gone")?;
        let entry = self.entry(i.id).context("its stream isn't mounted")?;
        let free = free_space(&self.work_dir)?;
        if free < f.size {
            bail!("not enough space: {:.1} GB free", free as f64 / 1e9);
        }
        let dir = self.copy_dir(d.id);
        tokio::fs::create_dir_all(&dir).await?;
        // Named after the probe: another stream starts another file.
        let part = dir.join(format!("{}.part", f.checked));
        let mut file = tokio::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&part)
            .await?;
        // Whole chunks only.
        let mut at = file.metadata().await?.len() / COPY_CHUNK * COPY_CHUNK;
        file.set_len(at).await?;
        let reader = &self.host.reader;
        let mut chunks = futures::stream::iter((at..f.size).step_by(COPY_CHUNK as usize))
            .map(|from| {
                let entry = entry.clone();
                async move { reader.read(&entry, from, COPY_CHUNK as u32).await }
            })
            .buffered(3);
        let mut reported = tokio::time::Instant::now();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk?;
            file.write_all(&chunk).await?;
            at += chunk.len() as u64;
            if reported.elapsed() > Duration::from_secs(2) {
                reported = tokio::time::Instant::now();
                let progress = at as f64 / f.size as f64;
                let alive = self.db.exec(
                    "UPDATE downloads SET progress = ?, moved = ? WHERE id = ? AND state = 'active'",
                    params![progress, unix_now(), d.id],
                )?;
                if alive == 0 {
                    drop(file);
                    let _ = tokio::fs::remove_dir_all(&dir).await;
                    return Ok(None);
                }
                self.db.exec(
                    "UPDATE items SET progress = ? WHERE download_id = ? AND local = 'downloading'",
                    params![progress, d.id],
                )?;
            }
        }
        file.sync_all().await?;
        if at != f.size {
            bail!("got {at} of {} bytes", f.size);
        }
        let done = dir.join(format!("{}.{}", d.release, f.ext));
        tokio::fs::rename(&part, &done).await?;
        Ok(Some(done))
    }
}

/// Which file holds which item.
fn match_files(
    files: &[(PathBuf, u64)],
    kind: Kind,
    items: &[Item],
    release: &str,
) -> Vec<(i64, PathBuf)> {
    let mut videos: Vec<&(PathBuf, u64)> = files.iter().filter(|(p, _)| is_video(p)).collect();
    // Samples and extras, unless that is all there is.
    let is_extra = |p: &Path| {
        let name = p
            .file_stem()
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let folder = p
            .parent()
            .and_then(Path::file_name)
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        name.split(|c: char| !c.is_alphanumeric())
            .any(|w| w == "sample")
            || ["sample", "extras", "featurettes", "bonus", "trailers"].contains(&folder.as_str())
    };
    if videos.iter().any(|(p, _)| !is_extra(p)) {
        videos.retain(|(p, _)| !is_extra(p));
    }
    let biggest = videos.iter().max_by_key(|(_, size)| *size);
    let single = release::parse(release);
    match (kind, items, biggest) {
        (_, _, None) => Vec::new(),
        (Kind::Movie, [i, ..], Some((p, _))) => vec![(i.id, p.clone())],
        // One episode was asked for, and one is there, however it is named.
        (Kind::Tv, _, Some((p, _))) if videos.len() == 1 && !single.episodes.is_empty() => items
            .iter()
            .filter(|i| release::matches(&single, kind, i))
            .map(|i| (i.id, p.clone()))
            .collect(),
        (Kind::Tv, [i], Some((p, _))) if videos.len() == 1 && single.date.is_some() => {
            vec![(i.id, p.clone())]
        }
        _ => items
            .iter()
            .filter_map(|i| {
                videos
                    .iter()
                    .filter(|(p, _)| {
                        let name = p.file_name().map(|n| n.to_string_lossy().into_owned());
                        let parsed = release::parse(&name.unwrap_or_default());
                        // Whole seasons aren't files.
                        (!parsed.episodes.is_empty() || parsed.date.is_some())
                            && release::matches(&parsed, kind, i)
                    })
                    .max_by_key(|(_, size)| *size)
                    .map(|(p, _)| (i.id, p.clone()))
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::release::tests::item;

    fn files(names: &[(&str, u64)]) -> Vec<(PathBuf, u64)> {
        names.iter().map(|(n, s)| (PathBuf::from(n), *s)).collect()
    }

    #[test]
    fn matches_movies() {
        let f = files(&[
            ("/d/M.2001/Sample/m-sample.mkv", 900),
            ("/d/M.2001/M.2001.mkv", 500),
            ("/d/M.2001/extras/making of.mkv", 700),
            ("/d/M.2001/readme.nfo", 9999),
        ]);
        let got = match_files(&f, Kind::Movie, &[item(1, 0, 0)], "M.2001.1080p");
        assert_eq!(got, [(1, "/d/M.2001/M.2001.mkv".into())]);
        let f = files(&[("/d/setup.exe", 900)]);
        assert!(match_files(&f, Kind::Movie, &[item(1, 0, 0)], "M").is_empty());
        let f = files(&[("/d/The.Sampler.2001.mkv", 900), ("/d/b.mkv", 1)]);
        let got = match_files(&f, Kind::Movie, &[item(1, 0, 0)], "M");
        assert_eq!(got.len(), 1, "a title with `sample` in it");
    }

    #[test]
    fn matches_episodes() {
        let items = [item(1, 1, 1), item(2, 1, 2), item(3, 1, 3)];
        let f = files(&[
            ("/d/Show.S01/Show.S01E01E02.mkv", 5),
            ("/d/Show.S01/Show.S01E04.mkv", 5),
        ]);
        let got = match_files(&f, Kind::Tv, &items, "Show.S01.1080p");
        let double = PathBuf::from("/d/Show.S01/Show.S01E01E02.mkv");
        assert_eq!(got, [(1, double.clone()), (2, double)]);
        // An obfuscated name, but only one file.
        let f = files(&[("/d/abc123.mkv", 5)]);
        let got = match_files(&f, Kind::Tv, &items[1..2], "Show.S01E02.1080p");
        assert_eq!(got, [(2, "/d/abc123.mkv".into())]);
        assert!(match_files(&f, Kind::Tv, &items, "Show.S01.1080p").is_empty());
    }
}
