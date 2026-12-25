//! Late-bound streams.
//!
//! Streaming sites rarely link a file directly: a title is played through an
//! embed provider that hands out short-lived, signed stream URLs. Such items
//! carry a [`Resolve`] instead of a fixed URL. The catalog resolves it when it
//! refreshes, and the reader resolves it again when the signed URL expires.

use std::fmt;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::debug;
use url::Url;

use crate::http::{Headers, Http, Probe};

/// How to find an item's stream.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "via", rename_all = "snake_case")]
pub enum Resolve {
    /// A movie or episode by TMDB id, looked up through embed providers in order.
    Tmdb {
        tmdb: u64,
        /// (season, episode) for TV.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        episode: Option<(u32, u32)>,
        providers: Vec<Provider>,
        /// Expected running time in minutes, to reject previews and trailers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        runtime: Option<u32>,
    },
    /// A site-specific lookup, handled by `sites::resolve`.
    Site { preset: String, key: String },
    /// A plain URL (one's own server): "looking it up" is trying it again.
    Direct {
        url: Url,
        #[serde(default, skip_serializing_if = "Headers::is_empty")]
        headers: Headers,
    },
}

/// Embed providers that hand out playable streams over plain HTTP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    /// cno.to's own HLS servers (up to 4K, audio muxed in).
    Cno,
    /// player.cinezo.live's backend: a direct MKV remux, or fMP4 HLS.
    Punkflix,
    /// vidrock.net: AES-GCM-wrapped HLS URLs.
    Vidrock,
    /// embed.vidrift.net: HLS (MPEG-TS served as .jpg).
    Vidrift,
    /// braflix.dev: a direct MP4 from the MovieBox CDN.
    Braflix,
    /// cinemaos.live's download API: direct MKV/MP4 files (often over quota).
    Cinemaos,
    /// mapple.fun's stream API (proof-of-work sessions): MPEG-TS HLS up to
    /// 1080p with URLs signed for about a year.
    Mapple,
}

impl Provider {
    pub const ALL: [Self; 7] = [
        Self::Cno,
        Self::Mapple,
        Self::Punkflix,
        Self::Vidrock,
        Self::Vidrift,
        Self::Braflix,
        Self::Cinemaos,
    ];
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = serde_json::to_value(self).ok();
        f.write_str(s.as_ref().and_then(Value::as_str).unwrap_or("?"))
    }
}

/// The providers tried for TMDB titles when a site doesn't name its own,
/// best quality first.
pub const DEFAULT_PROVIDERS: &[Provider] = &[
    Provider::Cno,
    Provider::Mapple,
    Provider::Punkflix,
    Provider::Vidrock,
    Provider::Vidrift,
    Provider::Braflix,
];

/// One stream a provider offered.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub url: Url,
    /// Headers the stream host wants (usually a Referer).
    pub headers: Headers,
    pub label: String,
}

impl Candidate {
    pub fn new(url: Url, label: impl Into<String>) -> Self {
        Self {
            url,
            headers: Headers::new(),
            label: label.into(),
        }
    }

    pub fn header(mut self, k: &str, v: &str) -> Self {
        self.headers.insert(k.into(), v.into());
        self
    }
}

/// A resolved, probed stream.
#[derive(Debug, Clone)]
pub struct Opened {
    pub url: Url,
    pub headers: Headers,
    pub probe: Probe,
    pub label: String,
}

