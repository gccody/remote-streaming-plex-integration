//! Generic catalog readers: turn a site's listing pages into TMDB titles.

use std::collections::HashSet;

use anyhow::{Result, bail};
use futures::StreamExt;
use regex::Regex;
use serde_json::Value;
use tracing::{debug, warn};

use super::tmdb::{Media, Title, is_tv_word};
use super::{Ctx, Lister, Pages};

/// Never read more than this many pages of one listing.
const MAX_PAGES: u32 = 200;

pub async fn list(ctx: &Ctx<'_>, lister: &Lister) -> Result<Vec<Title>> {
    let entries = match lister {
        Lister::Json(e)
        | Lister::Links(e, _)
        | Lister::Mapple(e)
        | Lister::Hdtoday(e)
        | Lister::Astro(e) => *e,
        Lister::Pages(p) => p.listings,
    };
    // mapple's TMDB proxy wants a short-lived key minted in a cookie session.
    let mapple = match lister {
        Lister::Mapple(_) => Some(super::mapple::Catalog::new(ctx).await?),
        _ => None,
    };
    let mut per_listing = Vec::new();
    let mut errors = Vec::new();
    for (url, kind) in entries {
        if *kind == Media::Movie && !ctx.movies || *kind == Media::Tv && !ctx.shows {
            continue;
        }
        let r = match lister {
            Lister::Json(_) => paged(ctx, url, |text| from_json(text, *kind)).await,
            Lister::Links(_, re) => {
                let re = Regex::new(re)?;
                paged(ctx, url, |text| from_links(text, &re, *kind)).await
            }
            Lister::Pages(p) => from_item_pages(ctx, url, p, *kind).await,
            Lister::Mapple(_) => {
                let m = mapple.as_ref().expect("minted above");
                paged_by(
                    ctx,
                    url,
                    async |u| m.get(u).await,
                    |text| from_json(text, *kind),
                )
                .await
            }
            Lister::Hdtoday(_) => super::hdtoday::list(ctx, url, *kind).await,
            Lister::Astro(_) => {
                paged_by(
                    ctx,
                    url,
                    async |u| astro_action(ctx, u).await,
                    |text| from_json(text, *kind),
                )
                .await
            }
        };
        match r {
            Ok(t) => per_listing.push(t),
            Err(e) => {
                warn!("{}: {url}: {e:#}", ctx.preset.id);
                errors.push(e);
            }
        }
    }
    if per_listing.is_empty()
        && let Some(e) = errors.pop()
    {
        return Err(e);
    }
    Ok(interleave(per_listing))
}

/// Round-robin over the listings so movies and shows both make the cut.
fn interleave(lists: Vec<Vec<Title>>) -> Vec<Title> {
    let mut iters: Vec<_> = lists.into_iter().map(Vec::into_iter).collect();
    let mut out = Vec::new();
    loop {
        let mut any = false;
        for it in &mut iters {
            if let Some(t) = it.next() {
                out.push(t);
                any = true;
            }
        }
        if !any {
            return out;
        }
    }
}

/// Fetch `{page}` = 1, 2, ... until a page adds nothing new or enough titles
/// were found. A URL without `{page}` is fetched once.
async fn paged(
    ctx: &Ctx<'_>,
    template: &str,
    parse: impl Fn(&str) -> Vec<Title>,
) -> Result<Vec<Title>> {
    paged_by(ctx, template, async |u| ctx.get(u).await, parse).await
}

