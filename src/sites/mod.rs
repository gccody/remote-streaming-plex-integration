//! Integrations for the streaming sites listed at
//! <https://ahoylist.net/movies-and-tv-shows>.
//!
//! Each site is a [`Preset`] selected with `type = "site"` and
//! `preset = "<id>"`. Almost none of these sites link a video file: they list
//! titles (usually by TMDB id) and play them through embed providers that
//! hand out short-lived signed URLs. So a preset has two halves:
//!
//! - a [`Lister`] that reads the site's catalog into TMDB ids (or, for sites
//!   with their own backend, site-specific keys), and
//! - a resolver: the TMDB embed providers in [`crate::resolve`] (the ones the
//!   site itself uses first), or the site's own backend via [`resolve`].
//!
//! Streams are resolved at scrape time and again whenever they expire.
//! Sites that can't be used without a browser (Cloudflare challenges,
//! captchas, WASM-derived keys) are registered as [`Kind::Blocked`] with the
//! reason, so selecting one says why instead of silently finding nothing.

mod catalog;
mod goojara;
mod hdtoday;
mod mapple;
mod ployan;
mod tmdb;

use anyhow::{Context, Result, anyhow, bail};
use url::Url;

use crate::config::{KindHint, SourceConfig};
use crate::http::{Headers, Http};
use crate::resolve::{Candidate, Provider};
use crate::sources::Discovered;

pub use tmdb::Media as TmdbKind;

pub struct Preset {
    /// Value used in `preset = "..."`.
    pub id: &'static str,
    /// Human-readable site name.
    pub site: &'static str,
    /// Home URL (catalog URLs below are relative to it).
    pub home: &'static str,
    pub kind: Kind,
}

pub enum Kind {
    /// Read the catalog with `Lister`, resolve TMDB titles through these
    /// providers (then the default ones).
    Tmdb(Lister, &'static [Provider]),
    /// The site has its own backend (catalog and streams).
    Own(Own),
    /// Not usable with plain HTTP; the reason is reported when selected.
    Blocked(&'static str),
}

/// How a site's catalog is turned into TMDB titles.
pub enum Lister {
    /// JSON pages (TMDB-shaped results: objects with `id` and `title`/`name`).
    /// `{page}` in a URL is replaced by 1, 2, ...
    Json(&'static [(&'static str, TmdbKind)]),
    /// HTML pages whose links or attributes carry TMDB ids. The regex has the
    /// named group `id`, and optionally `kind` (`movie`/`tv`...), `title`, `year`.
    Links(&'static [(&'static str, TmdbKind)], &'static str),
    /// Listing pages (HTML or JSON) link to item pages; each item page has
    /// the TMDB id.
    Pages(Pages),
    /// mapple.fun's TMDB proxy (JSON pages behind a minted API key).
    Mapple(&'static [(&'static str, TmdbKind)]),
    /// hdtoday's listing pages; TMDB ids come from its server-list AJAX.
    Hdtoday(&'static [(&'static str, TmdbKind)]),
    /// Astro actions answering with devalue-encoded TMDB results. Each URL
    /// is `<action path>#<JSON body>` (`{page}` is replaced in the body).
    Astro(&'static [(&'static str, TmdbKind)]),
}

pub struct Pages {
    pub listings: &'static [(&'static str, TmdbKind)],
    /// Item links: group `show` (a show page, see `show_suffix`), else group
    /// 1, else the whole match.
    pub link: &'static str,
    /// On an item page: group `id` (optionally `kind`, `s`/`e` for an
    /// episode page), or `tv` + `s` + `e` for an episode page of a show.
    pub id: &'static str,
    /// Appended to `show` links to reach a page that has the show's id (e.g.
    /// its first episode); the title found there is the whole show.
    pub show_suffix: &'static str,
}

