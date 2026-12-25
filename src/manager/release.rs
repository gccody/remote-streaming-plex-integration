//! Reading release names, and deciding which release is the best one.

use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use super::db::{Item, Kind, Protocol, Title};
use super::lang;
use super::settings::Profile;

/// How a release was made, worst first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// Filmed in a cinema, or a leaked workprint.
    Cam,
    Unknown,
    Dvd,
    Hdtv,
    Webrip,
    Webdl,
    Bluray,
    Remux,
}

/// What a release name says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Parsed {
    /// The title part, as written.
    pub title: String,
    pub year: Option<u16>,
    /// More than one for multi-season packs.
    pub seasons: Vec<u32>,
    /// Empty with a season = the whole season.
    pub episodes: Vec<u32>,
    /// `YYYY-MM-DD` of a daily show's episode.
    pub date: Option<String>,
    pub resolution: Option<u32>,
    pub origin: Origin,
    pub hdr: bool,
    pub dolby_vision: bool,
    pub three_d: bool,
    pub proper: bool,
    /// Several audio languages.
    pub multi: bool,
    pub languages: Vec<&'static str>,
}

fn re(s: &str) -> Regex {
    Regex::new(s).expect("valid regex")
}

static EPISODES: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)\bs(\d{1,4})[\s._-]*((?:e\d{1,4})(?:[\s._-]*(?:e|-e?)\d{1,4})*)(?:v\d)?\b")
});
static EP_PART: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)(-?)[\s._-]*e?(\d{1,4})"));
static EPISODE_X: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\b(\d{1,2})x(\d{2,3})\b"));
static DATE: LazyLock<Regex> =
    LazyLock::new(|| re(r"\b((?:19|20)\d{2})[\s._-](0[1-9]|1[0-2])[\s._-](0[1-9]|[12]\d|3[01])\b"));
static SEASONS: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)\b(?:s|seasons?[\s._-]*)(\d{1,2})(?:[\s._]*(?:-|to|thru)[\s._]*(?:s|season[\s._-]*)?(\d{1,2}))?\b",
    )
});
static YEAR: LazyLock<Regex> = LazyLock::new(|| re(r"\b((?:19|20)\d{2})\b"));
static RESOLUTION: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)\b(?:(480|540|576|720|1080|2160)[pi]|(4k|uhd)|\d{3,4}x(480|540|576|720|1080|2160))\b")
});
static CAM: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)\b(?:cam|camrip|hdcam|hqcam|ts|hdts|telesync|pdvd|predvd(?:rip)?|tc|hdtc|telecine|workprint|wp|scr|screener|dvdscr|bdscr)\b",
    )
});
static REMUX: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\b(?:bd|uhd)?[\s._-]?remux\b"));
static BLURAY: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)\b(?:blu[\s._-]?ray|bdrip|brrip|bd(?:25|50|1080|720)?|bdmv)\b"));
static WEBDL: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)\b(?:web[\s._-]?dl|webhd|amzn|nf|dsnp|hmax|atvp|web)\b"));
static WEBRIP: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\bweb[\s._-]?(?:rip|cap)\b"));
static HDTV: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\b(?:hdtv|pdtv|tvrip|dsr|sdtv|dvb)\b"));
static DVD: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)\b(?:dvd|dvdrip|dvd[\s._-]?r|dvd[59]|ntsc|pal|xvid|divx)\b"));
static HDR: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\b(?:hdr(?:10)?(?:\+|plus)?|hlg)\b"));
static DV: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\b(?:dv|dovi|dolby[\s._-]?vision)\b"));
static THREE_D: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)\b(?:3d|h[\s._-]?sbs|half[\s._-]?(?:sbs|ou)|h[\s._-]?ou)\b"));
static PROPER: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\b(?:proper|repack\d?|rerip|real)\b"));
static MULTI: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)\b(?:multi\d?|dual[\s._-]?audio|dual|dl)\b"));
static LANGUAGE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)\b(french|truefrench|vff|vfq|vostfr|german|ita|italian|spanish|castellano|latino|esp|rus|russian|hindi|tamil|telugu|korean|japanese|chinese|mandarin|cantonese|polish|pldub|dutch|flemish|portuguese|dublado|swedish|norwegian|danish|finnish|nordic|turkish|czech|hungarian|greek|hebrew|arabic|ukrainian|vietnamese|thai|english|eng)\b",
    )
});

