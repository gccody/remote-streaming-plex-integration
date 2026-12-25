//! Subtitles: from the video file itself, from files that came with it, and
//! from online providers. Always saved as UTF-8 SRT next to the video, which
//! every Plex client can show without transcoding.
//!
//! A provider is a module with a `search` (candidates with a score) and a
//! `fetch` (the file's bytes); adding one = a module and a line in
//! [`Providers::find`].

mod gestdown;
mod opensubtitles;
mod srt;
mod subdl;

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use regex::Regex;
use std::sync::LazyLock;
use tracing::{debug, warn};

use super::db::{Item, Title};
use super::lang;
use super::library::has_extension;
use super::media::{self, Info};
use super::release;
use super::settings;

/// What a subtitle is wanted for.
pub struct Wanted<'a> {
    pub title: &'a Title,
    pub item: &'a Item,
    pub lang: &'a str,
    /// The name of the release the video came from.
    pub release: Option<&'a str>,
    /// OpenSubtitles' hash of the video as downloaded.
    pub hash: Option<&'a str>,
    pub hearing_impaired: bool,
}

/// One subtitle a provider offers.
pub struct Candidate {
    pub score: i64,
    pub hearing_impaired: bool,
    /// What the provider's `fetch` needs.
    pub id: String,
}

impl Wanted<'_> {
    /// How well a subtitle made for `release` fits.
    fn score(&self, release: &str, hearing_impaired: bool, downloads: u64) -> i64 {
        let mut s = (downloads.max(1) as f64).log10() as i64 * 2;
        if hearing_impaired == self.hearing_impaired {
            s += 30;
        }
        if let Some(ours) = self.release {
            let (a, b) = (
                release::parse(ours),
                release::parse(&format!("x.{release}")),
            );
            // Same cut: same timing.
            if a.origin == b.origin && a.origin != release::Origin::Unknown {
                s += 50;
            }
            let group = |r: &str| {
                r.rsplit_once('-')
                    .map(|(_, g)| release::normalize(g))
                    .filter(|g| g.len() > 1)
            };
            if let Some(g) = group(ours)
                && release::normalize(release).contains(&g)
            {
                s += 100;
            }
            if release::normalize(ours) == release::normalize(release) {
                s += 200;
            }
        }
        s
    }
}

/// A subtitle ready to be put next to its video.
#[derive(Debug, Clone)]
pub struct Ready {
    pub lang: String,
    pub forced: bool,
    pub hearing_impaired: bool,
    pub source: String,
    pub text: String,
}

impl Ready {
    /// `Movie (2010)` -> `Movie (2010).en.sdh.srt`.
    pub fn file_name(&self, stem: &str) -> String {
        let mut s = format!("{stem}.{}", self.lang);
        if self.forced {
            s += ".forced";
        } else if self.hearing_impaired {
            s += ".sdh";
        }
        s + ".srt"
    }
}

pub struct Providers {
    client: reqwest::Client,
    opensubtitles: opensubtitles::Session,
}

impl Providers {
    pub fn new() -> Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder()
                .user_agent(concat!("plexstream v", env!("CARGO_PKG_VERSION")))
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(40))
                .build()?,
            opensubtitles: opensubtitles::Session::default(),
        })
    }

    /// The best subtitle online, or None. `duration` (seconds) weeds out
    /// ones for another cut.
    pub async fn find(
        &self,
        cfg: &settings::Subtitles,
        w: &Wanted<'_>,
        duration: f64,
    ) -> Option<Ready> {
        let mut found: Vec<(&'static str, Candidate)> = Vec::new();
        let mut add = |name: &'static str, r: Result<Vec<Candidate>>| match r {
            Ok(v) => {
                debug!("{name}: {} subtitles", v.len());
                found.extend(v.into_iter().map(|c| (name, c)));
            }
            Err(e) => warn!("subtitles from {name}: {e:#}"),
        };
        if cfg.opensubtitles.enabled {
            add(
                opensubtitles::NAME,
                opensubtitles::search(&self.client, &self.opensubtitles, &cfg.opensubtitles, w)
                    .await,
            );
        }
        if cfg.subdl.enabled {
            add(
                subdl::NAME,
                subdl::search(&self.client, &cfg.subdl, w).await,
            );
        }
        if cfg.gestdown.enabled {
            add(
                gestdown::NAME,
                gestdown::search(&self.client, &cfg.gestdown, w).await,
            );
        }
        found.sort_by_key(|(_, c)| std::cmp::Reverse(c.score));
        // Downloads are limited per day: don't burn through them.
        for (name, c) in found.into_iter().take(4) {
            let bytes = match name {
                opensubtitles::NAME => {
                    opensubtitles::fetch(
                        &self.client,
                        &self.opensubtitles,
                        &cfg.opensubtitles,
                        &c.id,
                    )
                    .await
                }
                subdl::NAME => subdl::fetch(&self.client, &cfg.subdl, &c.id, w).await,
                _ => gestdown::fetch(&self.client, &cfg.gestdown, &c.id).await,
            };
            match bytes.and_then(|b| srt::tidy(&b, w.lang, duration)) {
                Ok(text) => {
                    return Some(Ready {
                        lang: w.lang.into(),
                        forced: false,
                        hearing_impaired: c.hearing_impaired,
                        source: name.into(),
                        text,
                    });
                }
                Err(e) => warn!("a subtitle from {name}: {e:#}"),
            }
        }
        None
    }

    /// Check a provider's credentials.
    pub async fn test(&self, cfg: &settings::Subtitles, provider: &str) -> Result<String> {
        match provider {
            opensubtitles::NAME => {
                opensubtitles::test(&self.client, &self.opensubtitles, &cfg.opensubtitles).await
            }
            subdl::NAME => subdl::test(&self.client, &cfg.subdl).await,
            gestdown::NAME => gestdown::test(&self.client, &cfg.gestdown).await,
            _ => bail!("no such provider"),
        }
    }
}

