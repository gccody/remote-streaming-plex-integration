//! Content-addressed, zstd-compressed files in the state directory: the
//! fast-start indexes (`index/*.mp4z`) and the HLS segment lists
//! (`segments/*.segs`). A file's name is a hash of its uncompressed bytes,
//! so identical data is stored once and a name never changes meaning.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

/// Written once per title and read back many times: compress hard.
const LEVEL: i32 = 19;

/// Store `data` as `dir/<hash>.<ext>` (unless it is there already) and return
/// that path. Blocking: compression at this level takes up to a second.
pub fn put(dir: &Path, ext: &str, data: &[u8]) -> Result<PathBuf> {
    let name: String = Sha256::digest(data)
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect();
    let path = dir.join(format!("{name}.{ext}"));
    if path.exists() {
        return Ok(path);
    }
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let packed = zstd::bulk::compress(data, LEVEL).context("compressing")?;
    // Unique temp name: two titles may store the same bytes at once.
    let tmp = path.with_extension(format!("{ext}.{}.tmp", std::process::id() ^ rand_u32()));
    std::fs::write(&tmp, &packed).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("renaming {}", tmp.display()))?;
    Ok(path)
}

/// The uncompressed bytes of a stored file. Blocking.
pub fn get(path: &Path) -> Result<Vec<u8>> {
    let f = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    zstd::stream::decode_all(f).with_context(|| format!("decompressing {}", path.display()))
}

/// [`put`] off the async runtime.
pub async fn put_async(dir: PathBuf, ext: &'static str, data: Vec<u8>) -> Result<PathBuf> {
    tokio::task::spawn_blocking(move || put(&dir, ext, &data)).await?
}

/// [`get`] off the async runtime.
pub async fn get_async(path: PathBuf) -> Result<Vec<u8>> {
    tokio::task::spawn_blocking(move || get(&path)).await?
}

fn rand_u32() -> u32 {
    use std::hash::{BuildHasher, RandomState};
    RandomState::new().hash_one(std::time::Instant::now()) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_dedupes() {
        let dir = std::env::temp_dir().join(format!("plexstream-store-{}", std::process::id()));
        let data = b"hello hello hello hello".repeat(100);
        let a = put(&dir, "bin", &data).unwrap();
        let b = put(&dir, "bin", &data).unwrap();
        assert_eq!(a, b, "same bytes, same file");
        assert!(std::fs::metadata(&a).unwrap().len() < data.len() as u64);
        assert_eq!(get(&a).unwrap(), data);
        let c = put(&dir, "bin", b"other").unwrap();
        assert_ne!(a, c);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