/// Resolve `r` and probe candidates until one plays. With `want_size`, only a
/// stream of exactly that size is accepted (re-resolving a file Plex already
/// knows must give the same bytes).
pub async fn open(
    http: &Http,
    r: &Resolve,
    base_headers: &Headers,
    want_size: Option<u64>,
) -> Result<Opened> {
    let mut errors = Vec::new();
    match r {
        Resolve::Tmdb {
            tmdb,
            episode,
            providers,
            runtime,
        } => {
            let want = Want {
                size: want_size,
                runtime: *runtime,
            };
            for p in providers {
                match candidates(http, *p, *tmdb, *episode).await {
                    Ok(c) => {
                        let name = p.to_string();
                        if let Some(o) =
                            probe_first(http, &name, c, base_headers, want, &mut errors).await
                        {
                            return Ok(o);
                        }
                    }
                    Err(e) => errors.push(format!("{p}: {e:#}")),
                }
            }
        }
        Resolve::Site { preset, key } => match crate::sites::resolve(http, preset, key).await {
            Ok(c) => {
                let want = Want {
                    size: want_size,
                    runtime: None,
                };
                if let Some(o) = probe_first(http, preset, c, base_headers, want, &mut errors).await
                {
                    return Ok(o);
                }
            }
            Err(e) => errors.push(format!("{preset}: {e:#}")),
        },
        Resolve::Direct { url, headers } => {
            let c = Candidate {
                url: url.clone(),
                headers: headers.clone(),
                label: String::new(),
            };
            let want = Want {
                size: want_size,
                runtime: None,
            };
            if let Some(o) =
                probe_first(http, "direct", vec![c], base_headers, want, &mut errors).await
            {
                return Ok(o);
            }
        }
    }
    if errors.is_empty() {
        bail!("no stream found");
    }
    bail!("no playable stream ({})", errors.join("; "))
}

/// What an acceptable stream looks like.
#[derive(Clone, Copy)]
struct Want {
    /// Exactly this many bytes (re-resolving a known file).
    size: Option<u64>,
    /// About this long, in minutes (when the stream's length is known).
    runtime: Option<u32>,
}

/// Probe candidates in order; the first acceptable one wins.
async fn probe_first(
    http: &Http,
    name: &str,
    cands: Vec<Candidate>,
    base_headers: &Headers,
    want: Want,
    errors: &mut Vec<String>,
) -> Option<Opened> {
    let want_size = want.size;
    if cands.is_empty() {
        errors.push(format!("{name}: nothing offered"));
    }
    for c in cands {
        let mut headers = base_headers.clone();
        headers.extend(c.headers.clone());
        let shown = format!("{name} {}", c.label).trim().to_owned();
        let started = std::time::Instant::now();
        let probed = http.probe(&c.url, &headers).await;
        debug!(
            "{shown}: probed in {:.1}s ({}): {}",
            started.elapsed().as_secs_f64(),
            if probed.is_ok() { "ok" } else { "failed" },
            c.url
        );
        match probed {
            Ok(p) if is_preview(p.duration, want.runtime) => errors.push(format!(
                "{shown}: only {:.0} min long, expected about {} (a preview?)",
                p.duration.unwrap_or(0.0) / 60.0,
                want.runtime.unwrap_or(0)
            )),
            Ok(p) if want_size.is_none_or(|w| w == p.size) => {
                debug!("{shown}: {} bytes from {}", p.size, c.url);
                return Some(Opened {
                    url: c.url,
                    headers: c.headers,
                    probe: p,
                    label: shown,
                });
            }
            Ok(p) => errors.push(format!(
                "{shown}: size changed ({} != {})",
                p.size,
                want_size.unwrap_or(0)
            )),
            Err(e) => errors.push(format!("{shown}: {e:#}")),
        }
    }
    None
}

/// A stream much shorter than the title's running time is a trailer, a
/// preview cut or an ad, not the title.
fn is_preview(duration: Option<f64>, runtime_min: Option<u32>) -> bool {
    match (duration, runtime_min) {
        (Some(d), Some(rt)) if rt > 0 => d < f64::from(rt) * 60.0 * 0.6,
        _ => false,
    }
}

/// `movie/{id}` or `tv/{id}/{s}/{e}`.
fn path(tmdb: u64, ep: Option<(u32, u32)>) -> String {
    match ep {
        Some((s, e)) => format!("tv/{tmdb}/{s}/{e}"),
        None => format!("movie/{tmdb}"),
    }
}