/// Sites with their own stream backend.
#[derive(Clone, Copy)]
pub enum Own {
    /// fmoviess / soap2dayhd / 123moviesfree / yesmovies: site ids and an
    /// AES-GCM-signed `/get/` endpoint on the given player host.
    Ployan(&'static str),
    /// goojara: its own catalog; streams from the Wootly/Dood mirrors.
    Goojara,
}

/// Everything a lister needs.
pub struct Ctx<'a> {
    pub http: &'a Http,
    pub preset: &'static Preset,
    pub base: Url,
    pub headers: &'a Headers,
    /// Maximum number of files to return.
    pub limit: usize,
    /// Skip shows with more episodes than this (0 = no limit).
    pub max_show_episodes: usize,
    pub movies: bool,
    pub shows: bool,
}

impl Ctx<'_> {
    pub fn url(&self, path: &str) -> Result<Url> {
        if path.starts_with("http") {
            Url::parse(path).with_context(|| format!("bad URL {path:?}"))
        } else {
            self.base
                .join(path)
                .with_context(|| format!("bad path {path:?}"))
        }
    }

    pub async fn get(&self, path: &str) -> Result<String> {
        self.http.get_text(&self.url(path)?, self.headers).await
    }
}

const fn blocked(
    id: &'static str,
    site: &'static str,
    home: &'static str,
    why: &'static str,
) -> Preset {
    Preset {
        id,
        site,
        home,
        kind: Kind::Blocked(why),
    }
}

use Provider::*;
use TmdbKind::{Infer, Movie, Tv};

const CF: &str = "every page is behind a Cloudflare challenge";

