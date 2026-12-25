//! People: roles, permissions, passwords and sessions.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use anyhow::{Context, Result, anyhow};
use argon2::Argon2;
use argon2::password_hash::rand_core::{OsRng, RngCore};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use rusqlite::{Row, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::db::Db;
use super::error::{Refusal, bad, conflict, forbidden, not_found};
use crate::catalog::unix_now;

const SESSION_DAYS: u64 = 30;
/// Failed sign-ins for one name from one address before a pause.
const MAX_FAILURES: u32 = 8;
const FAILURE_WINDOW: u64 = 15 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    /// Everything, settings included.
    Admin,
    ManageUsers,
    /// Approve or deny requests, and see everyone's.
    ApproveRequests,
    /// Change, retry and delete any title; pick releases by hand.
    ManageLibrary,
    RequestMovies,
    RequestTv,
    /// Own requests skip the approval chain.
    AutoApprove,
    /// Choose between online only and kept on the server, for own titles.
    ChooseStorage,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Role {
    #[serde(default)]
    pub id: i64,
    pub name: String,
    pub permissions: Vec<Permission>,
    /// Requests allowed per `quota_days` (0 = no limit).
    #[serde(default)]
    pub movie_quota: u32,
    #[serde(default)]
    pub season_quota: u32,
    #[serde(default = "week")]
    pub quota_days: u32,
}

fn week() -> u32 {
    7
}

impl Role {
    fn read(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            name: r.get("name")?,
            permissions: serde_json::from_str(&r.get::<_, String>("permissions")?)
                .unwrap_or_default(),
            movie_quota: r.get("movie_quota")?,
            season_quota: r.get("season_quota")?,
            quota_days: r.get("quota_days")?,
        })
    }

    pub fn can(&self, p: Permission) -> bool {
        self.permissions.contains(&Permission::Admin) || self.permissions.contains(&p)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct User {
    pub id: i64,
    pub username: String,
    pub email: Option<String>,
    pub role: Role,
    pub disabled: bool,
    /// Signs in with Plex.
    pub plex: bool,
    /// Has a password.
    pub password: bool,
    pub created: u64,
    pub last_seen: Option<u64>,
}

const USER_COLS: &str = "u.id AS uid, u.username, u.email, u.disabled, u.created, u.last_seen,
    u.plex_id IS NOT NULL AS plex, u.password_hash IS NOT NULL AS has_password, r.*";

impl User {
    fn read(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("uid")?,
            username: r.get("username")?,
            email: r.get("email")?,
            role: Role::read(r)?,
            disabled: r.get("disabled")?,
            plex: r.get("plex")?,
            password: r.get("has_password")?,
            created: r.get("created")?,
            last_seen: r.get("last_seen")?,
        })
    }

    pub fn can(&self, p: Permission) -> bool {
        self.role.can(p)
    }

    pub fn need(&self, p: Permission) -> Result<()> {
        if self.can(p) {
            Ok(())
        } else {
            Err(forbidden("your role doesn't allow this"))
        }
    }

    /// The API key's identity: not a row, may do everything.
    pub fn api_key() -> Self {
        Self {
            id: 0,
            username: "API key".into(),
            email: None,
            role: Role {
                id: 0,
                name: "API".into(),
                permissions: vec![Permission::Admin],
                movie_quota: 0,
                season_quota: 0,
                quota_days: 7,
            },
            disabled: false,
            plex: false,
            password: false,
            created: 0,
            last_seen: None,
        }
    }

    /// Its id for foreign keys.
    pub fn row_id(&self) -> Option<i64> {
        (self.id > 0).then_some(self.id)
    }
}

/// The roles a new installation starts with.
pub fn seed_roles(db: &Db) -> Result<()> {
    use Permission::*;
    if db.count("SELECT COUNT(*) FROM roles", [])? > 0 {
        return Ok(());
    }
    let roles: [(&str, &[Permission]); 4] = [
        ("Admin", &[Admin]),
        (
            "Manager",
            &[
                ApproveRequests,
                ManageLibrary,
                RequestMovies,
                RequestTv,
                AutoApprove,
                ChooseStorage,
            ],
        ),
        (
            "Trusted",
            &[RequestMovies, RequestTv, AutoApprove, ChooseStorage],
        ),
        ("Member", &[RequestMovies, RequestTv]),
    ];
    for (name, permissions) in roles {
        save_role(
            db,
            &Role {
                id: 0,
                name: name.into(),
                permissions: permissions.to_vec(),
                movie_quota: 0,
                season_quota: 0,
                quota_days: 7,
            },
        )?;
    }
    Ok(())
}