fn hdrs(pairs: &[(&str, &str)]) -> Headers {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Headers a Chromium browser sends, which some providers' WAFs insist on.
pub fn browser_headers(dest: &str, mode: &str, site: &str) -> Headers {
    hdrs(&[
        (
            "sec-ch-ua",
            "\"Chromium\";v=\"131\", \"Not_A Brand\";v=\"24\"",
        ),
        ("sec-ch-ua-mobile", "?0"),
        ("sec-ch-ua-platform", "\"Linux\""),
        ("sec-fetch-dest", dest),
        ("sec-fetch-mode", mode),
        ("sec-fetch-site", site),
    ])
}

async fn get_json(http: &Http, url: &str, headers: &Headers) -> Result<Value> {
    let url = Url::parse(url)?;
    let text = http.get_text(&url, headers).await?;
    serde_json::from_str(&text).with_context(|| format!("{url}: not JSON"))
}

async fn candidates(
    http: &Http,
    p: Provider,
    tmdb: u64,
    ep: Option<(u32, u32)>,
) -> Result<Vec<Candidate>> {
    match p {
        Provider::Cno => cno(tmdb, ep),
        Provider::Punkflix => punkflix(http, tmdb, ep).await,
        Provider::Vidrock => vidrock(http, tmdb, ep).await,
        Provider::Vidrift => vidrift(http, tmdb, ep).await,
        Provider::Braflix => braflix(http, tmdb, ep).await,
        Provider::Cinemaos => cinemaos(http, tmdb, ep).await,
        Provider::Mapple => mapple(http, tmdb, ep).await,
    }
}

/// cno.to's server 21 answers with an HLS master (or 404 "Not on this server").
/// Server 20 is skipped: its audio is a separate rendition.
fn cno(tmdb: u64, ep: Option<(u32, u32)>) -> Result<Vec<Candidate>> {
    let url = Url::parse(&format!("https://cno.to/api/s/21/{}?v=3", path(tmdb, ep)))?;
    Ok(vec![Candidate::new(url, "server 21")])
}

async fn punkflix(http: &Http, tmdb: u64, ep: Option<(u32, u32)>) -> Result<Vec<Candidate>> {
    const REFERER: &str = "https://player.cinezo.live/";
    let v = get_json(
        http,
        &format!("https://punkflix.net/{}.json", path(tmdb, ep)),
        &hdrs(&[("Referer", REFERER)]),
    )
    .await?;
    let stream = &v["stream"];
    let mut out = Vec::new();
    // The remux is a single MKV with Range support: the best fit for Plex.
    for (key, label) in [("remux", "remux"), ("hls", "hls")] {
        if let Some(u) = stream[key].as_str().and_then(|s| Url::parse(s).ok()) {
            out.push(Candidate::new(u, label).header("Referer", REFERER));
        }
    }
    Ok(out)
}

/// The AES-256-GCM key in vidrock.net's player bundle.
const VIDROCK_KEY: &str = "7f3e9c2a8b5d1f4e6a9c3b7d2e5f8a1c4b6d9e2f5a8c1b4d7e9f2a5c8b1d4e7f";

async fn vidrock(http: &Http, tmdb: u64, ep: Option<(u32, u32)>) -> Result<Vec<Candidate>> {
    let v = get_json(
        http,
        &format!("https://vidrock.net/api/{}", path(tmdb, ep)),
        &hdrs(&[("Referer", "https://vidrock.net/")]),
    )
    .await?;
    let servers = v
        .as_object()
        .ok_or_else(|| anyhow!("unexpected response"))?;
    let mut out: Vec<(bool, Candidate)> = Vec::new();
    for (name, s) in servers {
        let Some(enc) = s["url"].as_str().filter(|u| !u.is_empty()) else {
            continue;
        };
        let url = match vidrock_decrypt(enc) {
            Ok(u) => u,
            Err(e) => {
                debug!("vidrock {name}: {e:#}");
                continue;
            }
        };
        let Ok(url) = Url::parse(&url) else { continue };
        let english = s["language"]
            .as_str()
            .is_some_and(|l| l.eq_ignore_ascii_case("english"));
        out.push((
            english,
            Candidate::new(url, name.as_str())
                .header("Referer", "https://vidrock.net/")
                .header("Origin", "https://vidrock.net"),
        ));
    }
    // English first, keeping the provider's order otherwise.
    out.sort_by_key(|(en, _)| !en);
    Ok(out.into_iter().map(|(_, c)| c).collect())
}

fn vidrock_decrypt(enc: &str) -> Result<String> {
    let data = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(enc.trim_end_matches('='))
        .context("base64")?;
    if data.len() < 12 + 16 {
        bail!("ciphertext too short");
    }
    let key = hex_decode(VIDROCK_KEY)?;
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| anyhow!("{e}"))?;
    let plain = cipher
        .decrypt(Nonce::from_slice(&data[..12]), &data[12..])
        .map_err(|_| anyhow!("AES-GCM decryption failed (key changed?)"))?;
    Ok(String::from_utf8(plain)?)
}

