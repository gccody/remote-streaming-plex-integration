//! Third stage: convert a downloaded file, add subtitles, and swap it in for
//! the online link. Also fetches subtitles that weren't available at first.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rusqlite::params;
use tokio::sync::Semaphore;
use tracing::{debug, info, warn};

use super::acquire::BACK_TO;
use super::db::{Download, Item, Local, Protocol, Storage, Subtitle, Title};
use super::library::files_under;
use super::subtitles::{self, Ready, Wanted};
use super::{Claimed, Manager, backoff, library, media};
use crate::catalog::unix_now;

/// Bad files in a row before an item needs someone to look at it.
const MAX_BAD: u32 = 5;
/// Don't swap a stream for its local file while someone watches it...
const WATCHING: u64 = 5 * 60;
/// ...but not longer than this.
const WAIT_FOR_VIEWERS: Duration = Duration::from_secs(6 * 3600);
/// First retry for missing subtitles.
const SUBS_RETRY: u64 = 6 * 3600;
/// Tries before giving up on them (about two weeks).
const SUBS_TRIES: u32 = 14;

pub async fn run(m: Arc<Manager>) {
    let running = Arc::new(Semaphore::new(16));
    loop {
        match m.process_due() {
            Ok(groups) => {
                let parallel = m.settings().transcode.parallel.clamp(1, 16) as usize;
                for g in groups {
                    if 16 - running.available_permits() >= parallel {
                        break;
                    }
                    let slot = running.clone().acquire_owned().await.expect("never closed");
                    let claims: Vec<i64> = g.iter().map(|i| i.id).collect();
                    m.busy.process.lock().unwrap().extend(&claims);
                    let m = m.clone();
                    tokio::spawn(async move {
                        m.process(g, slot).await;
                        {
                            let mut busy = m.busy.process.lock().unwrap();
                            for id in claims {
                                busy.remove(&id);
                            }
                        }
                        m.wake.process.notify_one();
                    });
                }
            }
            Err(e) => warn!("listing files to convert: {e:#}"),
        }
        tokio::select! {
            () = m.wake.process.notified() => {}
            () = tokio::time::sleep(Duration::from_secs(30)) => {}
        }
    }
}