/// POST an Astro action: `u` is `<action path>#<JSON body>`. The answer is
/// devalue-encoded; it's returned as plain JSON.
async fn astro_action(ctx: &Ctx<'_>, u: &str) -> Result<String> {
    let (path, body) = u
        .split_once('#')
        .ok_or_else(|| anyhow::anyhow!("no action body in {u:?}"))?;
    let url = ctx.url(path)?;
    let origin = url.origin().ascii_serialization();
    let resp = ctx
        .http
        .client
        .post(url.clone())
        .headers(crate::http::Http::header_map(ctx.headers)?)
        .header("Content-Type", "application/json")
        .header("Origin", &origin)
        .header("Referer", format!("{origin}/"))
        .body(body.to_string())
        .send()
        .await
        .map_err(|e| anyhow::Error::new(e).context(format!("POST {url}")))?;
    if !resp.status().is_success() {
        bail!("POST {url}: HTTP {}", resp.status());
    }
    let text = resp.text().await?;
    let decoded = devalue(&text).ok_or_else(|| anyhow::anyhow!("POST {url}: not devalue JSON"))?;
    Ok(decoded.to_string())
}

/// Decode devalue's flat form: element 0 is the root and every value inside
/// an object or array is the index of another element. Special values
/// (negative indices, `["Date", ...]` and the like) become null.
pub(super) fn devalue(text: &str) -> Option<Value> {
    fn at(all: &[Value], i: &Value, depth: u32) -> Value {
        let Some(i) = i.as_u64().and_then(|i| all.get(i as usize)) else {
            return Value::Null;
        };
        if depth > 64 {
            return Value::Null;
        }
        match i {
            Value::Object(o) => Value::Object(
                o.iter()
                    .map(|(k, v)| (k.clone(), at(all, v, depth + 1)))
                    .collect(),
            ),
            Value::Array(a) if a.first().is_some_and(Value::is_string) => Value::Null,
            Value::Array(a) => Value::Array(a.iter().map(|v| at(all, v, depth + 1)).collect()),
            v => v.clone(),
        }
    }
    let all: Vec<Value> = serde_json::from_str(text).ok()?;
    if all.is_empty() {
        return None;
    }
    Some(at(&all, &Value::from(0), 0))
}

/// [`paged`] with a custom fetch.
pub async fn paged_by(
    ctx: &Ctx<'_>,
    template: &str,
    fetch: impl AsyncFn(&str) -> Result<String>,
    parse: impl Fn(&str) -> Vec<Title>,
) -> Result<Vec<Title>> {
    let mut out: Vec<Title> = Vec::new();
    let mut seen = HashSet::new();
    for page in 1..=MAX_PAGES {
        let url = template.replace("{page}", &page.to_string());
        let text = match fetch(&url).await {
            Ok(t) => t,
            Err(e) if page > 1 => {
                debug!("{}: stopping at {url}: {e:#}", ctx.preset.id);
                break;
            }
            Err(e) => return Err(e),
        };
        let before = out.len();
        for t in parse(&text) {
            if seen.insert((t.tv, t.tmdb, t.episode)) {
                out.push(t);
            }
        }
        if out.len() == before || out.len() >= ctx.limit || !template.contains("{page}") {
            break;
        }
    }
    Ok(out)
}

/// Titles in TMDB-shaped JSON: any object with a numeric `id`, a
/// `title`/`name`, and something only a title has (a date, year, poster or
/// media type), wherever it sits in the document.
fn from_json(text: &str, kind: Media) -> Vec<Title> {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    walk(&v, kind, &mut out);
    out
}

fn walk(v: &Value, kind: Media, out: &mut Vec<Title>) {
    match v {
        Value::Array(a) => a.iter().for_each(|x| walk(x, kind, out)),
        Value::Object(o) => {
            if let Some(t) = json_title(o, kind) {
                out.push(t);
                return;
            }
            o.values().for_each(|x| walk(x, kind, out));
        }
        _ => {}
    }
}

