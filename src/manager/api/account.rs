//! Signing in, one's own account, and managing users and roles.

use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::{Context, Result};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use reqwest::RequestBuilder;
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use super::{Api, AppState, Body, COOKIE, Me, Visitor, cookie, ok};
use crate::catalog::unix_now;
use crate::manager::Manager;
use crate::manager::auth::{self, Permission, Role, User, UserPatch};
use crate::manager::error::{ApiError, Refusal, bad, conflict, forbidden, upstream};

/// Sign-ins with Plex in progress: our token -> (Plex's PIN id, started).
#[derive(Default)]
pub struct PlexPins(Mutex<HashMap<String, (u64, u64)>>);

/// What the sign-in page needs to know.
pub async fn status(State(m): AppState) -> Api {
    let s = m.settings();
    Ok(Json(json!({
        "setup": !auth::any_users(&m.db)?,
        "plex": s.plex.sign_in && m.plex().is_some(),
        "version": env!("CARGO_PKG_VERSION"),
    })))
}

fn signed_in(m: &Manager, user: i64, https: bool) -> Result<Response, ApiError> {
    let token = auth::start_session(&m.db, user)?;
    Ok((
        [(header::SET_COOKIE, set_cookie(&token, 30 * 86_400, https))],
        Json(json!({ "ok": true, "signed_in": true })),
    )
        .into_response())
}

fn set_cookie(token: &str, age: u64, https: bool) -> HeaderValue {
    let secure = if https { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={age}{secure}"
    ))
    .expect("hex is a valid header")
}

#[derive(Deserialize)]
pub struct Credentials {
    username: String,
    password: String,
}

/// Create the first account, an admin.
pub async fn setup(State(m): AppState, v: Visitor, Body(c): Body<Credentials>) -> Api<Response> {
    if auth::any_users(&m.db)? {
        return Err(conflict("this server is set up already").into());
    }
    let admin = auth::roles(&m.db)?
        .into_iter()
        .find(|r| r.can(Permission::Admin))
        .context("no admin role")?;
    let id = auth::create_user(&m.db, &c.username, None, &c.password, admin.id).await?;
    // Two at the same time: the first one wins.
    if auth::users(&m.db)?.first().map(|u| u.id) != Some(id) {
        m.db.exec("DELETE FROM users WHERE id = ?", [id])?;
        return Err(conflict("this server is set up already").into());
    }
    m.db.event(
        "setup",
        Some(id),
        None,
        &format!("{} set up this server", c.username),
    );
    signed_in(&m, id, v.https)
}

pub async fn login(State(m): AppState, v: Visitor, Body(c): Body<Credentials>) -> Api<Response> {
    let id = auth::sign_in(&m.db, &m.throttle, &v.address, &c.username, &c.password).await?;
    signed_in(&m, id, v.https)
}

pub async fn logout(State(m): AppState, v: Visitor, headers: HeaderMap) -> Api<Response> {
    if let Some(token) = cookie(&headers) {
        auth::end_session(&m.db, token)?;
    }
    Ok(([(header::SET_COOKIE, set_cookie("", 0, v.https))], ok()).into_response())
}

fn view(m: &Manager, u: &User) -> Value {
    let mut v = json!(u);
    let all = [
        Permission::Admin,
        Permission::ManageUsers,
        Permission::ApproveRequests,
        Permission::ManageLibrary,
        Permission::RequestMovies,
        Permission::RequestTv,
        Permission::AutoApprove,
        Permission::ChooseStorage,
    ];
    let mut can: Vec<Value> = all
        .iter()
        .filter(|p| u.can(**p))
        .map(|p| json!(p))
        .collect();
    // Someone whose role is a step of the approval chain sees requests, too.
    if m.decides(u) && !u.can(Permission::ApproveRequests) {
        can.push(json!("approve_step"));
    }
    v["can"] = json!(can);
    v
}

pub async fn me(State(m): AppState, Me(u): Me) -> Api {
    let mut v = view(&m, &u);
    let settings = m.settings();
    v["default_storage"] = json!(settings.requests.default_storage);
    v["upcoming"] = json!(crate::manager::meta::is_official(&settings.metadata));
    Ok(Json(v))
}

#[derive(Deserialize)]
pub struct OwnPatch {
    email: Option<String>,
    password: Option<String>,
    /// Needed to change the password.
    current: Option<String>,
}

