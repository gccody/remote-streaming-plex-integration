//! The library folder: what Plex reads.
//!
//! ```text
//! Movies/Sintel (2010) {tmdb-45745}/Sintel (2010).mp4
//! TV Shows/Show (2019) {tmdb-1}/Season 01/Show (2019) - s01e02.mp4
//! ```
//!
//! An online title is a symlink into the mount; a local one is a real file
//! in the same place. Everything is put in place with a rename, so Plex never
//! sees half a file. Only paths inside the library folder are ever deleted,
//! and files plexstream didn't put there are never replaced.
//!
//! A marker file in the root tells the library from the empty folder that is
//! left when its disk isn't mounted; without it nothing is touched.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::db::{Item, Kind, Title};
use crate::naming;

pub const MOVIES: &str = "Movies";
pub const SHOWS: &str = "TV Shows";
/// Marks the folder as the library.
const MARKER: &str = ".plexstream";
/// Longest title part of a file name (names are limited to 255 bytes).
const MAX_NAME: usize = 150;

#[derive(Clone)]
pub struct Library {
    root: PathBuf,
}

/// `Name (Year)`, usable as a file name.
fn base_name(t: &Title) -> String {
    let mut name = naming::clean(&t.name);
    // A leading dot hides a file; clean() already turned dots into spaces.
    if name.is_empty() {
        name = format!("TMDB {}", t.tmdb);
    }
    while name.len() > MAX_NAME {
        name.pop();
    }
    let name = name.trim_end();
    match t.year {
        Some(y) => format!("{name} ({y})"),
        None => name.to_owned(),
    }
}

/// The file name (without extension) for the items one file holds.
pub fn stem(t: &Title, items: &[&Item]) -> String {
    let base = base_name(t);
    match (t.kind, items.first(), items.last()) {
        (Kind::Tv, Some(a), Some(b)) => {
            let mut s = format!("{base} - s{:02}e{:02}", a.season, a.episode);
            if b.episode != a.episode {
                s += &format!("-e{:02}", b.episode);
            }
            s
        }
        _ => base,
    }
}

impl Library {
    /// `used` says that there should be something in it already.
    pub fn new(root: PathBuf, used: bool) -> Result<Self> {
        let l = Self { root };
        if used && let Err(e) = l.check() {
            // Not a reason to stop: the disk may still be mounted.
            tracing::error!("{e:#}");
            return Ok(l);
        }
        for d in [MOVIES, SHOWS] {
            let d = l.root.join(d);
            std::fs::create_dir_all(&d).with_context(|| format!("creating {}", d.display()))?;
        }
        let marker = l.root.join(MARKER);
        if !marker.exists() {
            std::fs::write(&marker, "The library folder of plexstream.\n")
                .with_context(|| format!("creating {}", marker.display()))?;
        }
        Ok(l)
    }

