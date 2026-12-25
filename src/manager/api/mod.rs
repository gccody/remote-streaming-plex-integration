//! The JSON API under `/api/v1` and the web UI that uses it.
//!
//! Signed in = a session cookie, or the API key in `X-Api-Key` (which may do
//! everything). Requests that change something with a cookie also need an
//! `X-Plexstream` header, which other websites can't make a browser send.

mod account;
mod admin;
mod browse;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{ConnectInfo, DefaultBodyLimit, FromRequest, FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use moka::future::Cache;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::Manager;
use super::auth::{self, User};
use super::error::{ApiError, Refusal};
use super::release::Judged;

pub use account::PlexPins;

const COOKIE: &str = "plexstream_session";

type Api<T = Json<Value>> = Result<T, ApiError>;
type AppState = axum::extract::State<Arc<Manager>>;

/// Results of searches by hand, until one is picked: their links hold the
/// indexers' keys, so browsers only get a number.
pub type Searches = Cache<String, Arc<Vec<Judged>>>;

pub fn searches() -> Searches {
    Cache::builder()
        .max_capacity(200)
        .time_to_live(Duration::from_secs(3600))
        .build()
}

pub fn router(m: Arc<Manager>) -> Router {
    let api = Router::new()
        .route("/status", get(account::status))
        .route("/setup", post(account::setup))
        .route("/login", post(account::login))
        .route("/logout", post(account::logout))
        .route("/plex/start", post(account::plex_start))
        .route("/plex/check", post(account::plex_check))
        .route("/me", get(account::me).patch(account::update_me))
        .route("/users", get(account::users).post(account::create_user))
        .route(
            "/users/{id}",
            patch(account::update_user).delete(account::delete_user),
        )
        .route("/roles", get(account::roles).post(account::save_role))
        .route("/roles/{id}", delete(account::delete_role))
        .route("/discover/{list}", get(browse::discover))
        .route("/search", get(browse::search))
        .route("/media/{kind}/{tmdb}", get(browse::media))
        .route("/media/{kind}/{tmdb}/season/{n}", get(browse::season))
        .route(
            "/requests",
            get(browse::requests).post(browse::create_request),
        )
        .route("/requests/{id}", delete(browse::delete_request))
        .route("/requests/{id}/{decision}", post(browse::decide))
        .route("/library", get(browse::library))
        .route(
            "/library/{id}",
            get(browse::title)
                .patch(browse::update_title)
                .delete(browse::delete_title),
        )
        .route("/library/{id}/storage", post(browse::set_storage))
        .route("/library/{id}/retry", post(browse::retry))
        .route("/library/{id}/refresh", post(browse::refresh))
        .route("/library/{id}/convert", post(browse::convert))
        .route("/library/{id}/releases", get(browse::releases))
        .route("/library/{id}/grab", post(browse::grab))
        .route("/library/{id}/subtitles", post(browse::subtitles))
        .route("/library/{id}/blocklist", delete(browse::clear_blocklist))
        // Ad blockers stop calls named like tracking (`/activity`, `/events`).
        .route("/queue", get(browse::queue))
        .route("/downloads/{id}", delete(browse::cancel_download))
        .route("/history", get(browse::history))
        .route("/calendar", get(browse::calendar))
        .route("/settings", get(admin::settings))
        .route("/settings/{section}", put(admin::save_settings))
        .route("/test/{what}", post(admin::test))
        .route("/system", get(admin::system))
        .route("/system/api-key", post(admin::new_api_key))
        .route("/adopt", post(admin::adopt))
        .fallback(|| async {
            (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "no such call" })),
            )
        })
        .layer(DefaultBodyLimit::max(1 << 20));
    Router::new()
        .nest("/api/v1", api)
        .route("/health", get(|| async { "ok" }))
        .fallback(page)
        .layer(middleware::from_fn(headers))
        .with_state(m)
}