fn language_of(tag: &str) -> Option<&'static str> {
    let t = tag.to_ascii_lowercase();
    Some(match t.as_str() {
        "truefrench" | "vff" | "vfq" => "fr",
        // French subtitles on the original audio.
        "vostfr" | "nordic" => return None,
        "castellano" | "latino" | "esp" => "es",
        "mandarin" | "cantonese" => "zh",
        "pldub" => "pl",
        "flemish" => "nl",
        "dublado" => "pt",
        _ => return lang::code2(&t),
    })
}

pub fn parse(name: &str) -> Parsed {
    // Where the title ends: at the first marker that isn't part of it.
    let mut end = name.len();
    let mut seasons = Vec::new();
    let mut episodes = Vec::new();
    let mut date = None;
    let int = |s: &str| s.parse::<u32>().unwrap_or(0);

    if let Some(c) = EPISODES.captures(name) {
        end = c.get(0).unwrap().start();
        seasons.push(int(&c[1]));
        for p in EP_PART.captures_iter(&c[2]) {
            let n = int(&p[2]);
            match episodes.last() {
                // `E01-E04`, `E01-04`: everything between, too.
                Some(&last) if &p[1] == "-" && n > last && n - last < 100 => {
                    episodes.extend(last + 1..=n);
                }
                _ => episodes.push(n),
            }
        }
    } else if let Some(c) = EPISODE_X.captures(name) {
        end = c.get(0).unwrap().start();
        seasons.push(int(&c[1]));
        episodes.push(int(&c[2]));
    } else if let Some(c) = DATE.captures(name) {
        end = c.get(0).unwrap().start();
        date = Some(format!("{}-{}-{}", &c[1], &c[2], &c[3]));
    } else if let Some(c) = SEASONS.captures(name) {
        end = c.get(0).unwrap().start();
        let first = int(&c[1]);
        let last = c.get(2).map_or(first, |m| int(m.as_str()));
        seasons.extend(first..=last.max(first));
    }

    let res = RESOLUTION.captures(name);
    let tags_from = res.as_ref().map(|c| c.get(0).unwrap().start());
    if date.is_none() && seasons.is_empty() {
        end = end.min(tags_from.unwrap_or(end));
    }
    // The last year before the tags, unless it is the whole title (`1917`).
    let mut year = None;
    let year_at = YEAR
        .find_iter(&name[..end])
        .filter(|m| !clean(&name[..m.start()]).is_empty())
        .last();
    if let Some(m) = year_at {
        year = m.as_str().parse().ok();
        end = m.start();
    }
    let title = clean(&name[..end]);

    // Tags follow the title; words of the title itself aren't tags.
    let tags = &name[end..];
    let resolution = res.map(|c| match (c.get(1).or(c.get(3)), c.get(2)) {
        (Some(n), _) => int(n.as_str()),
        _ => 2160,
    });
    let origin = if REMUX.is_match(tags) {
        Origin::Remux
    } else if BLURAY.is_match(tags) {
        Origin::Bluray
    } else if WEBRIP.is_match(tags) {
        Origin::Webrip
    } else if CAM.is_match(tags) {
        Origin::Cam
    } else if WEBDL.is_match(tags) {
        Origin::Webdl
    } else if HDTV.is_match(tags) {
        Origin::Hdtv
    } else if DVD.is_match(tags) {
        Origin::Dvd
    } else {
        Origin::Unknown
    };
    let mut languages: Vec<&'static str> = LANGUAGE
        .find_iter(tags)
        .filter_map(|m| language_of(m.as_str()))
        .collect();
    languages.sort_unstable();
    languages.dedup();
    // `WEB-DL` isn't "dual language".
    let multi_tags = WEBDL.replace_all(tags, " ");
    Parsed {
        title,
        year,
        seasons,
        episodes,
        date,
        resolution: resolution.or((origin == Origin::Dvd).then_some(480)),
        origin,
        hdr: HDR.is_match(tags),
        dolby_vision: DV.is_match(tags),
        three_d: THREE_D.is_match(tags),
        proper: PROPER.is_match(tags),
        multi: MULTI.is_match(&multi_tags) || languages.len() > 1,
        languages,
    }
}