fn json_title(o: &serde_json::Map<String, Value>, kind: Media) -> Option<Title> {
    let id = match o.get("id")? {
        Value::Number(n) => n.as_u64()?,
        Value::String(s) => s.parse().ok()?,
        _ => return None,
    };
    let name = o
        .get("title")
        .or_else(|| o.get("name"))
        .and_then(Value::as_str)?;
    let is_title = [
        "release_date",
        "first_air_date",
        "date",
        "year",
        "media_type",
        "mediaType",
        "type",
        "poster_path",
        "poster",
    ]
    .iter()
    .any(|k| o.contains_key(*k));
    if !is_title {
        return None;
    }
    let declared = ["media_type", "mediaType", "type"]
        .iter()
        .find_map(|k| o.get(*k)?.as_str())
        .and_then(is_tv_word);
    let tv = match (declared, kind) {
        (Some(tv), _) => tv,
        (None, Media::Tv) => true,
        (None, Media::Movie) => false,
        // No hint: TMDB shows have `first_air_date`.
        (None, Media::Infer) => o.contains_key("first_air_date"),
    };
    // People and collections show up in "trending/all" style lists.
    if declared.is_none()
        && ["media_type", "mediaType"]
            .iter()
            .any(|k| o.get(*k).and_then(Value::as_str).is_some())
    {
        return None;
    }
    let year = match o.get("year") {
        Some(Value::Number(n)) => n.as_u64().and_then(|y| u16::try_from(y).ok()),
        Some(Value::String(s)) => s.get(..4).and_then(|y| y.parse().ok()),
        _ => ["release_date", "first_air_date", "date"]
            .iter()
            .find_map(|k| o.get(*k)?.as_str()?.get(..4)?.parse().ok()),
    };
    Some(Title {
        name: Some(name.to_string()),
        year,
        ..Title::new(id, tv)
    })
}

fn from_links(text: &str, re: &Regex, kind: Media) -> Vec<Title> {
    re.captures_iter(text)
        .filter_map(|c| {
            let id = c.name("id")?.as_str().parse().ok()?;
            let tv = c
                .name("kind")
                .and_then(|k| is_tv_word(k.as_str()))
                .unwrap_or(kind == Media::Tv);
            let name = c
                .name("title")
                .map(|t| html_decode(t.as_str()))
                .filter(|t| !t.is_empty());
            let year = c.name("year").and_then(|y| y.as_str().parse().ok());
            Some(Title {
                name,
                year,
                ..Title::new(id, tv)
            })
        })
        .collect()
}

/// Listing pages -> item page URLs -> the TMDB id on each item page.
async fn from_item_pages(
    ctx: &Ctx<'_>,
    template: &str,
    pages: &Pages,
    kind: Media,
) -> Result<Vec<Title>> {
    let link_re = Regex::new(pages.link)?;
    let id_re = &Regex::new(pages.id)?;
    // 1. Item URLs, page by page, until there are enough.
    let mut links = Vec::new();
    let mut seen = HashSet::new();
    for page in 1..=MAX_PAGES {
        let url = template.replace("{page}", &page.to_string());
        let text = match ctx.get(&url).await {
            Ok(t) => t.replace("\\/", "/"),
            Err(e) if page > 1 => {
                debug!("{}: stopping at {url}: {e:#}", ctx.preset.id);
                break;
            }
            Err(e) => return Err(e),
        };
        let page_url = ctx.url(&url)?;
        let before = links.len();
        for c in link_re.captures_iter(&text) {
            // (url, is a show page)
            let (href, show) = match c.name("show") {
                Some(m) => (format!("{}{}", m.as_str(), pages.show_suffix), true),
                None => {
                    let m = (1..c.len()).find_map(|i| c.get(i)).or_else(|| c.get(0));
                    (m.unwrap().as_str().to_string(), false)
                }
            };
            if let Ok(u) = page_url.join(&html_decode(&href))
                && seen.insert(u.clone())
            {
                links.push((u, show));
            }
        }
        if links.len() == before || links.len() >= ctx.limit || !template.contains("{page}") {
            break;
        }
    }
    if links.is_empty() {
        bail!("no item links found");
    }
    links.truncate(ctx.limit);

    // 2. Each item page carries the TMDB id.
    let titles = futures::stream::iter(links)
        .map(|(u, show)| async move {
            let html = match ctx.http.get_text(&u, ctx.headers).await {
                Ok(h) => h,
                Err(e) => {
                    debug!("{}: {e:#}", ctx.preset.id);
                    return None;
                }
            };
            let c = id_re.captures(&html)?;
            if show && let Some(id) = c.name("id").and_then(|m| m.as_str().parse().ok()) {
                return Some(Title::new(id, true));
            }
            let num = |g: &str| c.name(g).and_then(|m| m.as_str().parse::<u64>().ok());
            if let Some(tv_id) = num("tv") {
                let s = u32::try_from(num("s")?).ok()?;
                let e = u32::try_from(num("e")?).ok()?;
                return Some(Title {
                    episode: Some((s, e)),
                    ..Title::new(tv_id, true)
                });
            }
            let id = num("id")?;
            let tv = c
                .name("kind")
                .and_then(|k| is_tv_word(k.as_str()))
                .unwrap_or(kind == Media::Tv);
            let episode = num("s")
                .zip(num("e"))
                .and_then(|(s, e)| Some((u32::try_from(s).ok()?, u32::try_from(e).ok()?)));
            Some(Title {
                episode,
                ..Title::new(id, tv)
            })
        })
        .buffered(6)
        .collect::<Vec<_>>()
        .await;
    let titles: Vec<Title> = titles.into_iter().flatten().collect();
    if titles.is_empty() {
        bail!("no TMDB ids on the item pages");
    }
    Ok(titles)
}

