//! Scrapers. Each source turns its config into a list of named stream URLs.
//!
//! To add a new kind of source, add a variant to `config::SourceConfig` and a
//! function here that returns `Vec<Discovered>`.

use std::collections::HashSet;

use anyhow::{Context, Result};
use futures::StreamExt;
use regex::Regex;
use scraper::{ElementRef, Html, Selector};
use tracing::{debug, warn};
use url::Url;

use crate::config::{HtmlSource, SourceConfig, StaticItem};
use crate::http::{Headers, Http};
use crate::naming::{Media, has_video_ext};
use crate::resolve::Resolve;

/// A stream URL found by a source, with the name it was listed under.
#[derive(Debug, Clone)]
pub struct Discovered {
    /// Release-style name to parse (`Show.S01E02.1080p`, `Movie (2001)`...).
    pub name: String,
    /// Enclosing folder names, outermost first (for index crawls).
    pub parents: Vec<String>,
    /// The stream, or (with `resolve`) a stable id for the item, such as its
    /// page on the site.
    pub url: Url,
    /// Set when the stream URL has to be looked up (and expires).
    pub resolve: Option<Resolve>,
    /// What the item is, when the source knows exactly (skips name parsing).
    pub media: Option<Media>,
}

impl Discovered {
    pub fn new(name: impl Into<String>, parents: Vec<String>, url: Url) -> Self {
        Self {
            name: name.into(),
            parents,
            url,
            resolve: None,
            media: None,
        }
    }

    /// An item whose stream is looked up through `resolve`; `id` is a stable
    /// URL for it (its page on the site).
    pub fn resolved(media: Media, id: Url, resolve: Resolve) -> Self {
        let name = match &media {
            Media::Movie {
                title,
                year: Some(y),
            } => format!("{title} ({y})"),
            Media::Movie { title, year: None } => title.clone(),
            Media::Episode {
                show,
                season,
                episode,
            } => format!("{show} S{season:02}E{episode:02}"),
        };
        Self {
            resolve: Some(resolve),
            media: Some(media),
            ..Self::new(name, vec![], id)
        }
    }
}

pub async fn discover(http: &Http, source: &SourceConfig) -> Result<Vec<Discovered>> {
    let headers = &source.common().headers;
    let mut found = match source {
        SourceConfig::Static { items, .. } => static_items(items)?,
        SourceConfig::M3u { url, .. } => m3u(http, &parse_url(url)?, headers).await?,
        SourceConfig::Index { url, max_depth, .. } => {
            index(http, &parse_url(url)?, *max_depth, headers).await?
        }
        SourceConfig::Html { html, .. } => html_source(http, html, headers).await?,
        SourceConfig::Site { .. } => crate::sites::discover(http, source).await?,
    };
    let mut seen = HashSet::new();
    found.retain(|d| seen.insert(d.url.clone()));
    Ok(found)
}

fn parse_url(s: &str) -> Result<Url> {
    Url::parse(s).with_context(|| format!("bad URL {s:?}"))
}

fn static_items(items: &[StaticItem]) -> Result<Vec<Discovered>> {
    items
        .iter()
        .map(|i| Ok(Discovered::new(i.title.clone(), vec![], parse_url(&i.url)?)))
        .collect()
}

async fn m3u(http: &Http, url: &Url, headers: &Headers) -> Result<Vec<Discovered>> {
    let text = http.get_text(url, headers).await?;
    Ok(parse_m3u(&text, url))
}

fn parse_m3u(text: &str, base: &Url) -> Vec<Discovered> {
    let mut out = Vec::new();
    let mut pending: Option<(String, Option<String>)> = None;
    for line in text.lines().map(str::trim) {
        if let Some(info) = line.strip_prefix("#EXTINF:") {
            let title = info
                .rsplit_once(',')
                .map(|(_, t)| t.trim().to_string())
                .unwrap_or_default();
            let group = attr_value(info, "group-title");
            pending = Some((title, group));
        } else if line.is_empty() || line.starts_with('#') {
            continue;
        } else if let Ok(u) = base.join(line) {
            let (title, group) = pending.take().unwrap_or_default();
            let name = if title.is_empty() {
                file_name(&u)
            } else {
                title
            };
            out.push(Discovered::new(name, group.into_iter().collect(), u));
        }
    }
    out
}