/// Every Movies & TV Shows site on <https://ahoylist.net/movies-and-tv-shows>.
pub static PRESETS: &[Preset] = &[
    Preset {
        id: "hokejatv",
        site: "HokejaTV",
        home: "https://hokejatv.com/",
        // A TMDB catalog with no player of its own any more.
        kind: Kind::Tmdb(
            Lister::Links(
                &[
                    ("movies.php?page={page}", Movie),
                    ("shows.php?page={page}", Tv),
                ],
                r"title\.php\?type=(?P<kind>movie|tv)&(?:amp;)?id=(?P<id>\d+)",
            ),
            &[],
        ),
    },
    Preset {
        id: "wmovies",
        site: "WMovies",
        home: "https://wmovies.cc/",
        kind: Kind::Tmdb(
            Lister::Pages(Pages {
                listings: &[
                    (
                        "wp-json/wp/v2/posts?per_page=50&categories=2&page={page}",
                        Movie,
                    ),
                    (
                        "wp-json/wp/v2/posts?per_page=50&categories=1&page={page}",
                        Tv,
                    ),
                ],
                link: r#""link":"([^"]+)""#,
                id: r#"(?:"tvid"|"post_id":"\d+","id"):"(?P<id>\d+)""#,
                show_suffix: "",
            }),
            &[],
        ),
    },
    Preset {
        id: "dacify",
        site: "Dacify",
        home: "https://dacify.net/",
        kind: Kind::Tmdb(
            Lister::Json(&[
                ("api/tmdb.php?path=discover/movie&page={page}", Movie),
                ("api/tmdb.php?path=discover/tv&page={page}", Tv),
            ]),
            &[Vidrift],
        ),
    },
    Preset {
        id: "ramoflix",
        site: "RamoFlix",
        home: "https://ramoflix.org/",
        kind: Kind::Tmdb(
            Lister::Pages(Pages {
                listings: &[
                    (
                        "wp-json/wp/v2/posts?per_page=50&categories=2&page={page}",
                        Movie,
                    ),
                    (
                        "wp-json/wp/v2/posts?per_page=50&categories=1&page={page}",
                        Tv,
                    ),
                ],
                link: r#""link":"([^"]+)""#,
                id: r#"(?:"tvid"|"post_id":"\d+","id"):"(?P<id>\d+)""#,
                show_suffix: "",
            }),
            &[Vidrift],
        ),
    },
    blocked("doraby", "Doraby", "https://doraby.com/", CF),
    Preset {
        id: "hydrahd",
        site: "HydraHD",
        home: "https://hydrahd.app/",
        kind: Kind::Tmdb(
            Lister::Pages(Pages {
                listings: &[("movies/date/{page}", Movie), ("tv-shows/date/{page}", Tv)],
                link: r#"href="(?:https://hydrahd\.app)?(?:(?P<show>/watchseries/[^"/]+-online-free)|(/movie/\d+-watch-[^"]+))""#,
                id: r#""i":\s*"tt\d*",\s*"t":\s*"(?P<id>\d+)""#,
                show_suffix: "/season/1/episode/1",
            }),
            &[],
        ),
    },
    Preset {
        id: "goojara",
        site: "Goojara",
        home: "https://ww1.goojara.to/",
        kind: Kind::Own(Own::Goojara),
    },
    Preset {
        id: "7movies",
        site: "7Movies",
        home: "https://7movies.la/",
        kind: Kind::Tmdb(
            Lister::Json(&[
                ("api/discover?page={page}", Movie),
                ("api/discover?type=tv&page={page}", Tv),
            ]),
            &[Vidrift],
        ),
    },
    blocked(
        "aether",
        "Aether",
        "https://aether.ist/",
        "streams come from obfuscated in-browser scrapers and a FebBox token; there is no site API to follow",
    ),
    Preset {
        id: "movy",
        site: "Movy",
        home: "https://www.movy.sx/",
        kind: Kind::Tmdb(
            Lister::Json(&[
                (
                    "https://db.wecollege.net/3/discover/movie?page={page}",
                    Movie,
                ),
                ("https://db.wecollege.net/3/discover/tv?page={page}", Tv),
            ]),
            &[],
        ),
    },
    blocked(
        "flixer",
        "Flixer",
        "https://flixer.gd/",
        "its stream API needs a key derived in a WASM module from a browser fingerprint",
    ),
    blocked(
        "moviebite",
        "MovieBite",
        "https://moviebite.org/",
        "a proof-of-work browser check guards every page and the API",
    ),
    Preset {
        id: "primeshows",
        site: "Primeshows",
        home: "https://primeshows.org/",
        kind: Kind::Tmdb(
            Lister::Json(&[
                ("api/proxy/tmdb?endpoint=/discover/movie&page={page}", Movie),
                ("api/proxy/tmdb?endpoint=/discover/tv&page={page}", Tv),
            ]),
            &[Vidrock],
        ),
    },
    Preset {
        id: "cno",
        site: "Cno.to",
        home: "https://cno.to/",
        // Its file host (a.111477.xyz) now sits behind a Cloudflare challenge;
        // the site's player uses its own HLS servers instead.
        kind: Kind::Tmdb(
            Lister::Json(&[
                ("api/browse?type=movie&page={page}", Movie),
                ("api/browse?type=tv&page={page}", Tv),
            ]),
            &[Cno],
        ),
    },
    blocked(
        "shuttletv",
        "ShuttleTV",
        "https://shuttletv.pk/",
        "the site is down (shuttletv.pk doesn't answer; other domains are parked)",
    ),
    blocked(
        "popcornmovies",
        "PopcornMovies",
        "https://popcornmovies.st/",
        CF,
    ),
    blocked(
        "rivestream",
        "RiveStream",
        "https://www.rivestream.app/",
        CF,
    ),
    Preset {
        id: "stellar",
        site: "Stellar",
        home: "https://stellar.rip/",
        // Its own player needs Turnstile: the catalog is used with the shared providers.
        kind: Kind::Tmdb(
            Lister::Links(
                &[
                    ("en/movie/popular", Movie),
                    ("en/tv/popular", Tv),
                    ("en/trending/movie", Movie),
                    ("en/trending/tv", Tv),
                    ("en/movie/top-rated", Movie),
                ],
                r"/en/(?P<kind>movie|tv)/(?P<id>\d+)-",
            ),
            &[],
        ),
    },
    Preset {
        id: "onionplay",
        site: "OnionPlay",
        home: "https://onionplay.ae/",
        kind: Kind::Tmdb(
            Lister::Pages(Pages {
                listings: &[
                    ("movies-sitemap{page}.xml", Movie),
                    ("episodes-sitemap{page}.xml", Tv),
                ],
                link: r"<loc>([^<]+/(?:movies|episodes)/[^<]+)</loc>",
                id: r#"data-url="[^"]*/(?:movie/(?P<id>\d+)|tv/(?P<tv>\d+)/(?P<s>\d+)/(?P<e>\d+))"#,
                show_suffix: "",
            }),
            &[],
        ),
    },
    blocked(
        "lookmovie2",
        "LookMovie2",
        "https://www.lookmovie2.to/",
        "every path redirects to a reCAPTCHA page",
    ),
    // Its working embeds are vidnext (AES-128 HLS, which can't be served as a
    // file) and vidmario, whose stream host is the one vidrock hands out.
    Preset {
        id: "pressplayz",
        site: "PressPlayz",
        home: "https://pressplayz.top/",
        kind: Kind::Tmdb(
            Lister::Astro(&[
                (
                    r#"_actions/catalogueLatest/#{"mediaType":"movie","page":{page}}"#,
                    TmdbKind::Movie,
                ),
                (
                    r#"_actions/catalogueLatest/#{"mediaType":"tv","page":{page}}"#,
                    TmdbKind::Tv,
                ),
            ]),
            &[Provider::Vidrock],
        ),
    },
    blocked("nepu", "Nepu", "https://nepu.io/", CF),
    Preset {
        id: "fmoviess",
        site: "FMovies",
        home: "https://ww1.fmoviess.org/",
        kind: Kind::Own(Own::Ployan("https://netoda.tech/")),
    },
    Preset {
        id: "soap2dayhd",
        site: "Soap2Day HD",
        home: "https://soap2dayhd.net/",
        kind: Kind::Own(Own::Ployan("https://ployan.live/")),
    },
    blocked(
        "azmovies",
        "AZMovies",
        "https://azmovies.to/",
        "every page redirects to a Cloudflare Turnstile check",
    ),
    Preset {
        id: "mapple",
        site: "Mapple",
        home: "https://mapple.fun/",
        kind: Kind::Tmdb(
            Lister::Mapple(&[
                ("api/tmdb/movie/popular?page={page}", TmdbKind::Movie),
                ("api/tmdb/tv/popular?page={page}", TmdbKind::Tv),
            ]),
            &[Provider::Mapple],
        ),
    },
    blocked("lemovie", "LeMovie", "https://lemovie.site/", CF),
    Preset {
        id: "reelix",
        site: "Reelix",
        home: "https://reelix.ac/",
        kind: Kind::Tmdb(
            Lister::Links(
                &[("movies?page={page}", Movie), ("tv?page={page}", Tv)],
                r#"data-type="(?P<kind>movie|tv)"\s+data-id="(?P<id>\d+)"\s+data-title="(?P<title>[^"]*)"[^>]*?\sdata-year="(?P<year>\d*)""#,
            ),
            &[Vidrock],
        ),
    },
    Preset {
        id: "latestmovies",
        site: "LatestMovies",
        home: "https://latestmovies.net/",
        // Its own player's key server needs Turnstile: catalog only.
        kind: Kind::Tmdb(
            Lister::Json(&[
                ("api/discover/movie?page={page}", Movie),
                ("api/discover/tv?page={page}", Tv),
            ]),
            &[],
        ),
    },
    blocked(
        "officialmoviebox",
        "OfficialMovieBox",
        "https://officialmoviebox.com/",
        "the play API returns no streams outside its supported regions",
    ),
    Preset {
        id: "hdtoday24",
        site: "HDToday24",
        home: "https://hdtoday.zip/",
        // Its working server (vixsrc) is AES-128 HLS, which can't be served
        // as a seekable file, so streams come from the shared providers.
        kind: Kind::Tmdb(
            Lister::Hdtoday(&[
                ("movie?page={page}", TmdbKind::Movie),
                ("tv-show?page={page}", TmdbKind::Tv),
            ]),
            &[],
        ),
    },
    Preset {
        id: "cinebytv",
        site: "CinebyTV",
        home: "https://cinebytv.com/",
        kind: Kind::Tmdb(
            Lister::Links(&[("", Infer)], r"/(?P<kind>movie|tv)/(?P<id>\d+)"),
            &[],
        ),
    },
    blocked("ridomovie", "RidoMovie", "https://ridomovie.to/", CF),
    Preset {
        id: "123moviesfree",
        site: "123MoviesFree",
        home: "https://ww9.123moviesfree.net/",
        kind: Kind::Own(Own::Ployan("https://ployan.me/")),
    },
    Preset {
        id: "willowmovies",
        site: "WillowMovies",
        home: "https://willowmovies.com/",
        // Its stream API needs Turnstile: catalog only.
        kind: Kind::Tmdb(
            Lister::Links(&[("", Infer)], r"/stream/(?P<kind>movie|tv)/(?P<id>\d+)"),
            &[],
        ),
    },
    Preset {
        id: "vidplay",
        site: "VidPlay",
        home: "https://vidplay.top/",
        kind: Kind::Tmdb(
            Lister::Pages(Pages {
                listings: &[
                    ("movies/popular/{page}", Movie),
                    ("tv-shows/popular/{page}", Tv),
                ],
                link: r#"href="(?:https://vidplay\.top)?(?:(?P<show>/watchseries/[^"/]+-online-free)|(/movie/\d+-watch-[^"]+))""#,
                id: r#"_vplay3?\.php',\s*\{"embed":"(?P<id>\d+)""#,
                show_suffix: "/season/1/episode/1",
            }),
            &[],
        ),
    },
    Preset {
        id: "cinemaos",
        site: "CinemaOS",
        home: "https://cinemaos.live/",
        // Pages are challenged, `/api/*` isn't.
        kind: Kind::Tmdb(
            Lister::Json(&[
                ("api/tmdb?requestID=popularMovie&page={page}", Movie),
                ("api/tmdb?requestID=popularTv&page={page}", Tv),
            ]),
            &[Cinemaos],
        ),
    },
    Preset {
        id: "yesmovies",
        site: "YesMovies",
        home: "https://ww2.yesmovies.ag/",
        kind: Kind::Own(Own::Ployan("https://ployan.me/")),
    },
    blocked(
        "dulo",
        "Dulo",
        "https://dulo.foo/",
        "its sources API needs a proof-of-work captcha plus Cloudflare Turnstile",
    ),
    Preset {
        id: "primewire",
        site: "PrimeWire",
        home: "https://primewire.mov/",
        // Its link resolver is challenged: catalog only.
        kind: Kind::Tmdb(
            Lister::Pages(Pages {
                listings: &[
                    ("filter?type=movie&sort=Just+Added&page={page}", Movie),
                    ("filter?type=tv&page={page}", Tv),
                ],
                link: r#"href="(/(?:movie|tv)/\d+-[^"/?]+)""#,
                id: r#""tmdb_id"\s*:\s*"?(?P<id>\d+)"#,
                show_suffix: "",
            }),
            &[],
        ),
    },
    Preset {
        id: "moviepire",
        site: "Moviepire",
        home: "https://moviepire.ru/",
        kind: Kind::Tmdb(
            Lister::Json(&[("https://moviepire.co/browse", Infer)]),
            &[Braflix, Vidrock],
        ),
    },
    blocked(
        "flickermini",
        "Flicker Mini",
        "https://flicker-mini.pages.dev/",
        "no catalog of its own (it queries TMDB with an embedded key)",
    ),
    blocked(
        "m4uhd",
        "M4UHD",
        "https://ww2.m4uhd.page/",
        "IMDb-only catalog; its players are a JS VM, abyss and WASM-encrypted vidsrc",
    ),
];

