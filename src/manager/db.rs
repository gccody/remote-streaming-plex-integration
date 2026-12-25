//! The manager's SQLite database: schema, row types and the queries shared
//! by several modules. Everything the pipeline knows lives here, so a restart
//! continues where it stopped.

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result};
use rusqlite::types::{Assign, FromSql, FromSqlError, FromSqlResult, ToSql, ValueRef};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::catalog::unix_now;
use crate::stream::Stored;

/// One entry per schema version; `PRAGMA user_version` counts those applied.
/// Never edit an entry that has shipped: add a new one.
const MIGRATIONS: &[&str] = &["
CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);

CREATE TABLE roles (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL UNIQUE COLLATE NOCASE,
    permissions TEXT NOT NULL,
    movie_quota INTEGER NOT NULL DEFAULT 0,
    season_quota INTEGER NOT NULL DEFAULT 0,
    quota_days INTEGER NOT NULL DEFAULT 7
);

CREATE TABLE users (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    username TEXT NOT NULL UNIQUE COLLATE NOCASE,
    email TEXT,
    password_hash TEXT,
    plex_id INTEGER UNIQUE,
    role_id INTEGER NOT NULL REFERENCES roles(id),
    disabled INTEGER NOT NULL DEFAULT 0,
    created INTEGER NOT NULL,
    last_seen INTEGER
);

CREATE TABLE sessions (
    token_hash TEXT PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created INTEGER NOT NULL,
    expires INTEGER NOT NULL
);

CREATE TABLE titles (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL,
    tmdb INTEGER NOT NULL,
    tvdb INTEGER,
    imdb TEXT,
    name TEXT NOT NULL,
    original_name TEXT,
    year INTEGER,
    overview TEXT NOT NULL DEFAULT '',
    poster TEXT,
    backdrop TEXT,
    released TEXT,
    runtime INTEGER,
    language TEXT,
    status TEXT NOT NULL DEFAULT '',
    storage TEXT NOT NULL,
    monitored INTEGER NOT NULL DEFAULT 1,
    all_seasons INTEGER NOT NULL DEFAULT 0,
    profile TEXT,
    added INTEGER NOT NULL,
    refreshed INTEGER NOT NULL DEFAULT 0,
    UNIQUE (kind, tmdb)
);

-- One playable file: a movie (season 0, episode 0) or an episode.
CREATE TABLE items (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    title_id INTEGER NOT NULL REFERENCES titles(id) ON DELETE CASCADE,
    season INTEGER NOT NULL DEFAULT 0,
    episode INTEGER NOT NULL DEFAULT 0,
    name TEXT NOT NULL DEFAULT '',
    date TEXT,
    runtime INTEGER,
    storage TEXT NOT NULL,
    online TEXT NOT NULL DEFAULT 'pending',
    online_file TEXT,
    online_error TEXT,
    online_tries INTEGER NOT NULL DEFAULT 0,
    online_next INTEGER NOT NULL DEFAULT 0,
    local TEXT NOT NULL DEFAULT 'none',
    local_stage TEXT,
    local_error TEXT,
    local_tries INTEGER NOT NULL DEFAULT 0,
    local_next INTEGER NOT NULL DEFAULT 0,
    wanted_since INTEGER NOT NULL DEFAULT 0,
    bad_files INTEGER NOT NULL DEFAULT 0,
    local_media TEXT,
    progress REAL NOT NULL DEFAULT 0,
    download_id INTEGER,
    source_path TEXT,
    library_path TEXT,
    subs TEXT NOT NULL DEFAULT '[]',
    subs_tries INTEGER NOT NULL DEFAULT 0,
    subs_next INTEGER NOT NULL DEFAULT 0,
    UNIQUE (title_id, season, episode)
);
CREATE INDEX items_online ON items (online, online_next);
CREATE INDEX items_local ON items (local, local_next);

CREATE TABLE requests (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    tmdb INTEGER NOT NULL,
    name TEXT NOT NULL,
    year INTEGER,
    poster TEXT,
    seasons TEXT,
    season_count INTEGER NOT NULL DEFAULT 0,
    storage TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    step INTEGER NOT NULL DEFAULT 0,
    created INTEGER NOT NULL,
    decided INTEGER
);
CREATE INDEX requests_title ON requests (kind, tmdb);