pub fn roles(db: &Db) -> Result<Vec<Role>> {
    db.list("SELECT * FROM roles ORDER BY id", [], Role::read)
}

pub fn role(db: &Db, id: i64) -> Result<Role> {
    db.one("SELECT * FROM roles WHERE id = ?", [id], Role::read)?
        .ok_or_else(|| not_found("role"))
}

/// Create (id 0) or change a role. Returns its id.
pub fn save_role(db: &Db, role: &Role) -> Result<i64> {
    let name = role.name.trim();
    if name.is_empty() {
        return Err(bad("a role needs a name"));
    }
    let taken = db.count(
        "SELECT COUNT(*) FROM roles WHERE name = ? AND id <> ?",
        params![name, role.id],
    )?;
    if taken > 0 {
        return Err(conflict(format!("there already is a role named {name}")));
    }
    let perms = serde_json::to_string(&role.permissions)?;
    let days = role.quota_days.max(1);
    if role.id == 0 {
        let conn = db.conn();
        conn.execute(
            "INSERT INTO roles (name, permissions, movie_quota, season_quota, quota_days)
             VALUES (?, ?, ?, ?, ?)",
            params![name, perms, role.movie_quota, role.season_quota, days],
        )?;
        return Ok(conn.last_insert_rowid());
    }
    let old = self::role(db, role.id)?;
    if old.can(Permission::Admin) && !role.can(Permission::Admin) {
        keep_an_admin(db, "r.id <> ?", role.id)?;
    }
    db.exec(
        "UPDATE roles SET name = ?, permissions = ?, movie_quota = ?, season_quota = ?,
         quota_days = ? WHERE id = ?",
        params![
            name,
            perms,
            role.movie_quota,
            role.season_quota,
            days,
            role.id
        ],
    )?;
    Ok(role.id)
}

pub fn delete_role(db: &Db, id: i64) -> Result<()> {
    let used = db.count("SELECT COUNT(*) FROM users WHERE role_id = ?", [id])?;
    if used > 0 {
        return Err(conflict(format!(
            "{used} people have this role; give them another one first"
        )));
    }
    db.exec("DELETE FROM roles WHERE id = ?", [id])?;
    Ok(())
}

/// Refuse a change after which nobody could administer the server: there
/// must be an active admin among the users matching `left`.
fn keep_an_admin(db: &Db, left: &str, id: i64) -> Result<()> {
    let admins = db.count(
        &format!(
            "SELECT COUNT(*) FROM users u JOIN roles r ON r.id = u.role_id
             WHERE u.disabled = 0 AND r.permissions LIKE '%\"admin\"%' AND {left}"
        ),
        [id],
    )?;
    if admins == 0 {
        return Err(conflict("this would leave the server without an admin"));
    }
    Ok(())
}

pub fn users(db: &Db) -> Result<Vec<User>> {
    db.list(
        &format!("SELECT {USER_COLS} FROM users u JOIN roles r ON r.id = u.role_id ORDER BY u.id"),
        [],
        User::read,
    )
}

pub fn user(db: &Db, id: i64) -> Result<User> {
    db.one(
        &format!("SELECT {USER_COLS} FROM users u JOIN roles r ON r.id = u.role_id WHERE u.id = ?"),
        [id],
        User::read,
    )?
    .ok_or_else(|| not_found("user"))
}

pub fn any_users(db: &Db) -> Result<bool> {
    Ok(db.count("SELECT COUNT(*) FROM users", [])? > 0)
}

fn check_username(db: &Db, name: &str, id: i64) -> Result<String> {
    let name = name.trim().to_owned();
    if name.is_empty() || name.len() > 64 || name.chars().any(char::is_control) {
        return Err(bad("a username has 1 to 64 characters"));
    }
    let taken = db.count(
        "SELECT COUNT(*) FROM users WHERE username = ? AND id <> ?",
        params![name, id],
    )?;
    if taken > 0 {
        return Err(conflict(format!("the username {name} is taken")));
    }
    Ok(name)
}

pub async fn create_user(
    db: &Db,
    name: &str,
    email: Option<&str>,
    password: &str,
    role_id: i64,
) -> Result<i64> {
    let name = check_username(db, name, 0)?;
    role(db, role_id)?;
    let hash = hash_password(password).await?;
    let conn = db.conn();
    conn.execute(
        "INSERT INTO users (username, email, password_hash, role_id, created)
         VALUES (?, ?, ?, ?, ?)",
        params![name, email, hash, role_id, unix_now()],
    )?;
    Ok(conn.last_insert_rowid())
}

