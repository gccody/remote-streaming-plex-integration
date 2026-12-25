//! The info hash of a torrent: what clients know it by.

use anyhow::{Context, Result, bail};
use sha1::{Digest, Sha1};

use super::Fetched;

/// Lowercase hex (v1) info hash of a magnet link or `.torrent` file.
pub fn info_hash(what: &Fetched) -> Result<String> {
    match what {
        Fetched::Magnet(m) => magnet_hash(m).context("the magnet link has no info hash"),
        Fetched::File(b) => {
            let info = info_dict(b).context("the indexer didn't send a .torrent file")?;
            Ok(hex(&Sha1::digest(info)))
        }
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn magnet_hash(magnet: &str) -> Option<String> {
    let url = url::Url::parse(magnet).ok()?;
    let topic = url.query_pairs().find_map(|(k, v)| {
        (k == "xt" || k.starts_with("xt."))
            .then(|| v.strip_prefix("urn:btih:").map(str::to_owned))
            .flatten()
    })?;
    match topic.len() {
        40 if topic.bytes().all(|b| b.is_ascii_hexdigit()) => Some(topic.to_ascii_lowercase()),
        32 => {
            // Base32 of the 20 bytes.
            let mut bits = 0u64;
            let (mut n, mut out) = (0, Vec::with_capacity(20));
            for c in topic.to_ascii_uppercase().bytes() {
                let v = match c {
                    b'A'..=b'Z' => c - b'A',
                    b'2'..=b'7' => c - b'2' + 26,
                    _ => return None,
                };
                bits = bits << 5 | u64::from(v);
                n += 5;
                if n >= 8 {
                    n -= 8;
                    out.push((bits >> n) as u8);
                    bits &= (1 << n) - 1;
                }
            }
            Some(hex(&out))
        }
        _ => None,
    }
}

/// The raw bytes of the `info` dictionary in a bencoded torrent.
fn info_dict(b: &[u8]) -> Result<&[u8]> {
    if b.first() != Some(&b'd') {
        bail!("not a torrent");
    }
    let mut at = 1;
    while b.get(at).is_some_and(|&c| c != b'e') {
        let (key, value_at) = string(b, at)?;
        let end = skip(b, value_at, 0)?;
        if key == b"info" {
            return Ok(&b[value_at..end]);
        }
        at = end;
    }
    bail!("a torrent without info")
}

/// The bencoded string at `at`, and where it ends.
fn string(b: &[u8], at: usize) -> Result<(&[u8], usize)> {
    let rest = b.get(at..).unwrap_or_default();
    let colon = rest
        .iter()
        .take(12)
        .position(|&c| c == b':')
        .context("bad string")?;
    let len: usize = std::str::from_utf8(&rest[..colon])?.parse()?;
    let start = at + colon + 1;
    let end = start.checked_add(len).context("bad length")?;
    Ok((b.get(start..end).context("cut off")?, end))
}

/// Where the bencoded value at `at` ends.
fn skip(b: &[u8], at: usize, depth: u32) -> Result<usize> {
    if depth > 64 {
        bail!("nested too deeply");
    }
    match b.get(at) {
        Some(b'i') => {
            let n = b[at..].iter().position(|&c| c == b'e').context("cut off")?;
            Ok(at + n + 1)
        }
        Some(b'l' | b'd') => {
            let mut at = at + 1;
            loop {
                match b.get(at) {
                    Some(b'e') => return Ok(at + 1),
                    Some(_) => at = skip(b, at, depth + 1)?,
                    None => bail!("cut off"),
                }
            }
        }
        Some(b'0'..=b'9') => Ok(string(b, at)?.1),
        _ => bail!("not bencoded"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes() {
        let info = b"d6:lengthi5e4:name1:a12:piece lengthi16384e6:pieces0:e";
        let mut t = b"d8:announce3:foo4:info".to_vec();
        t.extend_from_slice(info);
        t.extend_from_slice(b"8:url-listl3:abcee");
        let want = hex(&Sha1::digest(info));
        assert_eq!(info_hash(&Fetched::File(t.clone().into())).unwrap(), want);
        assert!(info_hash(&Fetched::File(t[..30].to_vec().into())).is_err());
        assert!(info_hash(&Fetched::File("<html>".into())).is_err());
        assert!(info_hash(&Fetched::File(vec![b'l'; 100_000].into())).is_err());

        let m = |s: &str| info_hash(&Fetched::Magnet(s.into()));
        let h = "c9e15763f722f23e98a29decdfae341b98d53056";
        let up = h.to_uppercase();
        assert_eq!(
            m(&format!("magnet:?dn=x&xt=urn:btih:{up}&tr=y")).unwrap(),
            h
        );
        assert_eq!(
            m("magnet:?xt=urn:btih:ZHQVOY7XELZD5GFCTXWN7LRUDOMNKMCW").unwrap(),
            h
        );
        assert!(m("magnet:?dn=x").is_err());
    }
}