CREATE TABLE approvals (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    request_id INTEGER NOT NULL REFERENCES requests(id) ON DELETE CASCADE,
    step INTEGER NOT NULL,
    user_id INTEGER REFERENCES users(id) ON DELETE SET NULL,
    approved INTEGER NOT NULL,
    note TEXT,
    at INTEGER NOT NULL
);

CREATE TABLE downloads (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    title_id INTEGER NOT NULL,
    protocol TEXT NOT NULL,
    client TEXT,
    client_ref TEXT,
    release TEXT NOT NULL,
    release_key TEXT NOT NULL,
    indexer TEXT NOT NULL DEFAULT '',
    size INTEGER NOT NULL DEFAULT 0,
    state TEXT NOT NULL,
    progress REAL NOT NULL DEFAULT 0,
    error TEXT,
    misses INTEGER NOT NULL DEFAULT 0,
    -- We added it to the client (0: it was there already, and stays).
    ours INTEGER NOT NULL DEFAULT 1,
    added INTEGER NOT NULL,
    moved INTEGER NOT NULL,
    finished INTEGER
);
CREATE INDEX downloads_state ON downloads (state);

CREATE TABLE blocklist (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    title_id INTEGER NOT NULL REFERENCES titles(id) ON DELETE CASCADE,
    release TEXT NOT NULL,
    release_key TEXT NOT NULL,
    reason TEXT NOT NULL,
    at INTEGER NOT NULL
);

CREATE TABLE events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    at INTEGER NOT NULL,
    kind TEXT NOT NULL,
    user_id INTEGER,
    title_id INTEGER,
    message TEXT NOT NULL
);
"];

/// A lowercase text enum, stored as text and sent as text.
macro_rules! text_enum {
    ($(#[$m:meta])* $name:ident { $($(#[$vm:meta])* $v:ident = $s:literal),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum $name { $($(#[$vm])* #[serde(rename = $s)] $v),+ }
        impl $name {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$v => $s),+ }
            }
        }
        impl ToSql for $name {
            fn to_sql(&self, to: Assign) -> rusqlite::Result<()> {
                self.as_str().to_sql(to)
            }
        }
        impl FromSql for $name {
            fn column_result(v: ValueRef<'_>) -> FromSqlResult<Self> {
                match v.as_str()? {
                    $($s => Ok(Self::$v),)+
                    _ => Err(FromSqlError::InvalidType),
                }
            }
        }
    };
}

text_enum!(Kind { Movie = "movie", Tv = "tv" });
text_enum!(
    /// Streamed only, or also downloaded and kept.
    Storage { Online = "online", Local = "local" }
);
text_enum!(
    /// The online half of an item.
    Online {
        /// To be looked up (at `online_next`).
        Pending = "pending",
        /// In the mount and linked into the library.
        Ready = "ready",
        /// Replaced by a local file.
        Retired = "retired",
    }
);
text_enum!(
    /// The local half of an item.
    Local {
        /// Not wanted.
        None = "none",
        /// To be searched for (at `local_next`).
        Wanted = "wanted",
        Downloading = "downloading",
        /// Downloaded, waiting to be converted.
        Downloaded = "downloaded",
        /// Being converted, subtitled and moved into the library.
        Processing = "processing",
        Done = "done",
        /// Gave up; needs someone to retry it.
        Failed = "failed",
    }
);
text_enum!(RequestStatus {
    Pending = "pending",
    Approved = "approved",
    Denied = "denied",
});
text_enum!(Protocol { Torrent = "torrent", Usenet = "usenet", Online = "online" });
text_enum!(DownloadState {
    Active = "active",
    /// Finished; its items are being converted.
    Importing = "importing",
    /// Imported, and left in the client to seed.
    Seeding = "seeding",
    Done = "done",
    Failed = "failed",
});