fn clean(s: &str) -> String {
    s.replace(['.', '_'], " ")
        .trim_matches(|c: char| c.is_whitespace() || "-[]()".contains(c))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// For comparing titles: letters and digits only, no accents, `&` = `and`.
pub fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.to_lowercase().chars() {
        match c {
            'à' | 'á' | 'â' | 'ã' | 'å' | 'ā' | 'ă' | 'ą' => out.push('a'),
            'ä' | 'æ' => out.push('a'),
            'ç' | 'ć' | 'č' => out.push('c'),
            'ď' | 'đ' | 'ð' => out.push('d'),
            'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ę' | 'ě' => out.push('e'),
            'ğ' => out.push('g'),
            'ì' | 'í' | 'î' | 'ï' | 'ī' | 'ı' => out.push('i'),
            'ł' => out.push('l'),
            'ñ' | 'ń' | 'ň' => out.push('n'),
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ő' => out.push('o'),
            'ř' => out.push('r'),
            'ś' | 'š' | 'ş' | 'ș' => out.push('s'),
            'ß' => out.push_str("ss"),
            'ť' | 'ț' | 'ţ' => out.push('t'),
            'ù' | 'ú' | 'û' | 'ü' | 'ū' | 'ů' | 'ű' => out.push('u'),
            'ý' | 'ÿ' => out.push('y'),
            'ź' | 'ż' | 'ž' => out.push('z'),
            '&' => out.push_str("and"),
            c if c.is_alphanumeric() => out.push(c),
            _ => {}
        }
    }
    out
}

/// A release an indexer offers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Release {
    pub title: String,
    pub protocol: Protocol,
    /// Where to get it: a `.torrent` / `.nzb` URL, or a magnet link.
    pub link: String,
    /// Its page on the indexer.
    pub page: Option<String>,
    pub size: u64,
    pub seeders: Option<u32>,
    /// Unix seconds.
    pub published: Option<u64>,
    pub indexer: String,
    pub priority: u32,
    pub tmdb: Option<u64>,
    pub tvdb: Option<u64>,
    /// Digits only.
    pub imdb: Option<u64>,
}

impl Release {
    /// The same release found again (blocklist key).
    pub fn key(&self) -> String {
        release_key(self.protocol, &self.title)
    }
}

pub fn release_key(protocol: Protocol, title: &str) -> String {
    format!("{}:{}", protocol.as_str(), normalize(title))
}

/// A release judged for a title.
#[derive(Debug, Clone, Serialize)]
pub struct Judged {
    #[serde(flatten)]
    pub release: Release,
    pub parsed: Parsed,
    /// Ids of the wanted items it would bring.
    pub covers: Vec<i64>,
    pub score: i64,
    /// Why it won't be picked automatically. Empty = acceptable.
    pub rejected: Vec<String>,
    /// It isn't this title or these episodes at all.
    #[serde(skip)]
    pub unrelated: bool,
}

/// Judge `release` for `wanted` items of `title`. `season_runtime` tells the
/// total minutes of a whole season (for its size limit).
pub fn judge(
    release: Release,
    title: &Title,
    wanted: &[Item],
    season_runtime: impl Fn(u32) -> u32,
    profile: &Profile,
    blocked: bool,
) -> Judged {
    let p = parse(&release.title);
    let mut why = Vec::new();
    let mut unrelated = false;

    if !same_title(&release, &p, title) {
        why.push("another title".to_string());
        unrelated = true;
    } else if let (Some(a), Some(b)) = (p.year, title.year)
        && a.abs_diff(b) > 1
    {
        why.push(format!("from {a}, not {b}"));
        unrelated = true;
    }

    let covers: Vec<i64> = wanted
        .iter()
        .filter(|i| matches(&p, title.kind, i))
        .map(|i| i.id)
        .collect();
    if covers.is_empty() {
        why.push(match title.kind {
            Kind::Movie => "an episode, not a movie".to_string(),
            Kind::Tv => "none of the wanted episodes".to_string(),
        });
        unrelated = true;
    }

    if blocked {
        why.push("blocklisted: it failed before".into());
    }
    if p.origin == Origin::Cam {
        why.push("filmed in a cinema".into());
    }
    if p.three_d {
        why.push("3D".into());
    }
    if p.dolby_vision && !p.hdr && p.resolution == Some(2160) {
        why.push("Dolby Vision without an HDR10 layer can't be converted".into());
    }
    match p.resolution {
        Some(r) if r < profile.min_resolution => {
            why.push(format!("{r}p is below {}p", profile.min_resolution));
        }
        Some(r) if r > profile.max_resolution => {
            why.push(format!("{r}p is above {}p", profile.max_resolution));
        }
        None if profile.min_resolution > 480 => why.push("unknown resolution".into()),
        _ => {}
    }

    let minutes = running_time(&p, title, wanted, &covers, season_runtime);
    if release.size > 0 && minutes > 0 {
        let per_min = release.size as f64 / 1e6 / f64::from(minutes);
        if profile.min_mb_per_min > 0 && per_min < f64::from(profile.min_mb_per_min) {
            why.push(format!("too small ({per_min:.1} MB/min)"));
        }
        if profile.max_mb_per_min > 0 && per_min > f64::from(profile.max_mb_per_min) {
            why.push(format!("too big ({per_min:.0} MB/min)"));
        }
    }

    let lower = release.title.to_lowercase();
    for w in &profile.required {
        if !has_word(&lower, w) {
            why.push(format!("lacks {w:?}"));
        }
    }
    for w in &profile.forbidden {
        if has_word(&lower, w) {
            why.push(format!("has {w:?}"));
        }
    }
    let original = title.language.as_deref();
    if !p.languages.is_empty()
        && !p.multi
        && !profile.languages.is_empty()
        && !p
            .languages
            .iter()
            .any(|l| Some(*l) == original || profile.languages.iter().any(|w| w == l))
    {
        why.push(format!(
            "in {}",
            lang::name(p.languages[0]).unwrap_or(p.languages[0])
        ));
    }

    let score = score(&release, &p, profile, covers.len(), &lower);
    Judged {
        release,
        parsed: p,
        covers,
        score,
        rejected: why,
        unrelated,
    }
}

