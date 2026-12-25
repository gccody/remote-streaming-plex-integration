//! Taking in files that are in the library folder but not in the database:
//! a library from before plexstream, or files copied there by hand. They
//! stay as they are, unless a conversion is asked for.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use anyhow::{Context, Result, bail};
use regex::Regex;
use rusqlite::params;
use tracing::warn;

use super::db::{Item, Kind, Local, Online, Storage, Subtitle};
use super::library::{MOVIES, SHOWS, files_under, is_video};
use super::release::{self, Parsed};
use super::titles::Adding;
use super::{Claimed, Manager, lang, media};

/// `{tmdb-1}`, `[tmdbid=1]`, `[tmdb-1]`: how Plex, Jellyfin and friends
/// write ids in folder names.
static TMDB_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)[\[{(]tmdb(?:id)?[-=](\d+)[\]})]").expect("valid regex"));

/// One title's files, by its folder.
struct Found {
    kind: Kind,
    name: String,
    files: Vec<PathBuf>,
}

pub async fn run(m: &Arc<Manager>, convert: bool) {
    let Some(_claim) = Claimed::new(&m.busy.adopt, 0) else {
        return;
    };
    let (mut taken, mut trouble) = (0, Vec::new());
    match m.strangers() {
        Ok(found) => {
            for f in found {
                match m.adopt(&f, convert).await {
                    Ok((n, skipped)) => {
                        taken += n;
                        trouble.extend(skipped);
                    }
                    Err(e) => trouble.push(format!("{}: {e:#}", f.name)),
                }
            }
        }
        Err(e) => trouble.push(format!("{e:#}")),
    }
    for t in &trouble {
        warn!("not taken in: {t}");
    }
    let mut text = format!("took in {taken} files from the library folder");
    if !trouble.is_empty() {
        let shown: Vec<&str> = trouble.iter().take(20).map(String::as_str).collect();
        text += &format!("; {} problems: {}", trouble.len(), shown.join("; "));
    }
    m.announce("adopted", None, None, &text);
    if taken > 0 {
        m.wake.plex.notify_one();
        m.wake.process.notify_one();
    }
}