pub fn hex_decode(s: &str) -> Result<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        bail!("odd-length hex");
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).context("hex"))
        .collect()
}

async fn vidrift(http: &Http, tmdb: u64, ep: Option<(u32, u32)>) -> Result<Vec<Candidate>> {
    let p = path(tmdb, ep);
    let embed = format!("https://embed.vidrift.net/embed/{p}");
    let mut h = browser_headers("iframe", "navigate", "cross-site");
    h.insert(
        "Accept".into(),
        "text/html,application/xhtml+xml,*/*;q=0.8".into(),
    );
    let html = http.get_text(&Url::parse(&embed)?, &h).await?;
    let meta = html
        .split_once("var embedMeta = ")
        .map(|(_, rest)| rest)
        .ok_or_else(|| anyhow!("no embedMeta on the embed page"))?;
    let meta: Value = serde_json::Deserializer::from_str(meta)
        .into_iter::<Value>()
        .next()
        .ok_or_else(|| anyhow!("empty embedMeta"))??;
    let token = meta["playbackToken"]
        .as_str()
        .ok_or_else(|| anyhow!("no playbackToken"))?;
    let parent = meta["parent"].as_str().unwrap_or("");
    let off: Vec<&str> = meta["off"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let mut api_h = browser_headers("empty", "cors", "same-origin");
    api_h.insert("Referer".into(), embed.clone());
    let mut out = Vec::new();
    // titan: raw MPEG-TS HLS; vela/atlas: proxied HLS. (lyra is bound to the
    // provider's own IP and orion/bigbang were empty.)
    for provider in ["titan", "vela"] {
        if off.contains(&provider) {
            continue;
        }
        let mut url = Url::parse(&format!("https://embed.vidrift.net/api/source/{p}"))?;
        url.query_pairs_mut()
            .append_pair("token", token)
            .append_pair("provider", provider)
            .append_pair("parent", parent);
        let v: Value = match http.get_text(&url, &api_h).await {
            Ok(t) => serde_json::from_str(&t).unwrap_or(Value::Null),
            Err(e) => {
                debug!("vidrift {provider}: {e:#}");
                continue;
            }
        };
        for s in v["streams"].as_array().into_iter().flatten() {
            let u = s["url"].as_str().or_else(|| s["proxyUrl"].as_str());
            if let Some(u) = u.and_then(|u| Url::parse(u).ok()) {
                out.push(Candidate::new(u, provider));
            }
        }
    }
    Ok(out)
}

pub const MAPPLE: &str = "https://mapple.fun";

/// POST JSON to mapple.fun the way its pages do.
pub async fn mapple_post(
    c: &reqwest::Client,
    referer: &str,
    path: &str,
    body: &Value,
) -> Result<Value> {
    let resp = c
        .post(format!("{MAPPLE}{path}"))
        .header("Origin", MAPPLE)
        .header("Referer", referer)
        .header("Accept", "application/json")
        .json(body)
        .send()
        .await
        .with_context(|| format!("POST mapple {path}"))?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        bail!(
            "POST mapple {path}: HTTP {status}: {}",
            text.chars().take(120).collect::<String>()
        );
    }
    serde_json::from_str(&text).with_context(|| format!("mapple {path}: not JSON"))
}