    /// Whether the library is there: its disk may not be mounted.
    pub fn check(&self) -> Result<()> {
        let marker = self.root.join(MARKER);
        if !marker.exists() {
            bail!(
                "{} isn't the library folder used so far; is its disk mounted? \
                 (If it is the right one, create an empty file {MARKER} in it.)",
                self.root.display()
            );
        }
        Ok(())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where a video of `items` (of one season) goes.
    pub fn path(&self, t: &Title, items: &[&Item], ext: &str) -> PathBuf {
        // The id lets Plex match the title for sure.
        let folder = format!("{} {{tmdb-{}}}", base_name(t), t.tmdb);
        let file = format!("{}.{ext}", stem(t, items));
        match t.kind {
            Kind::Movie => self.root.join(MOVIES).join(folder).join(file),
            Kind::Tv => {
                let season = items.first().map_or(0, |i| i.season);
                self.root
                    .join(SHOWS)
                    .join(folder)
                    .join(format!("Season {season:02}"))
                    .join(file)
            }
        }
    }

    /// Refuse if something may not be put at `path`. Links can always be
    /// replaced; a file only if it is `ours`, and not one somebody put there.
    pub fn check_free(&self, path: &Path, ours: bool) -> Result<()> {
        match path.symlink_metadata() {
            Ok(m) if !m.is_symlink() && !ours => bail!(
                "there already is a file at {} that plexstream didn't put there; \
                 take it in, or move it away",
                path.display()
            ),
            _ => Ok(()),
        }
    }

    /// Refuse if nothing can be written next to `path`.
    pub fn check_writable(&self, path: &Path) -> Result<()> {
        let tmp = self.staging(path, "test")?;
        std::fs::write(&tmp, b"").with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::remove_file(&tmp).with_context(|| format!("deleting {}", tmp.display()))
    }

    /// Put a symlink to `target` at `path`.
    pub fn link(&self, target: &Path, path: &Path, ours: bool) -> Result<()> {
        let tmp = self.staging(path, "link")?;
        std::os::unix::fs::symlink(target, &tmp)
            .with_context(|| format!("linking {}", tmp.display()))?;
        self.commit(&tmp, path, ours)
    }

    /// Bring `file` next to `path`, ready for [`Self::commit`]. Blocking:
    /// copies when they are on different file systems.
    pub fn stage(&self, file: &Path, path: &Path) -> Result<PathBuf> {
        let tmp = self.staging(path, "part")?;
        if let Err(e) = std::fs::rename(file, &tmp) {
            if e.raw_os_error() != Some(libc::EXDEV) {
                return Err(e).with_context(|| format!("moving {}", file.display()));
            }
            let copied = std::fs::copy(file, &tmp)
                .and_then(|_| std::fs::File::open(&tmp)?.sync_all())
                .with_context(|| format!("copying to {}", tmp.display()));
            if let Err(e) = copied {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
            let _ = std::fs::remove_file(file);
        }
        Ok(tmp)
    }

    /// Move a staged file to `path`, replacing what is there.
    pub fn commit(&self, staged: &Path, path: &Path, ours: bool) -> Result<()> {
        let r = self.check_free(path, ours).and_then(|()| {
            std::fs::rename(staged, path).with_context(|| format!("placing {}", path.display()))
        });
        if r.is_err() {
            let _ = std::fs::remove_file(staged);
        }
        r
    }

    /// A free temporary name next to `path` (Plex skips dot files).
    fn staging(&self, path: &Path, what: &str) -> Result<PathBuf> {
        self.check()?;
        if !self.contains(path) {
            bail!("{} is outside the library", path.display());
        }
        let dir = path.parent().context("no folder")?;
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let mut name = std::ffi::OsString::from(".");
        name.push(path.file_name().context("no file name")?);
        name.push(".");
        name.push(what);
        let tmp = dir.join(name);
        match std::fs::remove_file(&tmp) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("clearing {}", tmp.display()))
            }
            _ => Ok(tmp),
        }
    }

    fn contains(&self, path: &Path) -> bool {
        path.strip_prefix(&self.root).is_ok_and(|rest| {
            rest.components().count() > 1
                && rest.components().all(|c| matches!(c, Component::Normal(_)))
        })
    }

    /// Delete a file and the folders it leaves empty.
    pub fn remove(&self, path: &Path) -> Result<()> {
        if !self.contains(path) {
            bail!("not deleting {}: outside the library", path.display());
        }
        self.check()?;
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("deleting {}", path.display()));
            }
            _ => {}
        }
        let mut dir = path.parent();
        // Keep `Movies` and `TV Shows` themselves.
        while let Some(d) = dir
            && self.contains(d)
            && std::fs::remove_dir(d).is_ok()
        {
            dir = d.parent();
        }
        Ok(())
    }
}

/// Free bytes on the file system holding `path`.
pub fn free_space(path: &Path) -> Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: `s` is a valid out-pointer and `c` a valid C string.
    let s = unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut s) != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("free space of {}", path.display()));
        }
        s
    };
    Ok(s.f_bavail as u64 * s.f_frsize as u64)
}

const VIDEO_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "m4v", "avi", "mov", "ts", "m2ts", "mpg", "mpeg", "wmv", "webm", "flv", "ogm",
    "divx",
];

