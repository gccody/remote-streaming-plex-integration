//! goojara: a server-rendered catalog whose items link file hosts.
//!
//! - Catalog: `watch-movies?p=N` (anchors `/m<id>` titled `Title (Year)`) and
//!   `watch-series?p=N` (newest episodes, `/e<id>` titled `Show (S.E)`).
//! - Item page: mirrors are `go.php?url=...` links. `go.php` answers with a
//!   302 to the file host, but only with the `aGooz` session cookie *and* the
//!   cookie the page sets from JS (`_3chk('<name>','<value>')`).
//! - File hosts: Wootly and DoodStream give direct MP4s (streamplay is behind
//!   reCAPTCHA; luluvdo doesn't resolve).

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use reqwest::cookie::Jar;
use tracing::debug;
use url::Url;

use super::Ctx;
use crate::http::Http;
use crate::naming::Media;
use crate::resolve::{Candidate, Resolve};
use crate::sources::Discovered;

/// Never read more than this many pages of one listing.
const MAX_PAGES: u32 = 100;

static ITEM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"href="(?:https?://[^/"]+)?/(?P<id>[me][A-Za-z0-9]{4,8})"\s+title="(?P<title>[^"]+)""#,
    )
    .unwrap()
});
static YEAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?P<t>.+?)\s*\((?P<y>\d{4})\)$").unwrap());
static EPISODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?P<show>.+?)\s*\(S?(?P<s>\d+)(?:\.|,\s*Ep\s*)(?P<e>\d+)\)$").unwrap()
});
static CHK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"_3chk\('(?P<n>[^']+)','(?P<v>[^']+)'\)").unwrap());
static MIRROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"href="(?P<url>[^"]*go\.php\?url=[^"]+)"[^>]*>\s*(?P<host>[A-Za-z0-9]+)"#).unwrap()
});

fn item(id: &str, title: &str) -> Option<Media> {
    let title = super::catalog::html_decode(title);
    if id.starts_with('e') {
        let c = EPISODE.captures(&title)?;
        Some(Media::episode(
            &c["show"],
            c["s"].parse().ok()?,
            c["e"].parse().ok()?,
        ))
    } else {
        Some(match YEAR.captures(&title) {
            Some(c) => Media::movie(&c["t"], c["y"].parse().ok()),
            None => Media::movie(&title, None),
        })
    }
}

pub async fn list(ctx: &Ctx<'_>) -> Result<Vec<Discovered>> {
    let mut listings = Vec::new();
    if ctx.movies {
        listings.push("watch-movies?p={page}");
    }
    if ctx.shows {
        listings.push("watch-series?p={page}");
    }
    let mut per_listing: Vec<std::vec::IntoIter<Discovered>> = Vec::new();
    let mut last_err = None;
    for template in listings {
        match list_one(ctx, template).await {
            Ok(v) => per_listing.push(v.into_iter()),
            Err(e) => {
                debug!("goojara {template}: {e:#}");
                last_err = Some(e);
            }
        }
    }
    if per_listing.is_empty()
        && let Some(e) = last_err
    {
        return Err(e);
    }
    // Round robin so movies and episodes both make the cut.
    let mut out = Vec::new();
    loop {
        let before = out.len();
        for it in &mut per_listing {
            out.extend(it.next());
        }
        if out.len() == before {
            return Ok(out);
        }
    }
}

async fn list_one(ctx: &Ctx<'_>, template: &str) -> Result<Vec<Discovered>> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for page in 1..=MAX_PAGES {
        let url = template.replace("{page}", &page.to_string());
        let text = match ctx.get(&url).await {
            Ok(t) => t,
            Err(e) if page > 1 => {
                debug!("goojara: stopping at {url}: {e:#}");
                break;
            }
            Err(e) => return Err(e),
        };
        let before = out.len();
        for c in ITEM.captures_iter(&text) {
            let id = &c["id"];
            if !seen.insert(id.to_string()) {
                continue;
            }
            let Some(media) = item(id, &c["title"]) else {
                continue;
            };
            out.push(Discovered::resolved(
                media,
                ctx.url(id)?,
                Resolve::Site {
                    preset: ctx.preset.id.to_string(),
                    key: id.to_string(),
                },
            ));
        }
        if out.len() == before || out.len() >= ctx.limit {
            break;
        }
    }
    Ok(out)
}

/// Item id -> direct MP4 candidates, one per working mirror.
pub async fn resolve(http: &Http, home: &str, key: &str) -> Result<Vec<Candidate>> {
    let page = Url::parse(home)?.join(key)?;
    let jar = Arc::new(Jar::default());
    let site = http
        .session_builder()
        .cookie_provider(jar.clone())
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    // goojara rate-limits bursts (a refresh resolves many items at once):
    // back off on 429 instead of losing the item.
    let mut attempt = 0u64;
    let html = loop {
        attempt += 1;
        let resp = site
            .get(page.clone())
            .send()
            .await
            .with_context(|| format!("GET {page}"))?;
        if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS && attempt < 5 {
            let wait = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(2 * attempt)
                .min(30);
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            continue;
        }
        break resp.error_for_status()?.text().await?;
    };
    let chk = CHK
        .captures(&html)
        .ok_or_else(|| anyhow!("no cookie check on {page}"))?;
    jar.add_cookie_str(&format!("{}={}", &chk["n"], &chk["v"]), &page);

    let mut out = Vec::new();
    let mut errors = Vec::new();
    for c in MIRROR.captures_iter(&html) {
        let host = c["host"].to_ascii_lowercase();
        if host != "wootly" && host != "dood" {
            continue;
        }
        let go = page.join(&super::catalog::html_decode(&c["url"]))?;
        let r = async {
            let resp = site
                .get(go.clone())
                .header("Referer", page.as_str())
                .send()
                .await?;
            let to = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| anyhow!("go.php: HTTP {} without a redirect", resp.status()))?;
            let to = Url::parse(to)?;
            match host.as_str() {
                "wootly" => wootly(http, &to).await,
                _ => dood(http, &to).await,
            }
        }
        .await;
        match r {
            Ok(cand) => out.push(cand),
            Err(e) => errors.push(format!("{host}: {e:#}")),
        }
        if out.len() >= 3 {
            break;
        }
    }
    if out.is_empty() {
        bail!("no working mirror ({})", errors.join("; "));
    }
    Ok(out)
}

static IFRAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<iframe[^>]+src="(?P<u>https://[^"]+)""#).unwrap());
static WOOTLY_VARS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"vd\s*=\s*"(?P<vd>[^"]+)"\s*,\s*tk\s*=\s*"(?P<tk>[^"]+)""#).unwrap()
});

/// Wootly: page -> iframe (POST `qdfx=1`) -> `grabm` -> signed source URL,
/// which redirects to the CDN file.
async fn wootly(http: &Http, page: &Url) -> Result<Candidate> {
    let c = http.session()?;
    let html = c
        .get(page.clone())
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let iframe = IFRAME
        .captures(&html)
        .map(|m| m["u"].to_string())
        .ok_or_else(|| anyhow!("wootly: no player iframe"))?;
    let player = c
        .post(&iframe)
        .header("Referer", &iframe)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body("qdfx=1")
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let v = WOOTLY_VARS
        .captures(&player)
        .ok_or_else(|| anyhow!("wootly: no video token"))?;
    let mut grab = Url::parse("https://web.wootly.ch/grabm")?;
    grab.query_pairs_mut()
        .append_pair("t", &v["tk"])
        .append_pair("id", &v["vd"]);
    let source = c
        .get(grab)
        .header("Referer", &iframe)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let source = Url::parse(source.trim()).context("wootly: bad source URL")?;
    // Follow the redirect once now so the file URL (valid for hours) is
    // what gets probed and read.
    let resp = c
        .get(source.clone())
        .header("Range", "bytes=0-0")
        .send()
        .await?;
    if !resp.status().is_success() {
        bail!("wootly file: HTTP {}", resp.status());
    }
    Ok(Candidate::new(resp.url().clone(), "wootly"))
}

static PASS_MD5: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?P<p>/pass_md5/[^'\x22\s]+)").unwrap());
static DOOD_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[?&]token=(?P<t>[A-Za-z0-9]+)&expiry=").unwrap());

/// DoodStream: `/e/<code>` page -> `pass_md5` -> base URL + random suffix +
/// token. The file host wants the player's origin as Referer.
async fn dood(http: &Http, link: &Url) -> Result<Candidate> {
    let mut embed = link.clone();
    embed.set_path(&link.path().replacen("/d/", "/e/", 1));
    let c = http.session()?;
    let resp = c.get(embed).send().await?.error_for_status()?;
    let page = resp.url().clone();
    let html = resp.text().await?;
    let pass = PASS_MD5
        .captures(&html)
        .map(|m| m["p"].to_string())
        .ok_or_else(|| anyhow!("dood: no pass_md5 (video gone?)"))?;
    let token = DOOD_TOKEN
        .captures(&html)
        .map(|m| m["t"].to_string())
        .ok_or_else(|| anyhow!("dood: no token"))?;
    let base = c
        .get(page.join(&pass)?)
        .header("Referer", page.as_str())
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let suffix: String = format!("{:x}", now.as_nanos())
        .chars()
        .rev()
        .take(10)
        .collect();
    let url = Url::parse(&format!(
        "{}{suffix}?token={token}&expiry={}",
        base.trim(),
        now.as_millis()
    ))
    .context("dood: bad base URL")?;
    let origin = page.origin().ascii_serialization();
    Ok(Candidate::new(url, "dood").header("Referer", &format!("{origin}/")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_catalog_titles() {
        assert_eq!(
            item("mXne6W", "The Bride! (2026)"),
            Some(Media::movie("The Bride!", Some(2026)))
        );
        assert_eq!(
            item("eabd7M", "Yellowjackets (4.3)"),
            Some(Media::episode("Yellowjackets", 4, 3))
        );
        assert_eq!(
            item("e5QaWr", "Bad Monkey (S2, Ep1)"),
            Some(Media::episode("Bad Monkey", 2, 1))
        );
        let html = r#"<a href="https://ww1.goojara.to/mnkejb" title="Pressure (2026)">"#;
        let c = ITEM.captures(html).unwrap();
        assert_eq!((&c["id"], &c["title"]), ("mnkejb", "Pressure (2026)"));
        let m =
            r#"<a class="bcg" href="https://ww1.goojara.to/go.php?url=UysvWTR">Wootly <span>DVD"#;
        let c = MIRROR.captures(m).unwrap();
        assert_eq!(&c["host"], "Wootly");
        let chk = CHK
            .captures("_3chk('fbf628db','f80ada39643a5b97eb3944');")
            .unwrap();
        assert_eq!(
            (&chk["n"], &chk["v"]),
            ("fbf628db", "f80ada39643a5b97eb3944")
        );
    }
}