/// Visit a mapple page so the session cookies are set.
/// It's the first request of a session, so retry a connect that times out.
pub async fn mapple_visit(c: &reqwest::Client, page: &str) -> Result<()> {
    for attempt in 1..=3u64 {
        let sent = c
            .get(page)
            .header("Accept", "text/html,*/*;q=0.8")
            .send()
            .await;
        match sent {
            Ok(r) => {
                r.error_for_status()?.bytes().await?;
                return Ok(());
            }
            Err(e) if (e.is_connect() || e.is_timeout()) && attempt < 3 => {
                tokio::time::sleep(std::time::Duration::from_millis(500 * attempt)).await;
            }
            Err(e) => return Err(anyhow::Error::new(e).context(format!("GET {page}"))),
        }
    }
    unreachable!("the last attempt returns")
}

/// The smallest nonce whose SHA-256(challenge + nonce) starts with
/// `difficulty` zero bits.
fn solve_pow(challenge: &str, difficulty: u32) -> Result<u64> {
    use sha2::{Digest, Sha256};
    if difficulty > 28 {
        bail!("proof-of-work difficulty {difficulty} is too high");
    }
    for n in 0u64..(1 << 34) {
        let h = Sha256::new()
            .chain_update(challenge.as_bytes())
            .chain_update(n.to_string().as_bytes())
            .finalize();
        let lead = u32::from_be_bytes([h[0], h[1], h[2], h[3]]);
        if difficulty == 0 || lead.leading_zeros() >= difficulty {
            return Ok(n);
        }
    }
    bail!("no proof-of-work nonce found")
}

/// mapple.fun: page cookies -> request token -> media session (with a
/// proof of work) -> encrypted stream URL.
async fn mapple(http: &Http, tmdb: u64, ep: Option<(u32, u32)>) -> Result<Vec<Candidate>> {
    let c = http.session()?;
    let (kind, slug) = match ep {
        Some((s, e)) => ("tv", format!("{s}-{e}")),
        None => ("movie", String::new()),
    };
    let page = match ep {
        Some((s, e)) => format!("{MAPPLE}/watch/tv/{tmdb}/{s}-{e}"),
        None => format!("{MAPPLE}/watch/movie/{tmdb}"),
    };
    let t = std::time::Instant::now();
    let step = |what: &str| debug!("mapple {tmdb}: {what} at {:.1}s", t.elapsed().as_secs_f64());
    mapple_visit(&c, &page).await?;
    step("visited");
    let session = mapple_post(&c, &page, "/api/ui/session", &serde_json::json!({})).await?;
    step("session");
    let token = session["token"]
        .as_str()
        .ok_or_else(|| anyhow!("mapple: no session token"))?
        .to_string();
    let mut body = serde_json::json!({
        "mediaId": tmdb, "mediaType": kind, "tv_slug": slug, "requestToken": token,
    });
    let mut media = mapple_post(&c, &page, "/api/media-session", &body).await?;
    step("media session");
    if media["requiresPow"].as_bool() == Some(true) {
        let pow = &media["pow"];
        let challenge = pow["challenge"].as_str().unwrap_or_default().to_string();
        let difficulty = pow["difficulty"].as_u64().unwrap_or(0) as u32;
        let nonce =
            tokio::task::spawn_blocking(move || solve_pow(&challenge, difficulty)).await??;
        step(&format!("solved a {difficulty}-bit proof of work"));
        body["pow"] = serde_json::json!({
            "challengeId": pow["challengeId"], "nonce": nonce.to_string(),
        });
        media = mapple_post(&c, &page, "/api/media-session", &body).await?;
        step("media session with proof");
    }
    let stream_token = media["token"]
        .as_str()
        .ok_or_else(|| anyhow!("mapple: no media session ({media})"))?;
    let enc = mapple_post(
        &c,
        &page,
        "/api/encrypt",
        &serde_json::json!({
            "data": {"mediaId": tmdb, "mediaType": kind, "tv_slug": slug, "source": "mapple"},
            "endpoint": "stream-encrypted",
            "requestToken": token,
        }),
    )
    .await?;
    step("encrypted");
    let path = enc["url"]
        .as_str()
        .ok_or_else(|| anyhow!("mapple: no stream URL"))?;
    let mut url = Url::parse(MAPPLE)?.join(path)?;
    url.query_pairs_mut()
        .append_pair("requestToken", &token)
        .append_pair("token", stream_token);
    let v: Value = c
        .get(url)
        .header("Origin", MAPPLE)
        .header("Referer", &page)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await
        .context("mapple stream: not JSON")?;
    let stream = v["data"]["stream_url"].as_str().ok_or_else(|| {
        anyhow!(
            "mapple: no stream ({})",
            v.to_string().chars().take(160).collect::<String>()
        )
    })?;
    Ok(vec![
        Candidate::new(Url::parse(stream)?, "mapple").header("Referer", &format!("{MAPPLE}/")),
    ])
}