#[derive(Debug, Clone, Serialize)]
pub struct Title {
    pub id: i64,
    pub kind: Kind,
    pub tmdb: u64,
    pub tvdb: Option<u64>,
    pub imdb: Option<String>,
    pub name: String,
    pub original_name: Option<String>,
    pub year: Option<u16>,
    pub overview: String,
    pub poster: Option<String>,
    pub backdrop: Option<String>,
    pub released: Option<String>,
    pub runtime: Option<u32>,
    pub language: Option<String>,
    pub status: String,
    /// What new episodes get.
    pub storage: Storage,
    /// Watch for new episodes.
    pub monitored: bool,
    /// New seasons are wanted too.
    pub all_seasons: bool,
    /// Quality profile by name; the default one when unset.
    pub profile: Option<String>,
    pub added: u64,
    pub refreshed: u64,
}

impl Title {
    fn read(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            kind: r.get("kind")?,
            tmdb: r.get("tmdb")?,
            tvdb: r.get("tvdb")?,
            imdb: r.get("imdb")?,
            name: r.get("name")?,
            original_name: r.get("original_name")?,
            year: r.get("year")?,
            overview: r.get("overview")?,
            poster: r.get("poster")?,
            backdrop: r.get("backdrop")?,
            released: r.get("released")?,
            runtime: r.get("runtime")?,
            language: r.get("language")?,
            status: r.get("status")?,
            storage: r.get("storage")?,
            monitored: r.get("monitored")?,
            all_seasons: r.get("all_seasons")?,
            profile: r.get("profile")?,
            added: r.get("added")?,
            refreshed: r.get("refreshed")?,
        })
    }

    /// `Name (Year)`.
    pub fn label(&self) -> String {
        match self.year {
            Some(y) => format!("{} ({y})", self.name),
            None => self.name.clone(),
        }
    }
}

/// A subtitle file next to an item's video.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subtitle {
    pub lang: String,
    #[serde(default)]
    pub forced: bool,
    #[serde(default)]
    pub hearing_impaired: bool,
    /// Where it came from (`embedded`, `release`, a provider's name).
    pub source: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Item {
    pub id: i64,
    pub title_id: i64,
    pub season: u32,
    pub episode: u32,
    pub name: String,
    pub date: Option<String>,
    pub runtime: Option<u32>,
    pub storage: Storage,
    pub online: Online,
    #[serde(skip)]
    pub online_file: Option<Stored>,
    pub online_error: Option<String>,
    pub online_tries: u32,
    pub online_next: u64,
    pub local: Local,
    pub local_stage: Option<String>,
    pub local_error: Option<String>,
    pub local_tries: u32,
    pub local_next: u64,
    #[serde(skip)]
    pub wanted_since: u64,
    /// Downloads in a row that couldn't be used.
    #[serde(skip)]
    pub bad_files: u32,
    /// What the local file holds (codecs, size...). Set = there is one.
    pub local_media: Option<serde_json::Value>,
    pub progress: f64,
    pub download_id: Option<i64>,
    #[serde(skip)]
    pub source_path: Option<String>,
    /// The file (or link into the mount) in the library folder.
    pub library_path: Option<String>,
    pub subs: Vec<Subtitle>,
    #[serde(skip)]
    pub subs_tries: u32,
}

impl Item {
    fn read(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            title_id: r.get("title_id")?,
            season: r.get("season")?,
            episode: r.get("episode")?,
            name: r.get("name")?,
            date: r.get("date")?,
            runtime: r.get("runtime")?,
            storage: r.get("storage")?,
            online: r.get("online")?,
            online_file: json_col(r, "online_file")?,
            online_error: r.get("online_error")?,
            online_tries: r.get("online_tries")?,
            online_next: r.get("online_next")?,
            local: r.get("local")?,
            local_stage: r.get("local_stage")?,
            local_error: r.get("local_error")?,
            local_tries: r.get("local_tries")?,
            local_next: r.get("local_next")?,
            wanted_since: r.get("wanted_since")?,
            bad_files: r.get("bad_files")?,
            local_media: json_col(r, "local_media")?,
            progress: r.get("progress")?,
            download_id: r.get("download_id")?,
            source_path: r.get("source_path")?,
            library_path: r.get("library_path")?,
            subs: json_col(r, "subs")?.unwrap_or_default(),
            subs_tries: r.get("subs_tries")?,
        })
    }

    /// (season, episode), or None for a movie.
    pub fn number(&self, kind: Kind) -> Option<(u32, u32)> {
        (kind == Kind::Tv).then_some((self.season, self.episode))
    }

    /// There is a local file (maybe while a better one is on its way).
    pub fn has_file(&self) -> bool {
        self.local_media.is_some()
    }

    /// Can be watched now.
    pub fn playable(&self) -> bool {
        self.has_file() || self.online == Online::Ready && self.library_path.is_some()
    }
}