/// Keep looking for subtitles that weren't there at first.
pub async fn subtitles(m: Arc<Manager>) {
    loop {
        if let Err(e) = m.missing_subtitles().await {
            warn!("looking for subtitles: {e:#}");
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

/// Why a file wasn't imported.
enum Failure {
    /// The file is no good: get another release.
    BadFile(anyhow::Error),
    /// Not the file's fault (disk full...): try the same file again later.
    Later(anyhow::Error),
    /// The download disappeared before we got to it: get it again.
    Gone,
}

type Outcome<T> = std::result::Result<T, Failure>;

trait Blame<T> {
    fn bad_file(self) -> Outcome<T>;
    fn later(self) -> Outcome<T>;
    /// The file's fault only if ffmpeg says so.
    fn by_kind(self) -> Outcome<T>;
}

impl<T> Blame<T> for Result<T> {
    fn bad_file(self) -> Outcome<T> {
        self.map_err(Failure::BadFile)
    }
    fn later(self) -> Outcome<T> {
        self.map_err(Failure::Later)
    }
    fn by_kind(self) -> Outcome<T> {
        self.map_err(|e| {
            if e.is::<media::Unreadable>() {
                Failure::BadFile(e)
            } else {
                Failure::Later(e)
            }
        })
    }
}

impl Manager {
    /// Downloaded items, grouped by file (a file can hold two episodes).
    fn process_due(&self) -> Result<Vec<Vec<Item>>> {
        let items = self.db.items(
            "WHERE local = 'downloaded' AND local_next <= ?
             ORDER BY source_path, title_id, season, episode",
            [unix_now()],
        )?;
        let mut groups = by_file(items);
        let busy = self.busy.process.lock().unwrap();
        // All of them or none: converting for one alone would take the file
        // away from the others.
        groups.retain(|g| !g.iter().any(|i| busy.contains(&i.id)));
        // The longest waiting first.
        groups.sort_by_key(|g| (g[0].download_id, g[0].season, g[0].episode));
        Ok(groups)
    }

    async fn process(&self, items: Vec<Item>, slot: tokio::sync::OwnedSemaphorePermit) {
        let Ok(Some(t)) = self.db.title(items[0].title_id) else {
            return;
        };
        let work = self.work_dir.join("convert").join(items[0].id.to_string());
        let result = self.import(&t, &items, &work, slot).await;
        let _ = tokio::fs::remove_dir_all(&work).await;
        let r = match result {
            Ok(()) => Ok(()),
            Err(Failure::Later(e)) => {
                let wait = backoff(900, items[0].local_tries);
                warn!("importing {}, again in {} min: {e:#}", t.label(), wait / 60);
                self.set_items(
                    &items,
                    "local = 'downloaded', local_stage = NULL, progress = 0,
                     local_tries = local_tries + 1, local_error = ?2, local_next = ?3",
                    &[&format!("{e:#}"), &(unix_now() + wait)],
                )
            }
            // Somebody deleted it from the library: it isn't saved any more.
            Err(Failure::Gone) if items[0].download_id.is_none() => self.set_items(
                &items,
                "local = 'wanted', local_stage = NULL, progress = 0, source_path = NULL,
                 library_path = NULL, local_media = NULL, subs = '[]', local_next = 0,
                 local_error = 'its file is gone'",
                &[],
            ),
            Err(Failure::Gone) => self.set_items(
                &items,
                &format!(
                    "local = {BACK_TO}, local_stage = NULL, progress = 0, download_id = NULL,
                     source_path = NULL, local_next = ?2,
                     local_error = 'the downloaded file is gone'"
                ),
                &[&(unix_now() + 60)],
            ),
            // Cancelled or deleted meanwhile, which took the file away.
            Err(_) if !self.still_processing(&items) => Ok(()),
            Err(Failure::BadFile(e)) => self.reject(&t, &items, &format!("{e:#}")),
        };
        if let Err(e) = r {
            warn!("importing {}: {e:#}", t.label());
        }
        self.wake.downloads.notify_one();
    }

    fn still_processing(&self, items: &[Item]) -> bool {
        items
            .iter()
            .any(|i| matches!(self.db.item(i.id), Ok(Some(i)) if i.local == Local::Processing))
    }

    /// Update items being processed; `?1` is the id. Nothing happens to one
    /// that was taken out of processing meanwhile.
    fn set_items(&self, items: &[Item], set: &str, values: &[&dyn rusqlite::ToSql]) -> Result<()> {
        for i in items {
            let mut p: Vec<&dyn rusqlite::ToSql> = vec![&i.id];
            p.extend(values);
            self.db.exec(
                &format!(
                    "UPDATE items SET {set} WHERE id = ?1 AND local IN ('downloaded', 'processing')"
                ),
                p.as_slice(),
            )?;
        }
        Ok(())
    }

    /// A file that can't be used: never again, and look for another.
    fn reject(&self, t: &Title, items: &[Item], why: &str) -> Result<()> {
        warn!("{}: rejecting the downloaded file: {why}", t.label());
        let download = match items[0].download_id {
            Some(d) => self.db.download(d)?,
            None => None,
        };
        if let Some(d) = &download
            && d.protocol != Protocol::Online
        {
            self.block(t.id, &d.release, &d.release_key, why)?;
        }
        let tries = items[0].bad_files + 1;
        let given_up = tries >= MAX_BAD;
        // The next best release right away; then it is less urgent.
        let pause = if tries == 1 {
            0
        } else {
            backoff(60, tries - 2)
        };
        self.set_items(
            items,
            &format!(
                "local = CASE WHEN local_media IS NULL AND ?2 THEN 'failed' ELSE {BACK_TO} END,
                 local_stage = NULL, local_error = ?3, bad_files = ?4, local_next = ?5,
                 progress = 0, download_id = NULL, source_path = NULL"
            ),
            &[&given_up, &why, &tries, &(unix_now() + pause)],
        )?;
        if given_up {
            self.announce(
                "failed",
                None,
                Some(t),
                &format!("gave up after {tries} bad downloads: {why}"),
            );
        } else {
            self.db.event(
                "import_failed",
                None,
                Some(t.id),
                &format!("{}: {why}", t.label()),
            );
        }
        self.wake.acquire.notify_one();
        Ok(())
    }

    fn stage(&self, items: &[Item], stage: &str) -> Result<()> {
        self.set_items(
            items,
            "local = 'processing', local_stage = ?2, local_error = NULL, progress = 0",
            &[&stage],
        )
    }

    async fn import(
        &self,
        t: &Title,
        items: &[Item],
        work: &Path,
        slot: tokio::sync::OwnedSemaphorePermit,
    ) -> Outcome<()> {
        let source = PathBuf::from(
            items[0]
                .source_path
                .as_deref()
                .context("no source file")
                .bad_file()?,
        );
        self.stage(items, "converting").later()?;
        self.library.check().later()?;
        let download = match items[0].download_id {
            Some(d) => self.db.download(d).later()?,
            None => None,
        };
        if !source.is_file() {
            // A disk that isn't mounted, or really gone?
            if match &download {
                Some(d) => self.has_download(d).await.later()?,
                None => false,
            } {
                return Err(Failure::Later(anyhow::anyhow!(
                    "can't find {}, though the download is there",
                    source.display()
                )));
            }
            return Err(Failure::Gone);
        }
        // Better now than after hours of converting.
        let refs: Vec<&Item> = items.iter().collect();
        let place = self.library.path(t, &refs, "mp4");
        let ours = self.owns(&place).later()?;
        self.library.check_free(&place, ours).later()?;
        self.library.check_writable(&place).later()?;
        let info = media::probe(&source).await.by_kind()?;
        check_length(t, items, &info).bad_file()?;
        self.check_space().later()?;
        for dir in [&self.work_dir, self.library.root()] {
            let free = library::free_space(dir).later()?;
            if free < info.size {
                return Err(Failure::Later(anyhow::anyhow!(
                    "not enough space in {}",
                    dir.display()
                )));
            }
        }
        tokio::fs::create_dir_all(work)
            .await
            .context("creating the work folder")
            .later()?;

        // Convert.
        let s = self.settings();
        let plan = media::plan(&info, &s.transcode, t.language.as_deref()).bad_file()?;
        info!("{}: {}", source.display(), plan.reason);
        let output = work.join("video.mp4");
        let made = {
            let shown = std::sync::Mutex::new(tokio::time::Instant::now());
            let progress = |p: f64| {
                let mut shown = shown.lock().unwrap();
                if shown.elapsed() > Duration::from_secs(2) {
                    *shown = tokio::time::Instant::now();
                    let _ = self.set_items(items, "progress = ?2", &[&p]);
                }
            };
            self.transcoder
                .run(&source, &output, &info, &plan, &s.transcode, progress)
                .await
        };
        let made = match made {
            Ok(m) => m,
            // A full disk looks like a broken file to ffmpeg.
            Err(e) => {
                self.check_space().later()?;
                return Err(e).by_kind();
            }
        };
        info!(
            "{}: {:.2} GB -> {:.2} GB",
            t.label(),
            info.size as f64 / 1e9,
            made.size as f64 / 1e9
        );

        // Subtitles.
        self.stage(items, "subtitles").later()?;
        let subs = self
            .gather_subtitles(t, items, &source, &info, download.as_ref(), work)
            .await;
        // Others may convert while this one waits for viewers.
        drop(slot);

        // Swap it in.
        self.wait_for_viewers(items).await.later()?;
        self.stage(items, "importing").later()?;
        // Converted again: subtitles that were there stay.
        let keep = download.is_none();
        self.swap_in(t, items, &output, &made, &subs, keep)
            .await
            .later()
    }

    async fn wait_for_viewers(&self, items: &[Item]) -> Result<()> {
        let start = tokio::time::Instant::now();
        let mut told = false;
        while start.elapsed() < WAIT_FOR_VIEWERS {
            let watched = items
                .iter()
                .filter_map(|i| self.entry(i.id))
                .any(|e| e.in_use(WATCHING));
            if !watched {
                break;
            }
            if !told {
                self.stage(items, "waiting until nobody watches the stream")?;
                told = true;
            }
            tokio::time::sleep(Duration::from_secs(15)).await;
        }
        Ok(())
    }

    async fn swap_in(
        &self,
        t: &Title,
        items: &[Item],
        video: &Path,
        made: &media::Info,
        subs: &[Ready],
        keep_subs: bool,
    ) -> Result<()> {
        // The slow part first, for as many items as there are now.
        let current = |db: &super::db::Db| -> Result<Vec<Item>> {
            let mut now = Vec::new();
            for i in items {
                now.extend(
                    db.item(i.id)?
                        .filter(|i| i.local == Local::Processing && i.storage == Storage::Local),
                );
            }
            Ok(now)
        };
        let refs: Vec<&Item> = items.iter().collect();
        let near = self.library.path(t, &refs, "mp4");
        let (from, library) = (video.to_path_buf(), self.library.clone());
        let staged = tokio::task::spawn_blocking(move || library.stage(&from, &near)).await??;

        let _shelf = self.shelf.lock().await;
        // Someone may have changed their mind during the conversion.
        let now = current(&self.db)?;
        // Not wanted any more: don't leave them in between.
        self.set_items(
            items,
            "local = CASE WHEN storage = 'online'
               THEN CASE WHEN local_media IS NULL THEN 'none' ELSE 'done' END ELSE local END",
            &[],
        )?;
        if now.is_empty() {
            let _ = std::fs::remove_file(&staged);
            return Ok(());
        }
        let refs: Vec<&Item> = now.iter().collect();
        let path = self.library.path(t, &refs, "mp4");
        let text = path.to_string_lossy().into_owned();

        // First the new file, then away with the old ones: there is always
        // something to play. (Same name: the rename replaces it.)
        let ours = self.owns(&path)?;
        self.library.check_free(&path, ours).inspect_err(|_| {
            let _ = std::fs::remove_file(&staged);
        })?;
        self.db.set_setting("placing", &text)?;
        self.library.commit(&staged, &path, ours)?;
        let stem = library::stem(t, &refs);
        let mut saved = Vec::new();
        if keep_subs {
            saved = self.keep_subtitles(&now[0], &path, &stem)?;
        }
        match self.save_subtitles(&path, &stem, subs, &now[0].subs) {
            Ok(s) => saved.extend(s),
            // The video counts; they are looked for again later.
            Err(e) => warn!("{}: saving subtitles: {e:#}", t.label()),
        }
        let missing = !self.missing_languages(&saved).is_empty();
        self.set_items(
            &now,
            "local = 'done', local_stage = NULL, local_error = NULL, local_tries = 0, bad_files = 0,
             progress = 1, source_path = NULL, library_path = ?2, subs = ?3, local_media = ?4,
             online = 'retired', online_file = NULL, online_error = NULL,
             subs_tries = 0, subs_next = ?5",
            &[
                &text,
                &serde_json::to_string(&saved)?,
                &serde_json::to_string(made)?,
                &if missing {
                    unix_now() + SUBS_RETRY
                } else {
                    i64::MAX as u64
                },
            ],
        )?;
        self.db
            .exec("DELETE FROM settings WHERE key = 'placing'", [])?;
        if let Err(e) = self.delete_unused(t.id, &refs, &[]) {
            // The new file is there, which is what counts.
            warn!("{}: clearing up the old file: {e:#}", t.label());
        }
        (self.host.publish)();
        self.wake.plex.notify_one();
        for i in &now {
            self.announce_ready(t, i, "local", "is saved on the server");
        }
        Ok(())
    }

    // -------------------------------------------------------------- subtitles

    fn missing_languages(&self, have: &[Subtitle]) -> Vec<String> {
        self.settings()
            .subtitles
            .languages
            .iter()
            .filter(|l| !have.iter().any(|s| s.lang == **l && !s.forced))
            .cloned()
            .collect()
    }

    /// From the file itself, then what came with it, then online.
    async fn gather_subtitles(
        &self,
        t: &Title,
        items: &[Item],
        source: &Path,
        info: &media::Info,
        download: Option<&Download>,
        work: &Path,
    ) -> Vec<Ready> {
        let cfg = &self.settings().subtitles;
        if cfg.languages.is_empty() {
            return Vec::new();
        }
        // Converting a library file again: what it has stays.
        let kept: &[Subtitle] = match download {
            None => &items[0].subs,
            Some(_) => &[],
        };
        let mut found = subtitles::embedded(source, info, &cfg.languages, work).await;
        found.retain(|f| {
            !kept
                .iter()
                .any(|k| k.lang == f.lang && k.forced == f.forced)
        });
        let lacks = |found: &[Ready]| -> Vec<String> {
            cfg.languages
                .iter()
                .filter(|l| {
                    !found.iter().any(|s| s.lang == **l && !s.forced)
                        && !kept.iter().any(|s| s.lang == **l && !s.forced)
                })
                .cloned()
                .collect()
        };

        // The rest of the download: for a pack, only this episode's files.
        let folder = source.parent().unwrap_or(source);
        let release = download.map(|d| d.release.as_str());
        let own_folder = download.is_some_and(|d| d.protocol != Protocol::Online)
            && folder
                .file_name()
                .zip(source.file_stem())
                .is_some_and(|(f, s)| {
                    let f = super::release::normalize(&f.to_string_lossy());
                    f == super::release::normalize(&s.to_string_lossy())
                        || Some(f) == release.map(super::release::normalize)
                });
        if own_folder && !lacks(&found).is_empty() {
            let files = files_under(folder).unwrap_or_default();
            let several = files.iter().filter(|(p, _)| library::is_video(p)).count() > 1;
            let stem = source.file_stem().unwrap_or_default().to_string_lossy();
            let belongs = |p: &Path| !several || p.to_string_lossy().contains(&*stem);
            found.extend(
                subtitles::beside(&files, source, belongs, &lacks(&found), info.duration).await,
            );
        }

        // Two episodes in one file have no matching subtitle online.
        if let [item] = items {
            let hash = subtitles::file_hash(source).ok();
            for l in lacks(&found) {
                let w = Wanted {
                    title: t,
                    item,
                    lang: &l,
                    release: release
                        .filter(|_| download.is_some_and(|d| d.protocol != Protocol::Online)),
                    hash: hash.as_deref(),
                    hearing_impaired: cfg.hearing_impaired,
                };
                found.extend(self.subtitles.find(cfg, &w, info.duration).await);
            }
        }
        let list: Vec<String> = found
            .iter()
            .map(|s| format!("{} ({})", s.lang, s.source))
            .collect();
        debug!("{}: subtitles: {}", t.label(), list.join(", "));
        found
    }

    /// Take an item's subtitle files along to its new video at `path`.
    fn keep_subtitles(&self, i: &Item, path: &Path, stem: &str) -> Result<Vec<Subtitle>> {
        let old = Path::new(i.library_path.as_deref().unwrap_or(""))
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy();
        let mut out = Vec::new();
        for s in &i.subs {
            let from = Path::new(&s.path);
            if !from.is_file() {
                continue;
            }
            let name = from.file_name().unwrap_or_default().to_string_lossy();
            // `Old.en.sdh.srt` -> `New.en.sdh.srt`
            let to = match name.strip_prefix(&*old) {
                Some(tags) => path.with_file_name(format!("{stem}{tags}")),
                None => path.with_file_name(&*name),
            };
            if to != from {
                // A copy: the old one may still be needed by another episode.
                if !to.exists() {
                    std::fs::copy(from, &to)
                        .with_context(|| format!("copying to {}", to.display()))?;
                }
            }
            out.push(Subtitle {
                path: to.to_string_lossy().into_owned(),
                ..s.clone()
            });
        }
        Ok(out)
    }

    /// Write subtitles next to the video at `path`. Files somebody else put
    /// there (not in `had`) are used instead of replaced.
    fn save_subtitles(
        &self,
        path: &Path,
        stem: &str,
        subs: &[Ready],
        had: &[Subtitle],
    ) -> Result<Vec<Subtitle>> {
        let dir = path.parent().context("no folder")?;
        let mut out = Vec::new();
        for s in subs {
            let to = dir.join(s.file_name(stem));
            let ours = had.iter().any(|h| Path::new(&h.path) == to);
            if to.exists() && !ours {
                out.push(Subtitle {
                    lang: s.lang.clone(),
                    forced: s.forced,
                    hearing_impaired: s.hearing_impaired,
                    source: "library".into(),
                    path: to.to_string_lossy().into_owned(),
                });
                continue;
            }
            let tmp = self
                .work_dir
                .join(format!("{}.srt", super::auth::random_hex(8)));
            std::fs::write(&tmp, &s.text).with_context(|| format!("writing {}", tmp.display()))?;
            let staged = self.library.stage(&tmp, &to)?;
            self.library.commit(&staged, &to, true)?;
            out.push(Subtitle {
                lang: s.lang.clone(),
                forced: s.forced,
                hearing_impaired: s.hearing_impaired,
                source: s.source.clone(),
                path: to.to_string_lossy().into_owned(),
            });
        }
        Ok(out)
    }

    /// Look again for subtitles that weren't there before.
    async fn missing_subtitles(&self) -> Result<()> {
        let cfg = &self.settings().subtitles;
        if cfg.languages.is_empty() {
            return Ok(());
        }
        let online = if cfg.for_online {
            "OR online = 'ready'"
        } else {
            ""
        };
        let due = self.db.items(
            &format!(
                "WHERE library_path IS NOT NULL AND subs_next <= ? AND subs_tries < ?
                 AND ((local = 'done' AND local_media IS NOT NULL) {online})
                 ORDER BY subs_next LIMIT 10"
            ),
            params![unix_now(), SUBS_TRIES],
        )?;
        for i in due {
            // One at a time, so a click and this loop don't both do it.
            if let Err(e) = self.fetch_subtitles(&i).await {
                warn!("subtitles for item {}: {e:#}", i.id);
            }
        }
        Ok(())
    }

    /// Fetch what subtitles an item in the library lacks. Returns how many
    /// were found.
    pub(super) async fn fetch_subtitles(&self, i: &Item) -> Result<usize> {
        let Some(_claim) = Claimed::new(&self.busy.process, i.id) else {
            bail!("it is being worked on right now");
        };
        let t = self.db.title(i.title_id)?.context("no title")?;
        let path = i.library_path.as_deref().context("not in the library")?;
        let missing = self.missing_languages(&i.subs);
        let s = self.settings();
        let duration = i
            .local_media
            .as_ref()
            .and_then(|m| m["duration"].as_f64())
            .unwrap_or(0.0);
        let mut found = Vec::new();
        for l in &missing {
            let w = Wanted {
                title: &t,
                item: i,
                lang: l,
                release: None,
                hash: None,
                hearing_impaired: s.subtitles.hearing_impaired,
            };
            found.extend(self.subtitles.find(&s.subtitles, &w, duration).await);
        }
        // It may have been replaced or removed while we looked.
        let _shelf = self.shelf.lock().await;
        let same = self
            .db
            .item(i.id)?
            .is_some_and(|n| n.library_path.as_deref() == Some(path));
        if !same {
            return Ok(0);
        }
        let stem = Path::new(path)
            .file_stem()
            .context("no name")?
            .to_string_lossy()
            .into_owned();
        let saved = self.save_subtitles(path.as_ref(), &stem, &found, &i.subs)?;
        let n = saved.len();
        let mut subs = i.subs.clone();
        subs.extend(saved);
        let next = if n == missing.len() {
            i64::MAX as u64
        } else {
            unix_now() + backoff(SUBS_RETRY, i.subs_tries)
        };
        self.db.exec(
            "UPDATE items SET subs = ?, subs_tries = subs_tries + 1, subs_next = ?
             WHERE library_path = ?",
            params![serde_json::to_string(&subs)?, next, path],
        )?;
        if n > 0 {
            info!("{}: {n} subtitles added", t.label());
            self.wake.plex.notify_one();
        }
        Ok(n)
    }
}

/// Group items by the file they come from: one can hold two episodes.
fn by_file(items: Vec<Item>) -> Vec<Vec<Item>> {
    let mut groups: Vec<Vec<Item>> = Vec::new();
    for i in items {
        match groups.last_mut() {
            Some(g)
                if i.source_path.is_some()
                    && (&g[0].source_path, g[0].title_id) == (&i.source_path, i.title_id) =>
            {
                g.push(i);
            }
            _ => groups.push(vec![i]),
        }
    }
    groups
}

/// Fakes, trailers and samples are much shorter than the real thing.
fn check_length(t: &Title, items: &[Item], info: &media::Info) -> Result<()> {
    let minutes: u32 = items
        .iter()
        .map(|i| i.runtime.or(t.runtime).unwrap_or(0))
        .sum();
    let have = info.duration / 60.0;
    if minutes > 0 && have < f64::from(minutes) * 0.6 {
        bail!("the file is {have:.0} min long, not about {minutes}");
    }
    Ok(())
}