impl Manager {
    /// Videos in the library folder the database doesn't know.
    fn strangers(&self) -> Result<Vec<Found>> {
        let known: HashSet<PathBuf> = self
            .db
            .list(
                "SELECT library_path FROM items WHERE library_path IS NOT NULL",
                [],
                |r| r.get::<_, String>(0),
            )?
            .into_iter()
            .map(PathBuf::from)
            .collect();
        let mut out: BTreeMap<(&str, String), Found> = BTreeMap::new();
        for (folder, kind) in [(MOVIES, Kind::Movie), (SHOWS, Kind::Tv)] {
            let root = self.library.root().join(folder);
            for (p, _) in files_under(&root).with_context(|| format!("reading {folder}"))? {
                let hidden = p
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with('.'));
                if hidden || !is_video(&p) || known.contains(&p) {
                    continue;
                }
                let name = p
                    .strip_prefix(&root)?
                    .components()
                    .next()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .unwrap_or_default();
                out.entry((folder, name.clone()))
                    .or_insert(Found {
                        kind,
                        name,
                        files: Vec::new(),
                    })
                    .files
                    .push(p);
            }
        }
        Ok(out.into_values().collect())
    }

    /// Take in the files of one title. Returns how many, and what was left.
    async fn adopt(&self, f: &Found, convert: bool) -> Result<(usize, Vec<String>)> {
        let tmdb = self.identify(f).await?;
        let mut skipped = Vec::new();
        // Which file holds which episodes.
        let mut files: Vec<(&PathBuf, Vec<(u32, u32)>)> = Vec::new();
        for p in &f.files {
            let numbers = match f.kind {
                Kind::Movie => vec![(0, 0)],
                Kind::Tv => {
                    let parsed = parse_file(p);
                    let season = parsed.seasons.first().copied().unwrap_or(0);
                    parsed.episodes.iter().map(|e| (season, *e)).collect()
                }
            };
            if numbers.is_empty() {
                skipped.push(format!("{}: which episode is it?", p.display()));
                continue;
            }
            files.push((p, numbers));
        }
        let mut seasons: Vec<u32> = files.iter().flat_map(|f| &f.1).map(|n| n.0).collect();
        seasons.sort_unstable();
        seasons.dedup();
        if seasons.is_empty() {
            return Ok((0, skipped));
        }

        let is_new = self.db.title_by_tmdb(f.kind, tmdb)?.is_none();
        let (d, mut episodes) = self.look_up(f.kind, tmdb, Some(&seasons)).await?;
        // Only what is there: missing episodes are nobody's wish.
        episodes.retain(|e| files.iter().any(|f| f.1.contains(&(e.season, e.episode))));
        // Without a stream: its link could end up in the file's place.
        let how = Adding {
            storage: Storage::Online,
            all_seasons: false,
            online: Online::Retired,
            only: None,
        };
        let t = self.upsert(&d, &episodes, &how)?;
        if is_new {
            self.db.exec(
                "UPDATE titles SET storage = 'local', monitored = 0 WHERE id = ?",
                [t.id],
            )?;
        }
        let items = self.db.title_items(t.id)?;
        let mut taken = 0;
        for (path, numbers) in files {
            let of: Vec<&Item> = items
                .iter()
                .filter(|i| numbers.contains(&(i.season, i.episode)))
                .collect();
            let r = if of.is_empty() {
                Err(anyhow::anyhow!("{} has no such episode", t.label()))
            } else {
                self.adopt_file(path, &of, convert).await
            };
            match r {
                Ok(()) => taken += 1,
                Err(e) => skipped.push(format!("{}: {e:#}", path.display())),
            }
        }
        // Items made for files that turned out to be no good.
        self.db.exec(
            "DELETE FROM items WHERE title_id = ? AND online = 'retired' AND storage = 'online'
             AND local = 'none' AND library_path IS NULL",
            [t.id],
        )?;
        if is_new && self.db.title_items(t.id)?.is_empty() {
            self.db.exec("DELETE FROM titles WHERE id = ?", [t.id])?;
        }
        (self.host.publish)();
        Ok((taken, skipped))
    }

    async fn adopt_file(&self, path: &Path, items: &[&Item], convert: bool) -> Result<()> {
        let info = media::probe(path).await?;
        if info.video.is_none() {
            bail!("no video in it");
        }
        let _shelf = self.shelf.lock().await;
        let mut downloads = HashSet::new();
        for i in items {
            let now = self.db.item(i.id)?.context("it was deleted")?;
            downloads.extend(now.download_id);
            let converting =
                now.local == Local::Processing || self.busy.process.lock().unwrap().contains(&i.id);
            if now.has_file() || converting {
                bail!("there is another file of it already");
            }
        }
        let subs = serde_json::to_string(&subtitles_of(path))?;
        let text = path.to_string_lossy();
        for i in items {
            let (local, source) = if convert {
                ("downloaded", Some(&text))
            } else {
                ("done", None)
            };
            self.db.exec(
                "UPDATE items SET storage = 'local', local = ?, source_path = ?, library_path = ?,
                   local_media = ?, subs = ?, subs_next = 0, subs_tries = 0, progress = 1,
                   download_id = NULL, local_error = NULL, local_next = 0,
                   online = ?, online_file = NULL, online_error = NULL
                 WHERE id = ?",
                params![
                    local,
                    source,
                    text,
                    serde_json::to_string(&info)?,
                    subs,
                    Online::Retired,
                    i.id
                ],
            )?;
        }
        // Nobody waits for these any more.
        for id in downloads {
            self.end_unwanted(id).await?;
        }
        // Links to the streams.
        if let Some(i) = items.first() {
            self.delete_unused(i.title_id, items, &[])?;
        }
        Ok(())
    }

    /// The TMDB id a folder names, or that of the title it is named after.
    async fn identify(&self, f: &Found) -> Result<u64> {
        let file = f.files[0].file_name().unwrap_or_default().to_string_lossy();
        for s in [&*f.name, &*file] {
            if let Some(c) = TMDB_ID.captures(s) {
                return Ok(c[1].parse()?);
            }
        }
        let stem = Path::new(&f.name).with_extension("");
        let parsed = if f.files[0].ends_with(&f.name) {
            // A file right in `Movies`.
            release::parse(&stem.to_string_lossy())
        } else {
            release::parse(&f.name)
        };
        if parsed.title.is_empty() {
            bail!("no title in its name");
        }
        let cfg = &self.settings().metadata;
        let page = self.meta.search(cfg, &parsed.title, 1).await?;
        let name = release::normalize(&parsed.title);
        page.results
            .iter()
            .find(|c| {
                c.kind == f.kind
                    && release::normalize(&c.name) == name
                    && match (c.year, parsed.year) {
                        (Some(a), Some(b)) => a.abs_diff(b) <= 1,
                        _ => true,
                    }
            })
            .map(|c| c.tmdb)
            .context("no title with this name found; add {tmdb-ID} to its folder's name")
    }
}

fn parse_file(p: &Path) -> Parsed {
    release::parse(&p.file_stem().unwrap_or_default().to_string_lossy())
}

/// `Video.en.srt`, `Video.en.forced.srt`... next to a video.
fn subtitles_of(video: &Path) -> Vec<Subtitle> {
    let (Some(dir), Some(stem)) = (video.parent(), video.file_stem()) else {
        return Vec::new();
    };
    let stem = format!("{}.", stem.to_string_lossy());
    let mut out: Vec<Subtitle> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let tags = name.strip_prefix(&stem)?.strip_suffix(".srt")?;
            let mut tags = tags.split('.');
            let lang = lang::code2(tags.next()?)?;
            let flags: Vec<String> = tags.map(str::to_lowercase).collect();
            Some(Subtitle {
                lang: lang.into(),
                forced: flags.iter().any(|f| f == "forced"),
                hearing_impaired: flags.iter().any(|f| f == "sdh" || f == "cc" || f == "hi"),
                source: "library".into(),
                path: e.path().to_string_lossy().into_owned(),
            })
        })
        .collect();
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_ids() {
        for s in ["A (2001) {tmdb-12}", "A [tmdbid=12]", "A (2001) [tmdb-12]"] {
            assert_eq!(&TMDB_ID.captures(s).unwrap()[1], "12");
        }
        assert!(TMDB_ID.captures("A {tvdb-12}").is_none());
    }

    #[test]
    fn finds_subtitles() {
        let dir = std::env::temp_dir().join(format!("plexstream-adopt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for n in ["A.mkv", "A.en.srt", "A.de.forced.srt", "A.srt", "AB.en.srt"] {
            std::fs::write(dir.join(n), "").unwrap();
        }
        let got = subtitles_of(&dir.join("A.mkv"));
        std::fs::remove_dir_all(&dir).unwrap();
        let got: Vec<_> = got.iter().map(|s| (s.lang.as_str(), s.forced)).collect();
        assert_eq!(got, [("de", true), ("en", false)]);
    }
}