/// Send, and turn anything but success into an error without the URL (it
/// can hold a key).
async fn send(req: reqwest::RequestBuilder) -> Result<reqwest::Response> {
    let r = req.send().await.map_err(reqwest::Error::without_url)?;
    let status = r.status();
    if !status.is_success() {
        let body = r.text().await.unwrap_or_default();
        let message = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| {
                v["message"]
                    .as_str()
                    .or_else(|| v["error"].as_str())
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        bail!("HTTP {status} {message}");
    }
    Ok(r)
}

/// Text subtitles inside the video, in the wanted languages. Forced ones
/// (for foreign dialogue only) are kept beside full ones.
pub async fn embedded(video: &Path, info: &Info, wanted: &[String], tmp: &Path) -> Vec<Ready> {
    let mut out: Vec<Ready> = Vec::new();
    for t in info.subtitles.iter().filter(|t| t.is_text()) {
        let Some(l) = t.lang.filter(|l| wanted.iter().any(|w| w == l)) else {
            continue;
        };
        if out.iter().any(|r| r.lang == l && r.forced == t.forced) {
            continue;
        }
        let file = tmp.join(format!("sub-{}.srt", t.index));
        let text = async {
            media::extract_subtitle(video, t.index, &file).await?;
            let bytes = tokio::fs::read(&file).await?;
            // Forced tracks have a handful of lines: no length checks.
            srt::tidy(&bytes, l, if t.forced { 0.0 } else { info.duration })
        }
        .await;
        let _ = tokio::fs::remove_file(&file).await;
        match text {
            Ok(text) => out.push(Ready {
                lang: l.into(),
                forced: t.forced,
                hearing_impaired: t.hearing_impaired,
                source: "embedded".into(),
                text,
            }),
            Err(e) => debug!("subtitle track {}: {e:#}", t.index),
        }
    }
    out
}

static NAME_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z]+(?:-[A-Za-z]{2})?").expect("valid regex"));

/// `.srt` files that came with the download. `video` is this item's file;
/// `matches` tells whether a path belongs to it when there are several.
pub async fn beside(
    files: &[(PathBuf, u64)],
    video: &Path,
    matches: impl Fn(&Path) -> bool,
    wanted: &[String],
    duration: f64,
) -> Vec<Ready> {
    let video_stem = video
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut out: Vec<Ready> = Vec::new();
    for (path, size) in files {
        if !has_extension(path, &["srt"]) || *size > 5_000_000 || !matches(path) {
            continue;
        }
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        // `Movie.en.srt`, `2_English.srt`, `Subs/English.srt`: what is left
        // after the video's own name.
        let rest = stem.strip_prefix(&video_stem).unwrap_or(&stem);
        let words: Vec<String> = NAME_WORD
            .find_iter(rest)
            .map(|m| m.as_str().to_lowercase())
            .collect();
        let tagged = words.iter().rev().find_map(|w| lang::code2(w));
        // `Movie.srt` without a tag: in the only wanted language, probably.
        let l = match (tagged, rest.is_empty(), wanted) {
            (Some(l), _, _) => l,
            (None, true, [only]) => only,
            _ => continue,
        };
        let forced = words.iter().any(|w| w == "forced");
        if !wanted.iter().any(|w| w == l) || out.iter().any(|r| r.lang == l && r.forced == forced) {
            continue;
        }
        let text = tokio::fs::read(path)
            .await
            .context("reading")
            .and_then(|b| srt::tidy(&b, l, if forced { 0.0 } else { duration }));
        match text {
            Ok(text) => out.push(Ready {
                lang: l.into(),
                forced,
                hearing_impaired: words.iter().any(|w| w == "sdh" || w == "cc"),
                source: "release".into(),
                text,
            }),
            Err(e) => debug!("{}: {e:#}", path.display()),
        }
    }
    out
}

