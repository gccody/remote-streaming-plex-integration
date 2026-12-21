//! Turning scraped names into Plex-friendly paths.
//!
//! Plex matches by folder and file name, so every item ends up as either
//! `Movies/Title (Year)/Title (Year).ext` or
//! `TV Shows/Show/Season 01/Show - s01e02.ext`.

use std::path::PathBuf;
use std::sync::LazyLock;

use regex::Regex;

use crate::config::KindHint;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Media {
    Movie {
        title: String,
        year: Option<u16>,
    },
    Episode {
        show: String,
        season: u32,
        episode: u32,
    },
}

static EPISODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(.*?)[\s._\-\[(]*\bs(\d{1,2})[\s._\-]*e(\d{1,3})\b").unwrap()
});
static EPISODE_X: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(.*?)[\s._\-\[(]*\b(\d{1,2})x(\d{2,3})\b").unwrap());
static YEAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(.*?)[\s._\-\[(]+((?:19|20)\d{2})(?:[\s._\-\])]|$)").unwrap());
static SEASON_DIR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(season|series|s)\s*\d+$|^specials$").unwrap());
static VIDEO_EXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\.(mp4|m4v|mkv|webm|avi|mov|ts|m2ts|wmv|flv|mpg|mpeg)$").unwrap()
});

/// Video file extensions this tool will expose.
pub fn has_video_ext(name: &str) -> bool {
    VIDEO_EXT.is_match(name)
}

/// Parse a release-style name. `parents` are the names of enclosing folders
/// (outermost first), used when the name alone lacks a show title.
pub fn parse(name: &str, parents: &[String], hint: KindHint, show_override: Option<&str>) -> Media {
    let stem = VIDEO_EXT.replace(name.trim(), "").into_owned();

    if hint != KindHint::Movie {
        let caps = EPISODE
            .captures(&stem)
            .or_else(|| EPISODE_X.captures(&stem));
        if let Some(c) = caps {
            let season = c[2].parse().unwrap_or(1);
            let episode = c[3].parse().unwrap_or(1);
            let show = show_override
                .map(clean)
                .filter(|s| !s.is_empty())
                .or_else(|| Some(clean(&c[1])).filter(|s| !s.is_empty()))
                .or_else(|| show_from_parents(parents))
                .unwrap_or_else(|| "Unknown Show".into());
            return Media::Episode {
                show,
                season,
                episode,
            };
        }
        if hint == KindHint::Show {
            // No episode marker: number episodes later, by order, under the forced show.
            let show = show_override
                .map(clean)
                .or_else(|| show_from_parents(parents))
                .unwrap_or_else(|| "Unknown Show".into());
            return Media::Episode {
                show,
                season: 1,
                episode: 0,
            };
        }
    }

    if let Some(c) = YEAR.captures(&stem) {
        let title = clean(&c[1]);
        if !title.is_empty() {
            return Media::Movie {
                title,
                year: c[2].parse().ok(),
            };
        }
    }
    Media::Movie {
        title: clean(&stem),
        year: None,
    }
}

impl Media {
    /// A movie from a known title and year (cleaned for use in paths).
    pub fn movie(title: &str, year: Option<u16>) -> Self {
        Media::Movie {
            title: clean(title),
            year,
        }
    }

    /// An episode of a known show (cleaned for use in paths).
    pub fn episode(show: &str, season: u32, episode: u32) -> Self {
        Media::Episode {
            show: clean(show),
            season,
            episode,
        }
    }
}

fn show_from_parents(parents: &[String]) -> Option<String> {
    parents
        .iter()
        .rev()
        .map(|p| clean(p))
        .find(|p| !p.is_empty() && !SEASON_DIR.is_match(p))
}