async fn braflix(http: &Http, tmdb: u64, ep: Option<(u32, u32)>) -> Result<Vec<Candidate>> {
    let mut v = get_json(
        http,
        &format!(
            "https://braflix.dev/api/play/{}?async=1&wait=1",
            path(tmdb, ep)
        ),
        &Headers::new(),
    )
    .await?;
    // Sources are scraped on demand: poll the job for a while.
    for _ in 0..6 {
        if v["status"] != "running" {
            break;
        }
        let job = v["jobId"]
            .as_str()
            .or_else(|| v["job"]["id"].as_str())
            .ok_or_else(|| anyhow!("job is running but has no id"))?
            .to_string();
        v = get_json(
            http,
            &format!("https://braflix.dev/api/jobs/{job}?wait=1"),
            &Headers::new(),
        )
        .await?;
    }
    let stream = v["result"]["file"]["stream"]
        .as_str()
        .ok_or_else(|| anyhow!("no source ({})", v["status"]))?;
    // `/dash-proxy?url=<direct mp4>`: the direct URL needs no headers.
    let proxied = Url::parse("https://braflix.dev/")?.join(stream)?;
    let direct = proxied
        .query_pairs()
        .find(|(k, _)| k == "url")
        .and_then(|(_, v)| Url::parse(&v).ok())
        .unwrap_or(proxied);
    let quality = v["result"]["source"]["quality"].as_str().unwrap_or("");
    Ok(vec![Candidate::new(direct, quality)])
}

async fn cinemaos(http: &Http, tmdb: u64, ep: Option<(u32, u32)>) -> Result<Vec<Candidate>> {
    let q = match ep {
        Some((s, e)) => format!("type=tv&id={tmdb}&season={s}&episode={e}"),
        None => format!("type=movie&id={tmdb}"),
    };
    let v = get_json(
        http,
        &format!("https://cinemaos.live/api/download?{q}"),
        &Headers::new(),
    )
    .await?;
    // a.111477.xyz links redirect to a Cloudflare challenge; skip them.
    Ok(v["links"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| {
            let u = Url::parse(l["url"].as_str()?).ok()?;
            (!u.host_str()?.ends_with("111477.xyz"))
                .then(|| Candidate::new(u, l["quality"].as_str().unwrap_or("").to_string()))
        })
        .collect())
}

/// The first of `providers` that offers a stream for a TMDB title (without
/// probing it).
pub async fn first_offering(
    http: &Http,
    tmdb: u64,
    ep: Option<(u32, u32)>,
    providers: &[Provider],
) -> Option<Provider> {
    for p in providers {
        match candidates(http, *p, tmdb, ep).await {
            Ok(c) if !c.is_empty() => return Some(*p),
            Ok(_) => debug!("{p}: nothing for TMDB {tmdb} {ep:?}"),
            Err(e) => debug!("{p}: {e:#}"),
        }
    }
    None
}