pub async fn update_me(
    State(m): AppState,
    Me(u): Me,
    v: Visitor,
    Body(p): Body<OwnPatch>,
) -> Api<Response> {
    if u.row_id().is_none() {
        return Err(bad("the API key has no account").into());
    }
    if p.password.is_some() && u.password {
        let current = p.current.as_deref().unwrap_or("");
        auth::sign_in(&m.db, &m.throttle, &v.address, &u.username, current)
            .await
            .map_err(|e| match e.downcast_ref::<Refusal>() {
                Some(r) if r.0 == StatusCode::UNAUTHORIZED => {
                    forbidden("the current password is wrong")
                }
                _ => e,
            })?;
    }
    let changed = p.password.is_some();
    let patch = UserPatch {
        email: p.email,
        password: p.password,
        ..UserPatch::default()
    };
    auth::update_user(&m.db, u.id, patch).await?;
    if changed {
        // That signed out every session: start a new one here.
        return signed_in(&m, u.id, v.https);
    }
    Ok(ok().into_response())
}

pub async fn users(State(m): AppState, Me(u): Me) -> Api {
    u.need(Permission::ManageUsers)?;
    let mut list = Vec::new();
    for u in auth::users(&m.db)? {
        let requests =
            m.db.count("SELECT COUNT(*) FROM requests WHERE user_id = ?", [u.id])?;
        let mut v = json!(u);
        v["requests"] = json!(requests);
        list.push(v);
    }
    Ok(Json(json!(list)))
}

