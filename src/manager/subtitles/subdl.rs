//! SubDL (api.subdl.com). Needs a free API key. Subtitles come as ZIPs.

use std::io::Read;

use anyhow::{Context, Result, bail};
use serde_json::Value;
use url::Url;

use super::{Candidate, Wanted, send};
use crate::manager::db::Kind;
use crate::manager::release;
use crate::manager::settings::Subdl;

pub const NAME: &str = "subdl";

async fn call(client: &reqwest::Client, cfg: &Subdl, q: &[(&str, String)]) -> Result<Value> {
    if cfg.api_key.is_empty() {
        bail!("needs an API key");
    }
    let v: Value = send(
        client
            .get(format!("{}/subtitles", cfg.url.trim_end_matches('/')))
            .query(&[("api_key", &cfg.api_key)])
            .query(q),
    )
    .await?
    .json()
    .await
    .map_err(reqwest::Error::without_url)?;
    if v["status"].as_bool() == Some(false) {
        let e = v["error"].as_str().unwrap_or("refused");
        // That is how it says "no results".
        if e.to_lowercase().contains("can't find") || e.to_lowercase().contains("not found") {
            return Ok(Value::Null);
        }
        bail!("{e}");
    }
    Ok(v)
}

pub async fn test(client: &reqwest::Client, cfg: &Subdl) -> Result<String> {
    // Sintel, a freely licensed film.
    let q = [("tmdb_id", "45745".into()), ("type", "movie".into())];
    call(client, cfg, &q).await?;
    Ok("the key works".into())
}

pub async fn search(
    client: &reqwest::Client,
    cfg: &Subdl,
    w: &Wanted<'_>,
) -> Result<Vec<Candidate>> {
    let mut q = vec![
        ("tmdb_id", w.title.tmdb.to_string()),
        ("languages", w.lang.to_uppercase()),
        ("subs_per_page", "30".into()),
        ("hi", "1".into()),
    ];
    match w.title.kind {
        Kind::Movie => q.push(("type", "movie".into())),
        Kind::Tv => q.extend([
            ("type", "tv".into()),
            ("season_number", w.item.season.to_string()),
            ("episode_number", w.item.episode.to_string()),
        ]),
    }
    Ok(read(&call(client, cfg, &q).await?, w))
}

fn read(v: &Value, w: &Wanted<'_>) -> Vec<Candidate> {
    v["subtitles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["ai_translated"].as_bool() != Some(true))
        .filter_map(|s| {
            let hi = s["hi"].as_bool() == Some(true);
            let name = s["release_name"].as_str().unwrap_or("");
            Some(Candidate {
                score: w.score(name, hi, 1),
                hearing_impaired: hi,
                id: s["url"].as_str()?.to_owned(),
            })
        })
        .collect()
}

pub async fn fetch(
    client: &reqwest::Client,
    cfg: &Subdl,
    path: &str,
    w: &Wanted<'_>,
) -> Result<Vec<u8>> {
    let base = Url::parse(&cfg.download_url)?;
    let url = base.join(path)?;
    let zip = send(client.get(url)).await?.bytes().await?;
    unpack(&zip, w)
}

/// The SRT for this item in a ZIP (season packs hold many).
fn unpack(zip: &[u8], w: &Wanted<'_>) -> Result<Vec<u8>> {
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(zip)).context("not a ZIP")?;
    let names: Vec<String> = z
        .file_names()
        .flatten()
        .filter(|n| n.to_ascii_lowercase().ends_with(".srt"))
        .map(std::borrow::Cow::into_owned)
        .collect();
    let base = |n: &str| n.rsplit('/').next().unwrap_or(n).to_owned();
    let name = match (w.title.kind, names.as_slice()) {
        (_, [only]) => only,
        (Kind::Tv, _) => names
            .iter()
            .find(|n| release::matches(&release::parse(&base(n)), Kind::Tv, w.item))
            .context("this episode isn't in the ZIP")?,
        (Kind::Movie, _) => names.first().context("no SRT in the ZIP")?,
    };
    let mut out = Vec::new();
    // A subtitle is small; don't let a crafted ZIP fill the memory.
    z.by_name(name)?.take(10_000_000).read_to_end(&mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::super::tests::with_wanted;
    use super::*;
    use std::io::Write;

    fn pack(files: &[&str]) -> Vec<u8> {
        let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for f in files {
            z.start_file(*f, zip::write::SimpleFileOptions::default())
                .unwrap();
            z.write_all(f.as_bytes()).unwrap();
        }
        z.finish().unwrap().into_inner()
    }

    #[test]
    fn finds_the_episode_in_a_pack() {
        let zip = pack(&["readme.txt", "x/Show.S01E01.srt", "x/Show.S01E02.srt"]);
        with_wanted(Kind::Tv, None, |w| {
            assert_eq!(unpack(&zip, w).unwrap(), b"x/Show.S01E02.srt");
            assert!(unpack(&pack(&["Show.S01E05.srt", "Show.S01E06.srt"]), w).is_err());
            assert!(unpack(b"nope", w).is_err());
        });
        with_wanted(Kind::Movie, None, |w| {
            assert_eq!(unpack(&pack(&["a.srt"]), w).unwrap(), b"a.srt");
            assert!(unpack(&pack(&["a.txt"]), w).is_err());
        });
    }
}