pub fn has_extension(path: &Path, list: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| list.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

pub fn is_video(path: &Path) -> bool {
    has_extension(path, VIDEO_EXTENSIONS)
}

/// Every regular file under `path` (or `path` itself), with its size.
/// Links are not followed.
pub fn files_under(path: &Path) -> std::io::Result<Vec<(PathBuf, u64)>> {
    fn walk(p: &Path, depth: u32, out: &mut Vec<(PathBuf, u64)>) -> std::io::Result<()> {
        let m = std::fs::symlink_metadata(p)?;
        if m.is_file() {
            out.push((p.to_path_buf(), m.len()));
        } else if m.is_dir() && depth < 8 {
            for e in std::fs::read_dir(p)? {
                walk(&e?.path(), depth + 1, out)?;
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(path, 0, &mut out)?;
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::release::tests::{item, title};

    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn library(name: &str) -> (Tmp, Library) {
        let d = std::env::temp_dir().join(format!("plexstream-lib-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let l = Library::new(d.join("lib"), false).unwrap();
        (Tmp(d), l)
    }

    #[test]
    fn names() {
        let (_t, l) = library("names");
        let mut m = title(Kind::Movie, "Alien: Romulus / Part 1?", 2024);
        let i = item(1, 0, 0);
        let p = l.path(&m, &[&i], "mp4");
        assert_eq!(
            p.strip_prefix(l.root()).unwrap().to_str().unwrap(),
            "Movies/Alien Romulus Part 1 (2024) {tmdb-1}/Alien Romulus Part 1 (2024).mp4"
        );
        m.name = "é".repeat(400);
        assert!(l.path(&m, &[&i], "mp4").file_name().unwrap().len() < 200);
        m.name = "../..".into();
        assert!(l.contains(&l.path(&m, &[&i], "mp4")));

        let s = title(Kind::Tv, "Show", 2019);
        let (a, b) = (item(1, 1, 2), item(2, 1, 3));
        let p = l.path(&s, &[&a, &b], "mkv");
        assert!(p.ends_with("Season 01/Show (2019) - s01e02-e03.mkv"));
    }

    #[test]
    fn replaces_a_link_with_a_file() {
        let (t, l) = library("replace");
        let path = l.path(&title(Kind::Movie, "A", 2001), &[&item(1, 0, 0)], "mp4");
        l.link(Path::new("/nowhere/a.mp4"), &path, false).unwrap();
        assert!(path.symlink_metadata().unwrap().is_symlink());
        let made = t.0.join("made.mp4");
        std::fs::write(&made, b"video").unwrap();
        let staged = l.stage(&made, &path).unwrap();
        assert!(path.symlink_metadata().unwrap().is_symlink());
        l.commit(&staged, &path, false).unwrap();
        assert!(path.symlink_metadata().unwrap().is_file());
        assert_eq!(std::fs::read(&path).unwrap(), b"video");
        assert!(!made.exists());
        l.remove(&path).unwrap();
        l.remove(&path).unwrap();
        assert!(!path.parent().unwrap().exists());
        assert!(l.root().join(MOVIES).exists(), "the library itself stays");
    }

    #[test]
    fn leaves_other_peoples_files_alone() {
        let (t, l) = library("others");
        let path = l.path(&title(Kind::Movie, "A", 2001), &[&item(1, 0, 0)], "mp4");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"mine").unwrap();
        assert!(l.link(Path::new("/nowhere/a.mp4"), &path, false).is_err());
        let made = t.0.join("made.mp4");
        std::fs::write(&made, b"video").unwrap();
        let staged = l.stage(&made, &path).unwrap();
        assert!(l.commit(&staged, &path, false).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"mine");
        assert!(!staged.exists(), "nothing is left behind");
        // Once it was taken in, it can be replaced.
        l.link(Path::new("/nowhere/a.mp4"), &path, true).unwrap();
        assert!(path.symlink_metadata().unwrap().is_symlink());
    }

    #[test]
    fn a_missing_disk_is_not_an_empty_library() {
        let (t, l) = library("disk");
        let path = l.path(&title(Kind::Movie, "A", 2001), &[&item(1, 0, 0)], "mp4");
        l.check_writable(&path).unwrap();
        // What is left when it isn't mounted.
        let root = t.0.join("lib");
        std::fs::rename(&root, t.0.join("away")).unwrap();
        std::fs::create_dir(&root).unwrap();
        let l = Library::new(root.clone(), true).unwrap();
        assert!(l.link(Path::new("/x"), &path, true).is_err());
        assert!(l.remove(&path).is_err());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        // Mounted late: goes on without a restart.
        std::fs::remove_dir(&root).unwrap();
        std::fs::rename(t.0.join("away"), &root).unwrap();
        l.link(Path::new("/x"), &path, false).unwrap();
    }

    #[test]
    fn stays_inside() {
        let (t, l) = library("inside");
        let out = t.0.join("other.mp4");
        std::fs::write(&out, b"x").unwrap();
        assert!(l.remove(&out).is_err());
        assert!(l.remove(&l.root().join("Movies/../../other.mp4")).is_err());
        assert!(l.remove(&l.root().join("Movies")).is_err());
        assert!(l.link(Path::new("/x"), &out, true).is_err());
        assert!(out.exists());
        assert!(free_space(&t.0).unwrap() > 0);
    }
}