pub fn preset(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.id.eq_ignore_ascii_case(id))
}

pub async fn discover(http: &Http, source: &SourceConfig) -> Result<Vec<Discovered>> {
    let SourceConfig::Site {
        preset: id,
        base,
        max_items,
        max_show_episodes,
        common,
    } = source
    else {
        bail!("not a site source");
    };
    let preset = preset(id).ok_or_else(|| anyhow!("unknown site preset {id:?}"))?;
    let base = match base {
        Some(b) => Url::parse(b).with_context(|| format!("bad base URL {b:?}"))?,
        None => Url::parse(preset.home)?,
    };
    let ctx = Ctx {
        http,
        preset,
        base,
        headers: &common.headers,
        limit: if *max_items == 0 {
            usize::MAX
        } else {
            *max_items
        },
        max_show_episodes: *max_show_episodes,
        movies: common.kind != KindHint::Show,
        shows: common.kind != KindHint::Movie,
    };
    let mut found = match &preset.kind {
        Kind::Blocked(why) => bail!("{} can't be scraped: {why}", preset.site),
        Kind::Tmdb(lister, providers) => {
            let titles = catalog::list(&ctx, lister).await?;
            tmdb::expand(&ctx, titles, providers).await
        }
        Kind::Own(Own::Ployan(player)) => ployan::list(&ctx, player).await?,
        Kind::Own(Own::Goojara) => goojara::list(&ctx).await?,
    };
    found.truncate(ctx.limit);
    Ok(found)
}