/// `key="value"` from an EXTINF line.
fn attr_value(info: &str, key: &str) -> Option<String> {
    let start = info.find(&format!("{key}=\""))? + key.len() + 2;
    let len = info[start..].find('"')?;
    Some(info[start..start + len].to_string()).filter(|s| !s.is_empty())
}

fn file_name(u: &Url) -> String {
    let last = u
        .path_segments()
        .and_then(|mut s| s.next_back())
        .unwrap_or("");
    percent_decode(last)
}

fn percent_decode(s: &str) -> String {
    url::form_urlencoded::parse(format!("x={}", s.replace('+', "%2B")).as_bytes())
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_else(|| s.to_string())
}

/// Crawl a web server's directory listing.
async fn index(
    http: &Http,
    root: &Url,
    max_depth: u32,
    headers: &Headers,
) -> Result<Vec<Discovered>> {
    let mut root = root.clone();
    if !root.path().ends_with('/') {
        root.set_path(&format!("{}/", root.path()));
    }
    let mut out = Vec::new();
    let mut visited = HashSet::new();
    let mut queue = vec![(root.clone(), Vec::<String>::new(), 0u32)];
    let link = Selector::parse("a[href]").unwrap();

    while let Some((dir, parents, depth)) = queue.pop() {
        if !visited.insert(dir.clone()) {
            continue;
        }
        let html = match http.get_text(&dir, headers).await {
            Ok(h) => h,
            // The root failing fails the source; a broken subfolder doesn't.
            Err(e) if depth > 0 => {
                warn!("index: skipping {dir}: {e:#}");
                continue;
            }
            Err(e) => return Err(e),
        };
        let doc = Html::parse_document(&html);
        for a in doc.select(&link) {
            let Some(href) = a.value().attr("href") else {
                continue;
            };
            if href.starts_with('?') || href.starts_with('#') {
                continue;
            }
            let Ok(u) = dir.join(href) else { continue };
            // Stay below the folder being listed (skips "../" and absolute links elsewhere).
            if !u.as_str().starts_with(dir.as_str()) || u == dir {
                continue;
            }
            if u.path().ends_with('/') {
                if depth < max_depth {
                    let mut p = parents.clone();
                    p.push(percent_decode(
                        u.path()
                            .trim_end_matches('/')
                            .rsplit('/')
                            .next()
                            .unwrap_or(""),
                    ));
                    queue.push((u, p, depth + 1));
                }
            } else if has_video_ext(u.path()) {
                out.push(Discovered::new(file_name(&u), parents.clone(), u));
            }
        }
    }
    Ok(out)
}