/// Headers every answer gets.
async fn headers(req: Request, next: Next) -> Response {
    let is_api = req.uri().path().starts_with("/api/");
    let mut r = next.run(req).await;
    let h = r.headers_mut();
    let mut set = |k, v| h.insert(k, HeaderValue::from_static(v));
    set(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(header::X_FRAME_OPTIONS, "DENY");
    set(header::REFERRER_POLICY, "same-origin");
    set(
        header::CONTENT_SECURITY_POLICY,
        "default-src 'self'; img-src 'self' data: https://image.tmdb.org; \
         frame-ancestors 'none'; base-uri 'none'; form-action 'self'",
    );
    if is_api {
        set(header::CACHE_CONTROL, "no-store");
    }
    r
}

/// The web UI, built into the program.
macro_rules! assets {
    ($($path:literal => $type:literal),+ $(,)?) => {
        const ASSETS: &[(&str, &str, &[u8])] = &[
            $((concat!("/", $path), $type, include_bytes!(concat!("../../../web/", $path)))),+
        ];
    };
}

assets! {
    "index.html" => "text/html; charset=utf-8",
    "style.css" => "text/css; charset=utf-8",
    "icon.svg" => "image/svg+xml",
    "fonts/archivo.woff2" => "font/woff2",
    "js/app.js" => "text/javascript; charset=utf-8",
    "js/ui.js" => "text/javascript; charset=utf-8",
    "js/account.js" => "text/javascript; charset=utf-8",
    "js/browse.js" => "text/javascript; charset=utf-8",
    "js/library.js" => "text/javascript; charset=utf-8",
    "js/admin.js" => "text/javascript; charset=utf-8",
}

/// A file of the web UI. Any other path is one of its pages.
async fn page(method: Method, uri: Uri) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let found = ASSETS.iter().find(|a| a.0 == uri.path());
    let looks_like_file = uri
        .path()
        .rsplit('/')
        .next()
        .is_some_and(|n| n.contains('.'));
    let (_, ctype, body) = match found {
        Some(a) => a,
        None if looks_like_file => return StatusCode::NOT_FOUND.into_response(),
        None => &ASSETS[0],
    };
    (
        [
            (header::CONTENT_TYPE, *ctype),
            // Checked again after every update.
            (header::CACHE_CONTROL, "no-cache"),
        ],
        *body,
    )
        .into_response()
}

fn cookie(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(COOKIE)?.strip_prefix('='))
}

/// Reject a change another website may have triggered.
fn same_site(parts: &Parts) -> Result<(), Refusal> {
    if parts.method != Method::GET
        && parts.method != Method::HEAD
        && !parts.headers.contains_key("x-plexstream")
    {
        return Err(Refusal(
            StatusCode::FORBIDDEN,
            "missing X-Plexstream header".into(),
        ));
    }
    Ok(())
}

/// Whoever makes the request; refuses strangers.
struct Me(User);

impl FromRequestParts<Arc<Manager>> for Me {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, m: &Arc<Manager>) -> Result<Self, ApiError> {
        if let Some(key) = parts.headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
            if auth::same_secret(key, &m.api_key.read().unwrap()) {
                return Ok(Self(User::api_key()));
            }
            return Err(Refusal(StatusCode::UNAUTHORIZED, "wrong API key".into()).into());
        }
        let user = match cookie(&parts.headers) {
            Some(token) => auth::session_user(&m.db, token)?,
            None => None,
        };
        let Some(user) = user else {
            return Err(Refusal(StatusCode::UNAUTHORIZED, "please sign in".into()).into());
        };
        same_site(parts)?;
        Ok(Self(user))
    }
}

/// Where a request comes from.
struct Visitor {
    address: String,
    https: bool,
}

impl FromRequestParts<Arc<Manager>> for Visitor {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, m: &Arc<Manager>) -> Result<Self, ApiError> {
        same_site(parts)?;
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0.ip().to_string())
            .unwrap_or_default();
        let forwarded = |name: &str| {
            // The last entry is the one our own proxy added.
            let v = parts
                .headers
                .get_all(name)
                .iter()
                .next_back()
                .filter(|_| m.cfg.trust_proxy)?;
            Some(v.to_str().ok()?.rsplit(',').next()?.trim().to_owned())
        };
        Ok(Self {
            address: forwarded("x-forwarded-for").unwrap_or(peer),
            https: forwarded("x-forwarded-proto").as_deref() == Some("https"),
        })
    }
}

/// A JSON body, with refusals in JSON as well.
struct Body<T>(T);

impl<T: DeserializeOwned> FromRequest<Arc<Manager>> for Body<T> {
    type Rejection = ApiError;

    async fn from_request(req: Request, m: &Arc<Manager>) -> Result<Self, ApiError> {
        match Json::<T>::from_request(req, m).await {
            Ok(Json(v)) => Ok(Self(v)),
            Err(e) => Err(Refusal(e.status(), e.body_text()).into()),
        }
    }
}

fn ok() -> Json<Value> {
    Json(json!({ "ok": true }))
}