/// Only admins hand out or touch admin rights.
fn may_give(m: &Manager, u: &User, role: &Role) -> Result<()> {
    if role.can(Permission::Admin) && !u.can(Permission::Admin) {
        return Err(forbidden("only an admin can do this to an admin"));
    }
    // Nobody hands out more than they have.
    if let Some(p) = role.permissions.iter().find(|p| !u.can(**p)) {
        return Err(forbidden(format!(
            "that role includes a permission you don't have ({})",
            json!(p).as_str().unwrap_or("?").replace('_', " ")
        )));
    }
    // A role in the approval chain is a power of its own.
    if role.id != u.role.id && !u.can(Permission::Admin) && m.chain().contains(&role.id) {
        return Err(forbidden(
            "that role approves requests; only an admin can do this",
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct NewUser {
    username: String,
    #[serde(default)]
    email: Option<String>,
    password: String,
    role_id: i64,
}

pub async fn create_user(State(m): AppState, Me(u): Me, Body(n): Body<NewUser>) -> Api {
    u.need(Permission::ManageUsers)?;
    may_give(&m, &u, &auth::role(&m.db, n.role_id)?)?;
    let email = n.email.as_deref().map(str::trim).filter(|e| !e.is_empty());
    let id = auth::create_user(&m.db, &n.username, email, &n.password, n.role_id).await?;
    m.db.event(
        "user_added",
        u.row_id(),
        None,
        &format!("{} added the user {}", u.username, n.username),
    );
    Ok(Json(json!({ "id": id })))
}

pub async fn update_user(
    State(m): AppState,
    Me(u): Me,
    Path(id): Path<i64>,
    Body(p): Body<UserPatch>,
) -> Api {
    u.need(Permission::ManageUsers)?;
    may_give(&m, &u, &auth::user(&m.db, id)?.role)?;
    if let Some(r) = p.role_id {
        may_give(&m, &u, &auth::role(&m.db, r)?)?;
    }
    auth::update_user(&m.db, id, p).await?;
    Ok(ok())
}

pub async fn delete_user(State(m): AppState, Me(u): Me, Path(id): Path<i64>) -> Api {
    u.need(Permission::ManageUsers)?;
    let other = auth::user(&m.db, id)?;
    may_give(&m, &u, &other.role)?;
    if id == u.id {
        return Err(bad("you can't delete yourself").into());
    }
    auth::delete_user(&m.db, id)?;
    m.db.event(
        "user_removed",
        u.row_id(),
        None,
        &format!("{} removed the user {}", u.username, other.username),
    );
    Ok(ok())
}

pub async fn roles(State(m): AppState, Me(u): Me) -> Api {
    u.need(Permission::ManageUsers)?;
    Ok(Json(json!(auth::roles(&m.db)?)))
}

pub async fn save_role(State(m): AppState, Me(u): Me, Body(r): Body<Role>) -> Api {
    u.need(Permission::Admin)?;
    Ok(Json(json!({ "id": auth::save_role(&m.db, &r)? })))
}

pub async fn delete_role(State(m): AppState, Me(u): Me, Path(id): Path<i64>) -> Api {
    u.need(Permission::Admin)?;
    let _one = m.saving.lock().await;
    if m.chain().contains(&id) {
        return Err(conflict(
            "this role approves requests; take it out of the approval chain first",
        )
        .into());
    }
    auth::delete_role(&m.db, id)?;
    Ok(ok())
}

// ------------------------------------------------------------- Plex sign-in

/// plex.tv, unless a test says otherwise.
fn plex_tv() -> String {
    std::env::var("PLEXSTREAM_PLEX_TV").unwrap_or_else(|_| "https://plex.tv".into())
}

async fn plex_json(m: &Manager, req: RequestBuilder) -> Result<Value> {
    let r = req
        .header("Accept", "application/json")
        .header("X-Plex-Product", "plexstream")
        .header("X-Plex-Client-Identifier", &m.client_id)
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| anyhow::anyhow!("asking Plex: {}", e.without_url()))?;
    Ok(r.json().await?)
}

pub async fn plex_start(State(m): AppState, _: Visitor) -> Api {
    let allowed = m.settings().plex.sign_in && m.plex().is_some();
    if !allowed {
        return Err(forbidden("signing in with Plex is turned off").into());
    }
    let req = m
        .client
        .post(format!("{}/api/v2/pins?strong=true", plex_tv()));
    let pin = plex_json(&m, req).await.map_err(upstream)?;
    let (Some(id), Some(code)) = (pin["id"].as_u64(), pin["code"].as_str()) else {
        return Err(upstream(anyhow::anyhow!("unexpected answer from Plex")).into());
    };
    let state = auth::random_hex(24);
    {
        let mut pins = m.plex_pins.0.lock().unwrap();
        let now = unix_now();
        pins.retain(|_, (_, at)| now.saturating_sub(*at) < 1800);
        if pins.len() > 1000 {
            return Err(conflict("too many sign-ins at once; try again later").into());
        }
        pins.insert(state.clone(), (id, now));
    }
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("clientID", &m.client_id)
        .append_pair("code", code)
        .append_pair("context[device][product]", "plexstream")
        .finish();
    Ok(Json(json!({
        "url": format!("https://app.plex.tv/auth#?{query}"),
        "state": state,
    })))
}

#[derive(Deserialize)]
pub struct PlexState {
    state: String,
}

/// Has the person signed in at Plex yet? If so, sign them in here, or link
/// the Plex account to the one signed in already.
pub async fn plex_check(
    State(m): AppState,
    v: Visitor,
    headers: HeaderMap,
    Body(p): Body<PlexState>,
) -> Api<Response> {
    let pin = m.plex_pins.0.lock().unwrap().get(&p.state).map(|p| p.0);
    let Some(pin) = pin else {
        return Err(bad("this sign-in expired; start again").into());
    };
    let req = m.client.get(format!("{}/api/v2/pins/{pin}", plex_tv()));
    let answer = plex_json(&m, req).await.map_err(upstream)?;
    let Some(token) = answer["authToken"].as_str() else {
        return Ok(Json(json!({ "waiting": true })).into_response());
    };
    m.plex_pins.0.lock().unwrap().remove(&p.state);
    let req = m
        .client
        .get(format!("{}/api/v2/user", plex_tv()))
        .header("X-Plex-Token", token);
    let account = plex_json(&m, req).await.map_err(upstream)?;
    let plex_id = account["id"].as_i64().context("Plex sent no account id")?;

    if !can_see_server(&m, token).await.map_err(upstream)? {
        return Err(forbidden("your Plex account has no access to this server").into());
    }
    let me = match cookie(&headers) {
        Some(t) => auth::session_user(&m.db, t)?,
        None => None,
    };
    if let Some(me) = me {
        let taken = m.db.count(
            "SELECT COUNT(*) FROM users WHERE plex_id = ? AND id <> ?",
            [plex_id, me.id],
        )?;
        if taken > 0 {
            return Err(conflict("that Plex account belongs to another user here").into());
        }
        m.db.exec(
            "UPDATE users SET plex_id = ? WHERE id = ?",
            [plex_id, me.id],
        )?;
        return Ok(Json(json!({ "linked": true })).into_response());
    }
    let name = ["friendlyName", "username", "title"]
        .iter()
        .find_map(|k| account[*k].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("plex");
    let id = auth::plex_user(
        &m.db,
        plex_id,
        name,
        account["email"].as_str(),
        m.plex_role()?,
    )?;
    if auth::user(&m.db, id)?.disabled {
        return Err(forbidden("this account is disabled").into());
    }
    signed_in(&m, id, v.https)
}

/// Whether the Plex account behind `token` owns or shares our Plex server.
async fn can_see_server(m: &Manager, token: &str) -> Result<bool> {
    let plex = m.plex().context("no Plex server is set up")?;
    let url = Url::parse(&format!("{}/identity", plex.url.trim_end_matches('/')))?;
    let ours = plex_json(m, m.client.get(url)).await?;
    let ours = ours["MediaContainer"]["machineIdentifier"]
        .as_str()
        .context("the Plex server didn't say who it is")?
        .to_owned();
    let req = m
        .client
        .get(format!("{}/api/v2/resources?includeHttps=1", plex_tv()))
        .header("X-Plex-Token", token);
    let list = plex_json(m, req).await?;
    Ok(list.as_array().into_iter().flatten().any(|r| {
        r["clientIdentifier"].as_str() == Some(&ours)
            && r["provides"]
                .as_str()
                .is_some_and(|p| p.split(',').any(|p| p == "server"))
    }))
}
