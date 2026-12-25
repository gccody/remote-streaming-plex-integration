//! Tests of the manager as a whole, without a network. The pipeline from end
//! to end is tested by `tests/e2e`.

use std::path::PathBuf;

use rusqlite::params;

use super::db::{Item, Kind, Local, Online, Storage, Title};
use super::meta::{Card, Details, Episode, Season};
use super::titles::Adding;
use super::*;

struct Tmp(PathBuf);
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn start(dir: &std::path::Path) -> Arc<Manager> {
    let d = dir.display();
    let cfg: Config = toml::from_str(&format!(
        "mount_point = '{d}/mount'\nstate_dir = '{d}/state'\n[server]\nlibrary_dir = '{d}/library'"
    ))
    .unwrap();
    let http = Http::new(&cfg.http).unwrap();
    let host = Host {
        reader: Reader::new(http.clone(), &cfg.cache),
        http,
        publish: Box::new(|| {}),
        sources: Box::new(Vec::new),
    };
    Manager::new(&cfg, cfg.server.as_ref().unwrap(), host).unwrap()
}

fn manager(name: &str) -> (Tmp, Arc<Manager>) {
    let dir = std::env::temp_dir().join(format!("plexstream-m-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let m = start(&dir);
    (Tmp(dir), m)
}

fn show(m: &Manager, episodes: u32) -> (Title, Vec<Item>) {
    let (d, e) = details(episodes);
    let how = Adding {
        storage: Storage::Local,
        all_seasons: false,
        online: Online::Pending,
        only: None,
    };
    let t = m.upsert(&d, &e, &how).unwrap();
    let items = m.db.title_items(t.id).unwrap();
    (t, items)
}

fn details(episodes: u32) -> (Details, Vec<Episode>) {
    let d = Details {
        card: Card {
            kind: Kind::Tv,
            tmdb: 7,
            name: "Show".into(),
            year: Some(2020),
            poster: None,
            backdrop: None,
            overview: String::new(),
            rating: 0.0,
        },
        original_name: None,
        imdb: None,
        tvdb: None,
        runtime: None,
        released: None,
        language: None,
        genres: Vec::new(),
        status: String::new(),
        seasons: vec![Season {
            number: 1,
            name: String::new(),
            episodes,
            year: None,
            poster: None,
        }],
    };
    let e = (1..=episodes)
        .map(|episode| Episode {
            season: 1,
            episode,
            name: String::new(),
            date: None,
            runtime: None,
        })
        .collect();
    (d, e)
}

/// Pretend a file of the library holds these items.
fn save(m: &Manager, t: &Title, items: &[&Item]) -> PathBuf {
    let path = m.library.path(t, items, "mp4");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "video").unwrap();
    for i in items {
        m.db.exec(
            "UPDATE items SET local = 'done', local_media = '{}', online = 'retired',
               library_path = ? WHERE id = ?",
            params![path.to_string_lossy(), i.id],
        )
        .unwrap();
    }
    path
}

#[tokio::test]
async fn a_deleted_title_is_not_brought_back() {
    let (_t, m) = manager("deleted");
    let (t, items) = show(&m, 2);
    let path = save(&m, &t, &[&items[0]]);
    m.delete_title(t.id).await.unwrap();
    assert!(!path.exists());
    // A refresh that was waiting for TMDB.
    let (d, e) = details(3);
    let how = Adding {
        storage: Storage::Local,
        all_seasons: false,
        online: Online::Pending,
        only: Some(t.id),
    };
    assert!(m.upsert(&d, &e, &how).is_err());
    assert!(m.db.titles("", []).unwrap().is_empty());
}

#[tokio::test]
async fn a_shared_file_goes_with_the_last_episode() {
    let (_t, m) = manager("shared");
    let (t, items) = show(&m, 2);
    let path = save(&m, &t, &[&items[0], &items[1]]);
    let read = |n: usize| m.db.item(items[n].id).unwrap().unwrap();
    m.remove_from_library(&read(0)).unwrap();
    assert!(path.exists());
    assert!(!read(0).has_file() && read(1).has_file());
    m.remove_from_library(&read(1)).unwrap();
    assert!(!path.exists());
}

#[tokio::test]
async fn knows_its_own_files() {
    let (_t, m) = manager("own");
    let (t, items) = show(&m, 2);
    let path = save(&m, &t, &[&items[0]]);
    let other = m.library.path(&t, &[&items[1]], "mp4");
    std::fs::write(&other, "somebody's").unwrap();
    assert!(m.owns(&path).unwrap());
    assert!(!m.owns(&other).unwrap());
    // A crash between putting it there and noting it.
    m.db.set_setting("placing", &other.to_string_lossy())
        .unwrap();
    assert!(m.owns(&other).unwrap());
}

#[tokio::test]
async fn many_failures_in_a_row_are_not_the_releases_fault() {
    let (_t, m) = manager("failures");
    let (t, items) = show(&m, 1);
    for n in 0..6 {
        m.db.exec(
            "INSERT INTO downloads (title_id, protocol, release, release_key, state, added, moved)
             VALUES (?2, 'usenet', ?1, ?1, 'active', 0, 0)",
            params![format!("R{n}"), t.id],
        )
        .unwrap();
        let d =
            m.db.downloads("ORDER BY id DESC LIMIT 1", [])
                .unwrap()
                .pop()
                .unwrap();
        m.db.exec(
            "UPDATE items SET local = 'downloading', download_id = ? WHERE id = ?",
            params![d.id, items[0].id],
        )
        .unwrap();
        m.fail_download(&d, "it broke", true).await.unwrap();
        let i = m.db.item(items[0].id).unwrap().unwrap();
        assert_eq!(i.local, Local::Wanted);
        let wait = i.local_next - unix_now();
        assert_eq!(wait > 600, n >= 3, "after {n} failures: {wait} s");
    }
    let blocked = m.db.count("SELECT COUNT(*) FROM blocklist", []).unwrap();
    assert_eq!(blocked, 3);
}

#[tokio::test]
async fn being_off_is_not_stalling() {
    let (dir, m) = manager("restart");
    let (t, items) = show(&m, 1);
    m.db.exec(
        "INSERT INTO downloads (title_id, protocol, release, release_key, state, added, moved)
         VALUES (?, 'torrent', 'R', 'R', 'active', 0, 0)",
        [t.id],
    )
    .unwrap();
    // Found, but the program was stopped before linking it.
    m.db.exec(
        "UPDATE items SET online = 'ready', online_next = 9999999999 WHERE id = ?",
        [items[0].id],
    )
    .unwrap();
    drop(m);
    let m = start(&dir.0);
    let d = m.db.download(1).unwrap().unwrap();
    assert!(d.moved + 60 > unix_now());
    let i = m.db.item(items[0].id).unwrap().unwrap();
    assert_eq!(i.online_next, 0);
    assert!(!i.playable());
}

#[test]
fn a_claim_is_kept_when_another_is_refused() {
    let set = Mutex::new(HashSet::new());
    let first = Claimed::new(&set, 7).unwrap();
    assert!(Claimed::new(&set, 7).is_none());
    assert!(Claimed::new(&set, 7).is_none());
    drop(first);
    assert!(Claimed::new(&set, 7).is_some());
}

#[test]
fn an_open_file_is_in_use() {
    let url = Url::parse("http://x/a.mp4").unwrap();
    let e = FileEntry::new(
        1,
        url.clone(),
        1,
        std::time::UNIX_EPOCH,
        url,
        Default::default(),
        None,
    );
    assert!(!e.in_use(300));
    e.opened();
    assert!(e.in_use(0), "read from the kernel's cache, or paused");
    e.closed();
    assert!(e.in_use(300) && !e.in_use(0));
}