/// Resolution first, then origin, then the small things.
fn score(r: &Release, p: &Parsed, profile: &Profile, covers: usize, lower: &str) -> i64 {
    let mut s = i64::from(p.resolution.unwrap_or(0)) * 10;
    s += p.origin as i64 * 100;
    s += profile
        .preferred
        .iter()
        .filter(|w| has_word(lower, w))
        .count() as i64
        * 1000;
    if p.proper {
        s += 50;
    }
    // One pack instead of many single episodes.
    s += (covers.min(50) as i64 - 1) * 20;
    if let Some(n) = r.seeders {
        // 1 -> 0, 10 -> 100, 100 -> 200.
        s += (f64::from(n.max(1)).log10() * 100.0) as i64;
    }
    s - i64::from(r.priority)
}

fn has_word(lower: &str, word: &str) -> bool {
    let w = word.trim().to_lowercase();
    if w.is_empty() {
        return false;
    }
    lower.match_indices(&w).any(|(i, _)| {
        let edge = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric());
        edge(lower[..i].chars().next_back()) && edge(lower[i + w.len()..].chars().next())
    })
}

fn same_title(r: &Release, p: &Parsed, t: &Title) -> bool {
    // The indexer knows exactly what it is.
    if let Some(id) = r.tmdb.filter(|&i| i > 0) {
        return id == t.tmdb;
    }
    if let (Some(a), Some(b)) = (r.tvdb.filter(|&i| i > 0), t.tvdb) {
        return a == b;
    }
    if let (Some(a), Some(b)) = (r.imdb.filter(|&i| i > 0), t.imdb.as_deref()) {
        return b.trim_start_matches('t').parse() == Ok(a);
    }
    title_matches(p, t)
}

/// Compare by name.
pub fn title_matches(p: &Parsed, t: &Title) -> bool {
    let got = normalize(&p.title);
    // `Title AKA Original Title`
    let halves: Vec<String> = [" AKA ", " aka "]
        .iter()
        .filter_map(|s| p.title.split_once(s))
        .flat_map(|(a, b)| [normalize(a), normalize(b)])
        .collect();
    [Some(&t.name), t.original_name.as_ref()]
        .into_iter()
        .flatten()
        .map(|n| normalize(n))
        .filter(|n| !n.is_empty())
        .any(|n| {
            n == got
                || halves.contains(&n)
                // A name that ends in a year of its own (`Blade Runner 2049`).
                || p.year.is_some_and(|y| n == format!("{got}{y}"))
        })
}

/// Whether a release or file with this name holds `item`.
pub fn matches(p: &Parsed, kind: Kind, item: &Item) -> bool {
    match kind {
        Kind::Movie => p.seasons.is_empty() && p.episodes.is_empty(),
        Kind::Tv => match &p.date {
            Some(d) => item.date.as_deref() == Some(d),
            None => {
                p.seasons.contains(&item.season)
                    && (p.episodes.is_empty() || p.episodes.contains(&item.episode))
            }
        },
    }
}