pub(super) fn html_decode(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#039;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_devalue() {
        let text = r#"[{"results":1,"totalPages":7},[2],{"id":3,"title":4,"release_date":5,"video":6},27,"Fear","2026-01-02",false,500]"#;
        let v = devalue(text).unwrap();
        assert_eq!(v["results"][0]["id"], 27);
        assert_eq!(v["results"][0]["title"], "Fear");
        // Every object value is an index, numbers included.
        assert_eq!(v["totalPages"], 500);
        let titles = from_json(&v.to_string(), Media::Movie);
        assert_eq!(titles.len(), 1);
        assert_eq!(titles[0].tmdb, 27);
    }

    #[test]
    fn reads_tmdb_shaped_json() {
        let j = r#"{"page":1,"results":[
            {"id":550,"title":"Fight Club","release_date":"1999-10-15","genre_ids":[18]},
            {"id":1396,"name":"Breaking Bad","first_air_date":"2008-01-20"},
            {"id":"27205","title":"Inception","year":"2010","mediaType":"movie"},
            {"id":5,"name":"Drama"}
        ]}"#;
        let t = from_json(j, Media::Infer);
        assert_eq!(t.len(), 3);
        assert_eq!((t[0].tmdb, t[0].tv, t[0].year), (550, false, Some(1999)));
        assert_eq!((t[1].tmdb, t[1].tv), (1396, true));
        assert_eq!((t[2].tmdb, t[2].year), (27205, Some(2010)));
        // cno.to's browse format
        let j = r#"{"results":[{"type":"tv","id":33238,"title":"Running Man","year":2010}]}"#;
        let t = from_json(j, Media::Movie);
        assert!(t[0].tv);
    }

    #[test]
    fn reads_link_ids() {
        let re = Regex::new(r#"data-type="(?P<kind>movie|tv)"\s+data-id="(?P<id>\d+)"\s+data-title="(?P<title>[^"]*)"\s+data-year="(?P<year>\d*)""#).unwrap();
        let html = r#"<article data-type="tv" data-id="1399" data-title="Game of Thrones" data-year="2011">"#;
        let t = from_links(html, &re, Media::Movie);
        assert_eq!(t[0].tmdb, 1399);
        assert!(t[0].tv);
        assert_eq!(t[0].name.as_deref(), Some("Game of Thrones"));
        assert_eq!(t[0].year, Some(2011));
    }

    #[test]
    fn interleaves_listings() {
        let a = vec![Title::new(1, false), Title::new(2, false)];
        let b = vec![Title::new(9, true)];
        let ids: Vec<u64> = interleave(vec![a, b]).iter().map(|t| t.tmdb).collect();
        assert_eq!(ids, vec![1, 9, 2]);
    }
}