/// OpenSubtitles' hash: size + the first and last 64 KiB as 64-bit words.
pub fn file_hash(path: &Path) -> Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    const BLOCK: usize = 65_536;
    let mut f = std::fs::File::open(path)?;
    let size = f.metadata()?.len();
    if size < 2 * BLOCK as u64 {
        bail!("too small to hash");
    }
    let mut buf = vec![0u8; BLOCK];
    let mut sum = size;
    for from in [SeekFrom::Start(0), SeekFrom::End(-(BLOCK as i64))] {
        f.seek(from)?;
        f.read_exact(&mut buf)?;
        for w in buf.as_chunks::<8>().0 {
            sum = sum.wrapping_add(u64::from_le_bytes(*w));
        }
    }
    Ok(format!("{sum:016x}"))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::manager::db::Kind;
    use crate::manager::release::tests::{item, title};

    pub fn with_wanted(kind: Kind, release: Option<&str>, f: impl FnOnce(&Wanted<'_>)) {
        let (t, i) = (title(kind, "Show", 2019), item(1, 1, 2));
        f(&Wanted {
            title: &t,
            item: &i,
            lang: "en",
            release,
            hash: None,
            hearing_impaired: false,
        });
    }

    #[test]
    fn prefers_the_same_release() {
        with_wanted(Kind::Tv, Some("Show.S01E02.1080p.BluRay.x264-GRP"), |w| {
            let same_group = w.score("BluRay.GRP", false, 1);
            let same_cut = w.score("Show.S01E02.720p.BluRay-OTHER", false, 1000);
            let other = w.score("HDTV-LOL", false, 100_000);
            assert!(same_group > same_cut && same_cut > other);
            assert!(w.score("HDTV-LOL", true, 1) < w.score("HDTV-LOL", false, 1));
        });
    }

    #[test]
    fn names() {
        let mut r = Ready {
            lang: "en".into(),
            forced: false,
            hearing_impaired: true,
            source: String::new(),
            text: String::new(),
        };
        assert_eq!(r.file_name("A (2001)"), "A (2001).en.sdh.srt");
        r.forced = true;
        assert_eq!(r.file_name("A"), "A.en.forced.srt");
    }

    #[tokio::test]
    async fn finds_files_beside_the_video() {
        let dir = std::env::temp_dir().join(format!("plexstream-subs-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Subs")).unwrap();
        let cue = |t: &str| format!("1\n00:00:01,000 --> 00:01:30,000\n{t}\n");
        for (n, t) in [
            ("Movie.mkv", String::new()),
            ("Subs/2_English.srt", cue("hello")),
            ("Subs/3_French.srt", cue("bonjour")),
            ("Subs/4_German.srt", cue("hallo")),
            ("Movie.srt", cue("untagged")),
        ] {
            std::fs::write(dir.join(n), t).unwrap();
        }
        let files = super::super::library::files_under(&dir).unwrap();
        let video = dir.join("Movie.mkv");
        let two = ["en".to_string(), "de".to_string()];
        let got = beside(&files, &video, |_| true, &two, 100.0).await;
        let mut langs: Vec<_> = got.iter().map(|r| r.lang.as_str()).collect();
        langs.sort_unstable();
        assert_eq!(langs, ["de", "en"]);
        let got = beside(
            &files,
            &video,
            |p| p.ends_with("Movie.srt"),
            &two[..1],
            100.0,
        )
        .await;
        assert!(got[0].text.contains("untagged"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hashes() {
        let p = std::env::temp_dir().join(format!("plexstream-hash-{}", std::process::id()));
        std::fs::write(&p, vec![0u8; 200_000]).unwrap();
        assert_eq!(file_hash(&p).unwrap(), format!("{:016x}", 200_000));
        std::fs::write(&p, b"small").unwrap();
        assert!(file_hash(&p).is_err());
        std::fs::remove_file(&p).unwrap();
    }
}