/// Every stream the given providers offer for a TMDB title (unprobed).
pub async fn tmdb_candidates(
    http: &Http,
    tmdb: u64,
    ep: Option<(u32, u32)>,
    providers: &[Provider],
) -> Vec<Candidate> {
    let mut out = Vec::new();
    for p in providers {
        match candidates(http, *p, tmdb, ep).await {
            Ok(c) => out.extend(c.into_iter().map(|mut c| {
                c.label = format!("{p} {}", c.label);
                c
            })),
            Err(e) => debug!("{p}: {e:#}"),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Live check of every provider: `cargo test -- --ignored live_providers --nocapture`.
    #[tokio::test]
    #[ignore = "network"]
    async fn live_providers() {
        let http = Http::new(&Default::default()).unwrap();
        for p in [DEFAULT_PROVIDERS, &[Provider::Cinemaos]].concat() {
            for (tmdb, ep) in [(550, None), (1396, Some((1, 1)))] {
                match candidates(&http, p, tmdb, ep).await {
                    Ok(c) => println!(
                        "{p} {tmdb}: {:?}",
                        c.iter().map(|c| c.url.as_str()).collect::<Vec<_>>()
                    ),
                    Err(e) => println!("{p} {tmdb}: ERROR {e:#}"),
                }
            }
        }
    }

    /// `cargo test -- --ignored live_open --nocapture` (PROVIDER, TMDB, EP=s:e env vars).
    #[tokio::test]
    #[ignore = "network"]
    async fn live_open() {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .try_init();
        let mut http = Http::new(&Default::default()).unwrap();
        if let Ok(dir) = std::env::var("INDEX_DIR") {
            http = http.with_index_dir(dir.into());
        }
        let started = std::time::Instant::now();
        let p: Provider = serde_json::from_value(Value::String(
            std::env::var("PROVIDER").unwrap_or("mapple".into()),
        ))
        .unwrap();
        let tmdb = std::env::var("TMDB").map_or(550, |t| t.parse().unwrap());
        let ep = std::env::var("EP").ok().map(|e| {
            let (s, e) = e.split_once(':').unwrap();
            (s.parse().unwrap(), e.parse().unwrap())
        });
        let r = Resolve::Tmdb {
            tmdb,
            episode: ep,
            providers: vec![p],
            runtime: None,
        };
        match open(&http, &r, &Headers::new(), None).await {
            Ok(o) => println!(
                "OPEN {} {} bytes, {} segments, {:?} s, opened in {:?}",
                o.url,
                o.probe.size,
                o.probe.segments.len(),
                o.probe.duration,
                started.elapsed()
            ),
            Err(e) => println!("OPEN ERROR {e:#}"),
        }
    }

    #[test]
    fn pow_nonce_has_leading_zero_bits() {
        use sha2::{Digest, Sha256};
        let n = solve_pow("abc123", 12).unwrap();
        let h = Sha256::digest(format!("abc123{n}").as_bytes());
        assert_eq!(h[0], 0);
        assert!(h[1] < 0x10);
    }

    #[test]
    fn resolve_round_trips_through_json() {
        let r = Resolve::Tmdb {
            tmdb: 1396,
            episode: Some((1, 2)),
            providers: vec![Provider::Cno, Provider::Braflix],
            runtime: None,
        };
        let j = serde_json::to_string(&r).unwrap();
        assert_eq!(
            j,
            r#"{"via":"tmdb","tmdb":1396,"episode":[1,2],"providers":["cno","braflix"]}"#
        );
        assert_eq!(serde_json::from_str::<Resolve>(&j).unwrap(), r);
        assert_eq!(Provider::Punkflix.to_string(), "punkflix");
        assert_eq!(Provider::Mapple.to_string(), "mapple");
    }

    #[test]
    fn previews_are_rejected() {
        assert!(is_preview(Some(1200.0), Some(152)));
        assert!(!is_preview(Some(8400.0), Some(152)));
        assert!(!is_preview(None, Some(152)));
        assert!(!is_preview(Some(60.0), None));
    }

    #[test]
    fn vidrock_round_trip() {
        let key = hex_decode(VIDROCK_KEY).unwrap();
        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        let iv = [7u8; 12];
        let ct = cipher
            .encrypt(Nonce::from_slice(&iv), b"https://x/a.m3u8".as_slice())
            .unwrap();
        let mut blob = iv.to_vec();
        blob.extend(ct);
        let enc = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(blob);
        assert_eq!(vidrock_decrypt(&enc).unwrap(), "https://x/a.m3u8");
    }
}
