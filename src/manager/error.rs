//! Errors with something to say to the person who caused them.

use std::fmt;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

/// A refusal: sent to the client as is.
#[derive(Debug)]
pub struct Refusal(pub StatusCode, pub String);

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.1)
    }
}

impl std::error::Error for Refusal {}

pub fn bad(msg: impl Into<String>) -> anyhow::Error {
    Refusal(StatusCode::BAD_REQUEST, msg.into()).into()
}

pub fn conflict(msg: impl Into<String>) -> anyhow::Error {
    Refusal(StatusCode::CONFLICT, msg.into()).into()
}

pub fn forbidden(msg: impl Into<String>) -> anyhow::Error {
    Refusal(StatusCode::FORBIDDEN, msg.into()).into()
}

pub fn not_found(what: &str) -> anyhow::Error {
    Refusal(StatusCode::NOT_FOUND, format!("{what} not found")).into()
}

/// What API handlers fail with: a [`Refusal`] keeps its status and message,
/// a failure of something else we asked (metadata, a client) is a 502 with
/// its message when wrapped by [`upstream`], anything else is logged.
pub struct ApiError(anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(e: E) -> Self {
        Self(e.into())
    }
}

/// Report a failure of another service to the caller instead of hiding it.
pub fn upstream(e: anyhow::Error) -> anyhow::Error {
    if e.downcast_ref::<Refusal>().is_some() {
        return e;
    }
    Refusal(StatusCode::BAD_GATEWAY, format!("{e:#}")).into()
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, msg) = match self.0.downcast_ref::<Refusal>() {
            Some(Refusal(s, m)) => (*s, m.clone()),
            None => {
                tracing::error!("API: {:#}", self.0);
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "something went wrong; see the log".into(),
                )
            }
        };
        (status, Json(json!({ "error": msg }))).into_response()
    }
}