async fn html_source(http: &Http, cfg: &HtmlSource, headers: &Headers) -> Result<Vec<Discovered>> {
    let item_sel = selector(&cfg.item_selector)?;
    let title_sel = cfg.title_selector.as_deref().map(selector).transpose()?;
    let next_sel = cfg
        .next_page_selector
        .as_deref()
        .map(selector)
        .transpose()?;

    // 1. Listing pages -> (name, link)
    let mut items: Vec<(String, Url)> = Vec::new();
    for start in &cfg.pages {
        let mut page = Some(parse_url(start)?);
        let mut n = 0;
        while let Some(url) = page.take() {
            if n >= cfg.max_pages {
                break;
            }
            n += 1;
            let html = http.get_text(&url, headers).await?;
            let doc = Html::parse_document(&html);
            for el in doc.select(&item_sel) {
                let Some(link) = el
                    .value()
                    .attr(&cfg.item_attr)
                    .and_then(|h| url.join(h).ok())
                else {
                    continue;
                };
                let name = item_name(el, title_sel.as_ref(), &cfg.title_from, &link);
                items.push((name, link));
            }
            if let Some(sel) = &next_sel {
                page = doc
                    .select(sel)
                    .next()
                    .and_then(|a| a.value().attr("href"))
                    .and_then(|h| url.join(h).ok());
            }
        }
    }
    debug!("html: {} item links", items.len());

    if !cfg.follow {
        return Ok(items
            .into_iter()
            .map(|(name, url)| Discovered::new(name, vec![], url))
            .collect());
    }

    // 2. Detail pages -> media URL
    let media_sel = selector(&cfg.media_selector)?;
    let media_re = cfg
        .media_regex
        .as_deref()
        .map(Regex::new)
        .transpose()
        .context("media_regex")?;
    let results = futures::stream::iter(items)
        .map(|(name, page)| {
            let (media_sel, media_re) = (&media_sel, &media_re);
            async move {
                match find_media(
                    http,
                    &page,
                    media_sel,
                    &cfg.media_attr,
                    media_re.as_ref(),
                    headers,
                )
                .await
                {
                    Ok(Some(url)) => Some(Discovered::new(name, vec![], url)),
                    Ok(None) => {
                        warn!("html: no media URL on {page}");
                        None
                    }
                    Err(e) => {
                        warn!("html: {e:#}");
                        None
                    }
                }
            }
        })
        .buffer_unordered(cfg.follow_concurrency.max(1))
        .collect::<Vec<_>>()
        .await;
    Ok(results.into_iter().flatten().collect())
}

fn selector(s: &str) -> Result<Selector> {
    Selector::parse(s).map_err(|e| anyhow::anyhow!("bad CSS selector {s:?}: {e}"))
}

fn item_name(el: ElementRef, title_sel: Option<&Selector>, title_from: &str, link: &Url) -> String {
    let text = |e: ElementRef| {
        e.text()
            .collect::<Vec<_>>()
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    if let Some(t) = title_sel
        .and_then(|s| el.select(s).next())
        .map(text)
        .filter(|t| !t.is_empty())
    {
        return t;
    }
    let name = match title_from.strip_prefix("attr:") {
        Some(attr) => el.value().attr(attr).map(str::to_owned).unwrap_or_default(),
        None if title_from == "url" => file_name(link),
        None => text(el),
    };
    if name.trim().is_empty() {
        file_name(link)
    } else {
        name
    }
}

async fn find_media(
    http: &Http,
    page: &Url,
    sel: &Selector,
    attr: &str,
    re: Option<&Regex>,
    headers: &Headers,
) -> Result<Option<Url>> {
    let html = http.get_text(page, headers).await?;
    let from_dom = {
        let doc = Html::parse_document(&html);
        doc.select(sel)
            .filter_map(|e| e.value().attr(attr))
            .find_map(|v| page.join(v).ok())
    };
    if from_dom.is_some() {
        return Ok(from_dom);
    }
    Ok(re.and_then(|re| {
        re.captures_iter(&html).find_map(|c| {
            let m = c.get(1).or_else(|| c.get(0))?;
            page.join(&m.as_str().replace("\\/", "/")).ok()
        })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn m3u_parsing() {
        let base = Url::parse("https://host/list/playlist.m3u").unwrap();
        let text = "#EXTM3U\n#EXTINF:-1 tvg-id=\"x\" group-title=\"Cartoons\",Big Buck Bunny (2008)\nhttps://cdn/bbb.mp4\n\n#EXTINF:-1,\nrel/Sintel%20(2010).mkv\n";
        let d = parse_m3u(text, &base);
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].name, "Big Buck Bunny (2008)");
        assert_eq!(d[0].parents, vec!["Cartoons".to_string()]);
        assert_eq!(
            d[1].url.as_str(),
            "https://host/list/rel/Sintel%20(2010).mkv"
        );
        assert_eq!(d[1].name, "Sintel (2010).mkv");
    }
}