/// Resolve a `Resolve::Site` key into stream candidates.
pub async fn resolve(http: &Http, preset_id: &str, key: &str) -> Result<Vec<Candidate>> {
    let p = preset(preset_id).ok_or_else(|| anyhow!("unknown site preset {preset_id:?}"))?;
    match &p.kind {
        Kind::Own(Own::Ployan(player)) => ployan::resolve(http, player, key).await,
        Kind::Own(Own::Goojara) => goojara::resolve(http, p.home, key).await,
        _ => bail!("{} has no resolver of its own", p.site),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_ahoy_site_is_registered() {
        let expected = [
            "hokejatv",
            "wmovies",
            "dacify",
            "ramoflix",
            "doraby",
            "hydrahd",
            "goojara",
            "7movies",
            "aether",
            "movy",
            "flixer",
            "moviebite",
            "primeshows",
            "cno",
            "shuttletv",
            "popcornmovies",
            "rivestream",
            "stellar",
            "onionplay",
            "lookmovie2",
            "pressplayz",
            "nepu",
            "fmoviess",
            "soap2dayhd",
            "azmovies",
            "mapple",
            "lemovie",
            "reelix",
            "latestmovies",
            "officialmoviebox",
            "hdtoday24",
            "cinebytv",
            "ridomovie",
            "123moviesfree",
            "willowmovies",
            "vidplay",
            "cinemaos",
            "yesmovies",
            "dulo",
            "primewire",
            "moviepire",
            "flickermini",
            "m4uhd",
        ];
        for id in expected {
            assert!(preset(id).is_some(), "missing preset {id}");
        }
        let ids: HashSet<_> = PRESETS.iter().map(|p| p.id).collect();
        assert_eq!(ids.len(), PRESETS.len(), "duplicate preset ids");
        assert_eq!(PRESETS.len(), expected.len());
    }

    #[test]
    fn preset_lookup_is_case_insensitive() {
        assert_eq!(preset("CNO").unwrap().id, "cno");
        assert!(preset("nope").is_none());
    }

    #[test]
    fn preset_regexes_compile() {
        for p in PRESETS {
            match &p.kind {
                Kind::Tmdb(Lister::Links(_, re), _) => {
                    regex::Regex::new(re).unwrap_or_else(|e| panic!("{}: {e}", p.id));
                }
                Kind::Tmdb(Lister::Pages(pg), _) => {
                    regex::Regex::new(pg.link).unwrap_or_else(|e| panic!("{}: {e}", p.id));
                    regex::Regex::new(pg.id).unwrap_or_else(|e| panic!("{}: {e}", p.id));
                }
                _ => {}
            }
            Url::parse(p.home).unwrap();
        }
    }
}