fn running_time(
    p: &Parsed,
    title: &Title,
    wanted: &[Item],
    covers: &[i64],
    season_runtime: impl Fn(u32) -> u32,
) -> u32 {
    match title.kind {
        Kind::Movie => title.runtime.unwrap_or(0),
        Kind::Tv if p.episodes.is_empty() && p.date.is_none() => {
            p.seasons.iter().map(|&s| season_runtime(s)).sum()
        }
        Kind::Tv => {
            let per_episode = wanted
                .iter()
                .find(|i| covers.contains(&i.id))
                .and_then(|i| i.runtime)
                .or(title.runtime)
                .unwrap_or(0);
            per_episode * p.episodes.len().max(1) as u32
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::manager::db::{Local, Online, Storage};

    pub fn title(kind: Kind, name: &str, year: u16) -> Title {
        Title {
            id: 1,
            kind,
            tmdb: 1,
            tvdb: None,
            imdb: Some("tt0000042".into()),
            name: name.into(),
            original_name: None,
            year: Some(year),
            overview: String::new(),
            poster: None,
            backdrop: None,
            released: None,
            runtime: Some(100),
            language: Some("en".into()),
            status: String::new(),
            storage: Storage::Local,
            monitored: true,
            all_seasons: true,
            profile: None,
            added: 0,
            refreshed: 0,
        }
    }

    pub fn item(id: i64, season: u32, episode: u32) -> Item {
        Item {
            id,
            title_id: 1,
            season,
            episode,
            name: String::new(),
            date: None,
            runtime: None,
            storage: Storage::Local,
            online: Online::Pending,
            online_file: None,
            online_error: None,
            online_tries: 0,
            online_next: 0,
            local: Local::Wanted,
            local_stage: None,
            local_error: None,
            local_tries: 0,
            local_next: 0,
            wanted_since: 0,
            bad_files: 0,
            local_media: None,
            progress: 0.0,
            download_id: None,
            source_path: None,
            library_path: None,
            subs: vec![],
            subs_tries: 0,
        }
    }

    fn release(title: &str, gb: f64) -> Release {
        Release {
            title: title.into(),
            protocol: Protocol::Torrent,
            link: String::new(),
            page: None,
            size: (gb * 1e9) as u64,
            seeders: Some(20),
            published: None,
            indexer: "x".into(),
            priority: 25,
            tmdb: None,
            tvdb: None,
            imdb: None,
        }
    }

    #[test]
    fn movie_names() {
        let p = parse("Blade.Runner.2049.2017.1080p.BluRay.x264-GRP");
        assert_eq!(
            (p.title.as_str(), p.year),
            ("Blade Runner 2049", Some(2017))
        );
        assert_eq!((p.resolution, p.origin), (Some(1080), Origin::Bluray));
        assert!(p.languages.is_empty() && !p.multi);

        let p = parse("1917.2019.2160p.UHD.BluRay.REMUX.HDR10.DV.TrueHD-X");
        assert_eq!((p.title.as_str(), p.year), ("1917", Some(2019)));
        assert_eq!((p.resolution, p.origin), (Some(2160), Origin::Remux));
        assert!(p.hdr && p.dolby_vision);

        let p = parse("Sintel (2010) [1080p] [WEB-DL]");
        assert_eq!((p.title.as_str(), p.year), ("Sintel", Some(2010)));
        assert_eq!(p.origin, Origin::Webdl);
        assert!(!p.multi, "WEB-DL is not dual language");

        let p = parse("Some.Film.2020.GERMAN.DL.1080p.WEB.h264");
        assert_eq!(p.languages, ["de"]);
        assert!(p.multi);
        assert_eq!(parse("New.Film.2024.HDTS.1080p").origin, Origin::Cam);
        assert_eq!(parse("Old.Film.1990.DVDRip.XviD").resolution, Some(480));
        assert_eq!(
            parse("The.French.Dispatch.2021.720p.WEBRip").languages,
            [""; 0]
        );
    }

    #[test]
    fn episode_names() {
        let p = parse("The.Show.2019.S02E05.720p.WEB.mkv");
        assert_eq!((p.title.as_str(), p.year), ("The Show", Some(2019)));
        assert_eq!((p.seasons, p.episodes), (vec![2], vec![5]));
        let eps = |s: &str| {
            let p = parse(s);
            (p.seasons, p.episodes)
        };
        assert_eq!(eps("Show.S01E01E02.1080p"), (vec![1], vec![1, 2]));
        assert_eq!(eps("Show S01E01-E04 1080p"), (vec![1], vec![1, 2, 3, 4]));
        assert_eq!(eps("Show.S01E03-05.1080p"), (vec![1], vec![3, 4, 5]));
        assert_eq!(eps("Show.S01E03.1080p"), (vec![1], vec![3]));
        assert_eq!(eps("Show - 3x07 - Name"), (vec![3], vec![7]));
        assert_eq!(eps("Show.S03.1080p.BluRay"), (vec![3], vec![]));
        assert_eq!(eps("Show Season 2 Complete 720p"), (vec![2], vec![]));
        assert_eq!(eps("Show.S01-S03.1080p"), (vec![1, 2, 3], vec![]));
        assert_eq!(
            parse("Daily.Show.2024.05.01.Guest.720p").date.as_deref(),
            Some("2024-05-01")
        );
    }

    #[test]
    fn judges_movies() {
        let t = title(Kind::Movie, "Amélie & Co", 2001);
        let wanted = [item(7, 0, 0)];
        let hd = Profile::default();
        let j = |r: Release| judge(r, &t, &wanted, |_| 0, &hd, false);
        let good = j(release("Amelie.and.Co.2001.1080p.BluRay.x264", 8.0));
        assert_eq!(good.rejected, [""; 0]);
        assert_eq!(good.covers, [7]);
        let web = j(release("Amelie.and.Co.2001.1080p.WEB-DL", 8.0));
        let low = j(release("Amelie.and.Co.2001.720p.BluRay", 4.0));
        assert!(good.score > web.score && web.score > low.score);

        let why = |name: &str, gb: f64| j(release(name, gb)).rejected.join("; ");
        assert!(why("Amelie.2001.1080p.BluRay", 8.0).contains("another title"));
        assert!(why("Amelie.and.Co.1985.1080p.BluRay", 8.0).contains("from 1985"));
        assert!(why("Amelie.and.Co.2001.2160p.WEB-DL", 8.0).contains("above 1080p"));
        assert!(why("Amelie.and.Co.2001.480p.WEB-DL", 1.0).contains("below 720p"));
        assert!(why("Amelie.and.Co.2001.1080p.CAM", 8.0).contains("cinema"));
        assert!(why("Amelie.and.Co.2001.1080p.BluRay", 0.1).contains("too small"));
        assert!(why("Amelie.and.Co.2001.1080p.BluRay", 90.0).contains("too big"));
        assert!(why("Amelie.and.Co.2001.FRENCH.1080p.BluRay", 8.0).contains("in french"));
        assert_eq!(why("Amelie.and.Co.2001.MULTi.FRENCH.1080p.BluRay", 8.0), "");
        // An id from the indexer beats the name, both ways.
        let mut r = release("Le.Fabuleux.Destin.2001.1080p.BluRay", 8.0);
        r.imdb = Some(42);
        assert!(j(r.clone()).rejected.is_empty());
        r.imdb = Some(43);
        assert!(j(r).unrelated);
        let r = release("Amelie.and.Co.2001.1080p.BluRay", 8.0);
        assert!(!judge(r, &t, &wanted, |_| 0, &hd, true).rejected.is_empty());
    }

    #[test]
    fn judges_episodes_and_packs() {
        let t = title(Kind::Tv, "Show", 2019);
        let mut wanted = [item(1, 1, 1), item(2, 1, 2), item(3, 2, 1)];
        wanted[2].date = Some("2024-05-01".into());
        let p = Profile::default();
        let j = |n: &str, gb| judge(release(n, gb), &t, &wanted, |_| 1000, &p, false);
        assert_eq!(j("Show.S01.1080p.WEB-DL", 30.0).covers, [1, 2]);
        assert_eq!(j("Show.S01.1080p.WEB-DL", 30.0).rejected, [""; 0]);
        assert_eq!(j("Show.S01E02.1080p.WEB-DL", 3.0).covers, [2]);
        assert_eq!(j("Show.2024.05.01.1080p.WEB-DL", 3.0).covers, [3]);
        assert!(j("Show.S05E02.1080p.WEB-DL", 3.0).unrelated);
        assert!(j("Show.Movie.2020.1080p.WEB-DL", 3.0).unrelated);
    }

    #[test]
    fn words() {
        assert!(has_word("a.b.x265-grp", "X265"));
        assert!(has_word("a x265 b", "x265"));
        assert!(!has_word("a.xx265.b", "x265"));
        assert!(!has_word("abc", ""));
    }
}