/// [`Item::playable`] in SQL, for a table `i`.
pub const PLAYABLE: &str =
    "(i.local_media IS NOT NULL OR (i.online = 'ready' AND i.library_path IS NOT NULL))";

#[derive(Debug, Clone, Serialize)]
pub struct Download {
    pub id: i64,
    pub title_id: i64,
    pub protocol: Protocol,
    pub client: Option<String>,
    #[serde(skip)]
    pub client_ref: Option<String>,
    pub release: String,
    #[serde(skip)]
    pub release_key: String,
    pub indexer: String,
    pub size: u64,
    pub state: DownloadState,
    pub progress: f64,
    pub error: Option<String>,
    #[serde(skip)]
    pub misses: u32,
    #[serde(skip)]
    pub ours: bool,
    pub added: u64,
    /// When its progress last moved.
    pub moved: u64,
    pub finished: Option<u64>,
}

impl Download {
    fn read(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            title_id: r.get("title_id")?,
            protocol: r.get("protocol")?,
            client: r.get("client")?,
            client_ref: r.get("client_ref")?,
            release: r.get("release")?,
            release_key: r.get("release_key")?,
            indexer: r.get("indexer")?,
            size: r.get("size")?,
            state: r.get("state")?,
            progress: r.get("progress")?,
            error: r.get("error")?,
            misses: r.get("misses")?,
            ours: r.get("ours")?,
            added: r.get("added")?,
            moved: r.get("moved")?,
            finished: r.get("finished")?,
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RequestRow {
    pub id: i64,
    pub user_id: i64,
    pub kind: Kind,
    pub tmdb: u64,
    pub name: String,
    pub year: Option<u16>,
    pub poster: Option<String>,
    /// Requested seasons; None = all of them, now and later.
    pub seasons: Option<Vec<u32>>,
    pub storage: Storage,
    pub status: RequestStatus,
    /// How many steps of the approval chain it has passed.
    pub step: u32,
    pub created: u64,
    pub decided: Option<u64>,
}

impl RequestRow {
    pub fn read(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            user_id: r.get("user_id")?,
            kind: r.get("kind")?,
            tmdb: r.get("tmdb")?,
            name: r.get("name")?,
            year: r.get("year")?,
            poster: r.get("poster")?,
            seasons: json_col(r, "seasons")?,
            storage: r.get("storage")?,
            status: r.get("status")?,
            step: r.get("step")?,
            created: r.get("created")?,
            decided: r.get("decided")?,
        })
    }
}

/// A JSON text column.
fn json_col<T: DeserializeOwned>(r: &Row<'_>, col: &str) -> rusqlite::Result<Option<T>> {
    let text: Option<String> = r.get(col)?;
    Ok(text.and_then(|t| serde_json::from_str(&t).ok()))
}