/// The user of a Plex account, created on first sign-in.
pub fn plex_user(
    db: &Db,
    plex_id: i64,
    name: &str,
    email: Option<&str>,
    role_id: i64,
) -> Result<i64> {
    let found: Option<i64> = db.one("SELECT id FROM users WHERE plex_id = ?", [plex_id], |r| {
        r.get(0)
    })?;
    if let Some(id) = found {
        return Ok(id);
    }
    role(db, role_id)?;
    // Plex names can clash with local ones.
    let mut unique = name.trim().to_owned();
    let mut n = 1;
    while check_username(db, &unique, 0).is_err() {
        n += 1;
        if n > 99 {
            return Err(bad("this Plex account has no usable name"));
        }
        unique = format!(
            "{} {n}",
            if name.trim().is_empty() {
                "plex"
            } else {
                name.trim()
            }
        );
    }
    let conn = db.conn();
    conn.execute(
        "INSERT INTO users (username, email, plex_id, role_id, created) VALUES (?, ?, ?, ?, ?)",
        params![unique, email, plex_id, role_id, unix_now()],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Changes to a user; unset fields stay.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserPatch {
    pub username: Option<String>,
    pub email: Option<String>,
    pub password: Option<String>,
    pub role_id: Option<i64>,
    pub disabled: Option<bool>,
}

/// All of it or nothing.
pub async fn update_user(db: &Db, id: i64, p: UserPatch) -> Result<()> {
    // The slow part first; the rest happens at once.
    let hash = match &p.password {
        Some(pw) => Some(hash_password(pw).await?),
        None => None,
    };
    let old = user(db, id)?;
    let name = match &p.username {
        Some(n) => Some(check_username(db, n, id)?),
        None => None,
    };
    let new_role = match p.role_id {
        Some(r) => Some(role(db, r)?),
        None => None,
    };
    let demoted = new_role.is_some_and(|r| !r.can(Permission::Admin));
    if old.can(Permission::Admin) && (demoted || p.disabled == Some(true)) {
        keep_an_admin(db, "u.id <> ?", id)?;
    }
    let email = p.email.as_deref().map(str::trim);
    db.exec(
        "UPDATE users SET
           username = COALESCE(?1, username),
           email = CASE WHEN ?2 IS NULL THEN email ELSE NULLIF(?2, '') END,
           role_id = COALESCE(?3, role_id),
           disabled = COALESCE(?4, disabled),
           password_hash = COALESCE(?5, password_hash)
         WHERE id = ?6",
        params![name, email, p.role_id, p.disabled, hash, id],
    )?;
    if hash.is_some() || p.disabled == Some(true) {
        end_sessions(db, id)?;
    }
    Ok(())
}

pub fn delete_user(db: &Db, id: i64) -> Result<()> {
    if user(db, id)?.can(Permission::Admin) {
        keep_an_admin(db, "u.id <> ?", id)?;
    }
    db.exec("DELETE FROM users WHERE id = ?", [id])?;
    Ok(())
}

// ------------------------------------------------------------------ passwords

/// Hashing takes 19 MB each time: not for everybody at once.
static HASHING: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

pub async fn hash_password(pw: &str) -> Result<String> {
    if pw.chars().count() < 8 {
        return Err(bad("a password needs at least 8 characters"));
    }
    if pw.len() > 512 {
        return Err(bad("that password is too long"));
    }
    let pw = pw.to_owned();
    let _slot = HASHING.acquire().await?;
    tokio::task::spawn_blocking(move || {
        Argon2::default()
            .hash_password(pw.as_bytes(), &SaltString::generate(&mut OsRng))
            .map(|h| h.to_string())
            .map_err(|e| anyhow!("hashing a password: {e}"))
    })
    .await?
}

async fn verify(pw: &str, hash: &str) -> bool {
    let (pw, hash) = (pw.to_owned(), hash.to_owned());
    let _slot = HASHING.acquire().await;
    tokio::task::spawn_blocking(move || {
        PasswordHash::new(&hash)
            .is_ok_and(|h| Argon2::default().verify_password(pw.as_bytes(), &h).is_ok())
    })
    .await
    .unwrap_or(false)
}

/// Checked when the name is unknown, so both cases take equally long.
static DUMMY_HASH: LazyLock<String> = LazyLock::new(|| {
    Argon2::default()
        .hash_password(b"nobody", &SaltString::generate(&mut OsRng))
        .map(|h| h.to_string())
        .unwrap_or_default()
});

/// Recent failed sign-ins: per name and address, per address, and per name.
/// The last limit is high, so nobody can lock others out easily.
#[derive(Default)]
pub struct Throttle(Mutex<HashMap<String, (u32, u64)>>);

impl Throttle {
    fn keys(name: &str, from: &str) -> [(String, u32); 3] {
        let name = name.trim().to_lowercase();
        [
            (format!("{name}@{from}"), MAX_FAILURES),
            (format!("from {from}"), MAX_FAILURES * 5),
            (format!("name {name}"), MAX_FAILURES * 20),
        ]
    }

    /// Count an attempt, or refuse it. Counted before the password is looked
    /// at, so that many at once don't get past the limit.
    fn attempt(&self, keys: &[(String, u32)]) -> Result<()> {
        let now = unix_now();
        let mut m = self.0.lock().unwrap();
        m.retain(|_, (_, since)| now.saturating_sub(*since) < FAILURE_WINDOW);
        if keys
            .iter()
            .any(|(k, max)| m.get(k).is_some_and(|(n, _)| n >= max))
        {
            return Err(Refusal(
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                "too many failed attempts; try again in a while".into(),
            )
            .into());
        }
        for (k, _) in keys {
            m.entry(k.clone()).or_insert((0, now)).0 += 1;
        }
        Ok(())
    }

    /// The password was right: the attempt doesn't count.
    fn passed(&self, keys: &[(String, u32)]) {
        let mut m = self.0.lock().unwrap();
        m.remove(&keys[0].0);
        for (k, _) in &keys[1..] {
            if let Some(n) = m.get_mut(k) {
                n.0 = n.0.saturating_sub(1);
            }
        }
    }
}

/// Check a username and password. Returns the user's id.
pub async fn sign_in(
    db: &Db,
    throttle: &Throttle,
    from: &str,
    name: &str,
    pw: &str,
) -> Result<i64> {
    if name.len() > 256 || pw.len() > 512 {
        return Err(bad("that name or password is too long"));
    }
    let keys = Throttle::keys(name, from);
    throttle.attempt(&keys)?;
    let row: Option<(i64, Option<String>, bool)> = db.one(
        "SELECT id, password_hash, disabled FROM users WHERE username = ?",
        [name.trim()],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let hash = row
        .as_ref()
        .and_then(|r| r.1.clone())
        .unwrap_or_else(|| DUMMY_HASH.clone());
    let good = verify(pw, &hash).await;
    match row {
        Some((id, Some(_), disabled)) if good => {
            throttle.passed(&keys);
            if disabled {
                return Err(forbidden("this account is disabled"));
            }
            Ok(id)
        }
        _ => Err(Refusal(
            axum::http::StatusCode::UNAUTHORIZED,
            "wrong username or password".into(),
        )
        .into()),
    }
}

// ------------------------------------------------------------------- sessions

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    OsRng.fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn token_hash(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Start a session; returns the token for the cookie (only its hash is kept).
pub fn start_session(db: &Db, user_id: i64) -> Result<String> {
    let token = random_hex(32);
    let now = unix_now();
    db.exec(
        "INSERT INTO sessions (token_hash, user_id, created, expires) VALUES (?, ?, ?, ?)",
        params![
            token_hash(&token),
            user_id,
            now,
            now + SESSION_DAYS * 86_400
        ],
    )
    .context("starting a session")?;
    db.exec("DELETE FROM sessions WHERE expires < ?", [now])?;
    Ok(token)
}

pub fn session_user(db: &Db, token: &str) -> Result<Option<User>> {
    let now = unix_now();
    let hash = token_hash(token);
    let id: Option<i64> = db.one(
        "SELECT user_id FROM sessions WHERE token_hash = ? AND expires > ?",
        params![hash, now],
        |r| r.get(0),
    )?;
    let Some(id) = id else { return Ok(None) };
    let u = user(db, id)?;
    if u.disabled {
        return Ok(None);
    }
    // Slide the expiry, at most hourly.
    if u.last_seen.is_none_or(|t| now.saturating_sub(t) > 3600) {
        db.exec(
            "UPDATE users SET last_seen = ? WHERE id = ?",
            params![now, id],
        )?;
        db.exec(
            "UPDATE sessions SET expires = ? WHERE token_hash = ?",
            params![now + SESSION_DAYS * 86_400, hash],
        )?;
    }
    Ok(Some(u))
}

pub fn end_session(db: &Db, token: &str) -> Result<()> {
    db.exec(
        "DELETE FROM sessions WHERE token_hash = ?",
        [token_hash(token)],
    )?;
    Ok(())
}

pub fn end_sessions(db: &Db, user_id: i64) -> Result<()> {
    db.exec("DELETE FROM sessions WHERE user_id = ?", [user_id])?;
    Ok(())
}

/// Compare secrets without leaking where they differ.
pub fn same_secret(a: &str, b: &str) -> bool {
    !a.is_empty() && Sha256::digest(a.as_bytes()) == Sha256::digest(b.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(e: &anyhow::Error) -> u16 {
        e.downcast_ref::<Refusal>().unwrap().0.as_u16()
    }

    #[tokio::test]
    async fn accounts_and_sessions() {
        let db = Db::in_memory();
        seed_roles(&db).unwrap();
        seed_roles(&db).unwrap();
        let roles = roles(&db).unwrap();
        assert_eq!(roles.len(), 4);
        let (admin, member) = (roles[0].id, roles[3].id);
        assert!(!any_users(&db).unwrap());
        let a = create_user(&db, "root", None, "correct horse", admin)
            .await
            .unwrap();
        assert!(
            create_user(&db, "ROOT", None, "correct horse", member)
                .await
                .is_err()
        );
        assert!(create_user(&db, "x", None, "short", member).await.is_err());

        let t = Throttle::default();
        assert_eq!(
            sign_in(&db, &t, "ip", "Root", "correct horse")
                .await
                .unwrap(),
            a
        );
        let e = sign_in(&db, &t, "ip", "root", "wrong").await.unwrap_err();
        assert_eq!(status(&e), 401);

        let token = start_session(&db, a).unwrap();
        assert_eq!(session_user(&db, &token).unwrap().unwrap().id, a);
        assert!(session_user(&db, "nope").unwrap().is_none());

        // The last admin can't be demoted, disabled or deleted.
        let demote = || UserPatch {
            role_id: Some(member),
            ..Default::default()
        };
        assert_eq!(
            status(&update_user(&db, a, demote()).await.unwrap_err()),
            409
        );
        assert!(delete_user(&db, a).is_err());
        let mut r = role(&db, admin).unwrap();
        r.permissions.clear();
        assert!(save_role(&db, &r).is_err());
        let b = create_user(&db, "b", None, "correct horse", admin)
            .await
            .unwrap();
        update_user(&db, a, demote()).await.unwrap();
        assert!(!user(&db, a).unwrap().can(Permission::Admin));

        // A new password signs everyone out.
        update_user(
            &db,
            a,
            UserPatch {
                password: Some("another one".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(session_user(&db, &token).unwrap().is_none());
        assert!(delete_role(&db, member).is_err(), "in use");
        assert!(delete_user(&db, b).is_err());
    }

    #[tokio::test]
    async fn guessing_is_slowed_down() {
        let db = Db::in_memory();
        seed_roles(&db).unwrap();
        create_user(&db, "bob", None, "correct horse", 1)
            .await
            .unwrap();
        let t = Throttle::default();
        for _ in 0..MAX_FAILURES {
            assert!(sign_in(&db, &t, "ip", "bob", "nope nope").await.is_err());
        }
        let e = sign_in(&db, &t, "ip", "Bob", "correct horse")
            .await
            .unwrap_err();
        assert_eq!(status(&e), 429);
        // Someone guessing doesn't lock out the real one.
        assert!(
            sign_in(&db, &t, "home", "bob", "correct horse")
                .await
                .is_ok()
        );
    }

    #[test]
    fn plex_accounts() {
        let db = Db::in_memory();
        seed_roles(&db).unwrap();
        let a = plex_user(&db, 7, "ann", None, 4).unwrap();
        assert_eq!(plex_user(&db, 7, "renamed", None, 4).unwrap(), a);
        let b = plex_user(&db, 8, "Ann", None, 4).unwrap();
        assert_eq!(user(&db, b).unwrap().username, "Ann 2");
        assert!(user(&db, b).unwrap().plex);
    }

    #[test]
    fn secrets() {
        assert!(same_secret("a", "a"));
        assert!(!same_secret("a", "b"));
        assert!(!same_secret("", ""));
    }
}