/// Dots/underscores to spaces, drop characters that are illegal or awkward in
/// file names, collapse whitespace.
pub fn clean(s: &str) -> String {
    let s = s.replace(['.', '_'], " ");
    let s: String = s
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let s = s.trim_matches(|c: char| c.is_whitespace() || c == '-' || c == '[' || c == '(');
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The virtual path of an item, relative to the mount root.
pub fn virtual_path(media: &Media, ext: &str, version: Option<&str>) -> PathBuf {
    let suffix = version.map(|v| format!(" - {v}")).unwrap_or_default();
    match media {
        Media::Movie { title, year } => {
            let base = match year {
                Some(y) => format!("{title} ({y})"),
                None => title.clone(),
            };
            PathBuf::from("Movies")
                .join(&base)
                .join(format!("{base}{suffix}.{ext}"))
        }
        Media::Episode {
            show,
            season,
            episode,
        } => PathBuf::from("TV Shows")
            .join(show)
            .join(format!("Season {season:02}"))
            .join(format!("{show} - s{season:02}e{episode:02}{suffix}.{ext}")),
    }
}

/// File extension to expose, from the URL path or the Content-Type.
pub fn extension(url: &url::Url, content_type: Option<&str>) -> String {
    let from_url = url
        .path_segments()
        .and_then(|mut s| s.next_back())
        .and_then(|last| VIDEO_EXT.captures(last))
        .map(|c| c[1].to_ascii_lowercase());
    if let Some(e) = from_url {
        return e;
    }
    let ct = content_type.unwrap_or("").to_ascii_lowercase();
    let e = if ct.contains("matroska") {
        "mkv"
    } else if ct.contains("webm") {
        "webm"
    } else if ct.contains("mp2t") {
        "ts"
    } else if ct.contains("quicktime") {
        "mov"
    } else if ct.contains("x-msvideo") {
        "avi"
    } else {
        "mp4"
    };
    e.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(name: &str) -> Media {
        parse(name, &[], KindHint::Auto, None)
    }

    #[test]
    fn movies() {
        assert_eq!(
            p("Big.Buck.Bunny.2008.1080p.BluRay.x264.mkv"),
            Media::Movie {
                title: "Big Buck Bunny".into(),
                year: Some(2008)
            }
        );
        assert_eq!(
            p("Night of the Living Dead (1968)"),
            Media::Movie {
                title: "Night of the Living Dead".into(),
                year: Some(1968)
            }
        );
        assert_eq!(
            p("sintel.mp4"),
            Media::Movie {
                title: "sintel".into(),
                year: None
            }
        );
        // A year-only title is a title, not a year.
        assert_eq!(
            p("1917"),
            Media::Movie {
                title: "1917".into(),
                year: None
            }
        );
    }

    #[test]
    fn episodes() {
        assert_eq!(
            p("The.Show.S02E05.720p.WEB.mkv"),
            Media::Episode {
                show: "The Show".into(),
                season: 2,
                episode: 5
            }
        );
        assert_eq!(
            p("The Show - 1x03 - Pilot"),
            Media::Episode {
                show: "The Show".into(),
                season: 1,
                episode: 3
            }
        );
        assert_eq!(
            parse(
                "S01E02.mp4",
                &["My Show".into(), "Season 1".into()],
                KindHint::Auto,
                None
            ),
            Media::Episode {
                show: "My Show".into(),
                season: 1,
                episode: 2
            }
        );
        assert_eq!(
            parse("x S01E02", &[], KindHint::Auto, Some("Forced")),
            Media::Episode {
                show: "Forced".into(),
                season: 1,
                episode: 2
            }
        );
    }

    #[test]
    fn movie_hint_ignores_episode_markers() {
        assert_eq!(
            parse("Thing S01E02 2001", &[], KindHint::Movie, None),
            Media::Movie {
                title: "Thing S01E02".into(),
                year: Some(2001)
            }
        );
    }

    #[test]
    fn paths() {
        let m = Media::Movie {
            title: "Sintel".into(),
            year: Some(2010),
        };
        assert_eq!(
            virtual_path(&m, "mp4", None),
            PathBuf::from("Movies/Sintel (2010)/Sintel (2010).mp4")
        );
        let e = Media::Episode {
            show: "Show".into(),
            season: 1,
            episode: 2,
        };
        assert_eq!(
            virtual_path(&e, "mkv", Some("2")),
            PathBuf::from("TV Shows/Show/Season 01/Show - s01e02 - 2.mkv")
        );
    }

    #[test]
    fn extensions() {
        let u = url::Url::parse("https://x/a/b.MKV?token=1").unwrap();
        assert_eq!(extension(&u, None), "mkv");
        let u = url::Url::parse("https://x/stream?id=1").unwrap();
        assert_eq!(extension(&u, Some("video/webm")), "webm");
        assert_eq!(extension(&u, None), "mp4");
    }
}