pub struct Db {
    conn: Mutex<Connection>,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        // Holds password hashes and API keys.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Self::init(conn).with_context(|| format!("preparing {}", path.display()))
    }

    #[cfg(test)]
    pub fn in_memory() -> Self {
        Self::init(Connection::open_in_memory().unwrap()).unwrap()
    }

    fn init(mut conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        let have: usize = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        anyhow::ensure!(
            have <= MIGRATIONS.len(),
            "the database was written by a newer version of plexstream"
        );
        for (i, sql) in MIGRATIONS.iter().enumerate().skip(have) {
            let tx = conn.transaction()?;
            tx.execute_batch(sql)
                .with_context(|| format!("database migration {}", i + 1))?;
            tx.pragma_update(None, "user_version", i + 1)?;
            tx.commit()?;
        }
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// The connection. Hold it briefly, and never across an `.await`.
    pub fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn exec(&self, sql: &str, p: impl rusqlite::Params) -> Result<usize> {
        Ok(self.conn().prepare_cached(sql)?.execute(p)?)
    }

    pub fn list<T>(
        &self,
        sql: &str,
        p: impl rusqlite::Params,
        f: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(sql)?;
        let rows = stmt.query_map(p, f)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn one<T>(
        &self,
        sql: &str,
        p: impl rusqlite::Params,
        f: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Option<T>> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(sql)?;
        Ok(stmt.query_row(p, f).optional()?)
    }

    pub fn count(&self, sql: &str, p: impl rusqlite::Params) -> Result<u64> {
        Ok(self.one(sql, p, |r| r.get(0))?.unwrap_or(0))
    }

    // ------------------------------------------------------------ settings

    pub fn setting<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let text: Option<String> =
            self.one("SELECT value FROM settings WHERE key = ?", [key], |r| {
                r.get(0)
            })?;
        text.map(|t| serde_json::from_str(&t).with_context(|| format!("setting {key:?}")))
            .transpose()
    }

    pub fn set_setting(&self, key: &str, value: &impl Serialize) -> Result<()> {
        self.exec(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = ?2",
            params![key, serde_json::to_string(value)?],
        )?;
        Ok(())
    }

    // -------------------------------------------------------------- titles

    pub fn title(&self, id: i64) -> Result<Option<Title>> {
        self.one("SELECT * FROM titles WHERE id = ?", [id], Title::read)
    }

    pub fn title_by_tmdb(&self, kind: Kind, tmdb: u64) -> Result<Option<Title>> {
        self.one(
            "SELECT * FROM titles WHERE kind = ? AND tmdb = ?",
            params![kind, tmdb],
            Title::read,
        )
    }

    pub fn titles(&self, filter: &str, p: impl rusqlite::Params) -> Result<Vec<Title>> {
        self.list(&format!("SELECT * FROM titles {filter}"), p, Title::read)
    }

    // --------------------------------------------------------------- items

    pub fn item(&self, id: i64) -> Result<Option<Item>> {
        self.one("SELECT * FROM items WHERE id = ?", [id], Item::read)
    }

    /// Items matching a `WHERE ...` (and whatever follows it).
    pub fn items(&self, filter: &str, p: impl rusqlite::Params) -> Result<Vec<Item>> {
        self.list(&format!("SELECT * FROM items {filter}"), p, Item::read)
    }

    pub fn title_items(&self, title_id: i64) -> Result<Vec<Item>> {
        self.items("WHERE title_id = ? ORDER BY season, episode", [title_id])
    }

    // ----------------------------------------------------------- downloads

    pub fn download(&self, id: i64) -> Result<Option<Download>> {
        self.one("SELECT * FROM downloads WHERE id = ?", [id], Download::read)
    }

    pub fn downloads(&self, filter: &str, p: impl rusqlite::Params) -> Result<Vec<Download>> {
        self.list(
            &format!("SELECT * FROM downloads {filter}"),
            p,
            Download::read,
        )
    }

    // -------------------------------------------------------------- events

    /// Record something worth showing in the activity log.
    pub fn event(&self, kind: &str, user: Option<i64>, title: Option<i64>, message: &str) {
        let r = self.exec(
            "INSERT INTO events (at, kind, user_id, title_id, message) VALUES (?, ?, ?, ?, ?)",
            params![unix_now(), kind, user, title, message],
        );
        if let Err(e) = r {
            tracing::warn!("recording an event: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_and_reopens() {
        let dir = std::env::temp_dir().join(format!("plexstream-db-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("m.db");
        let db = Db::open(&path).unwrap();
        db.set_setting("x", &vec![1, 2]).unwrap();
        drop(db);
        let db = Db::open(&path).unwrap();
        assert_eq!(db.setting::<Vec<i32>>("x").unwrap(), Some(vec![1, 2]));
        assert_eq!(db.setting::<Vec<i32>>("y").unwrap(), None);
        // A newer database is refused, not damaged.
        db.conn()
            .pragma_update(None, "user_version", MIGRATIONS.len() + 1)
            .unwrap();
        drop(db);
        assert!(Db::open(&path).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn text_enums_round_trip() {
        let db = Db::in_memory();
        let s: Local = db
            .one("SELECT ?", [Local::Downloaded], |r| r.get(0))
            .unwrap()
            .unwrap();
        assert_eq!(s, Local::Downloaded);
        assert!(
            db.one("SELECT 'nope'", [], |r| r.get::<_, Kind>(0))
                .is_err()
        );
    }
}
