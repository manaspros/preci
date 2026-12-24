//! What every route shares: error answers, the body limit, and running blocking work.

use std::fmt;
use std::time::Duration;

use anyhow::Result;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde_json::json;

use crate::App;
use crate::store::HasNul;

/// Larger request bodies get 413. GitHub can send larger push events; the sweep covers those.
pub const MAX_BODY: usize = 1024 * 1024;
/// How long a request may take to send its body.
const BODY_TIMEOUT: Duration = Duration::from_secs(30);

/// An error answer: `{"error": code, "message": what happened, "next": what to do}`.
///
/// It is also a normal error, so code inside [`blocking`] can return one with `?` or `.into()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    pub next: String,
}

impl ApiError {
    pub fn new(
        status: StatusCode,
        code: &'static str,
        message: impl Into<String>,
        next: impl Into<String>,
    ) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            next: next.into(),
        }
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ApiError {}

impl From<anyhow::Error> for ApiError {
    /// Passes an `ApiError` through. Anything else is logged, and the caller learns only that it broke.
    fn from(error: anyhow::Error) -> Self {
        error.downcast::<Self>().unwrap_or_else(|error| {
            if error.is::<HasNul>() {
                return Self::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_text",
                    "The request has a NUL character in it, which can't be stored.",
                    "Remove that character and send it again.",
                );
            }
            tracing::error!("request failed: {error:#}");
            Self::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "The server had a problem. The details are in its log.",
                "Try again. If it keeps failing, show an admin the server's log.",
            )
        })
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = json!({"error": self.code, "message": self.message, "next": self.next});
        (self.status, Json(body)).into_response()
    }
}

/// Runs database and GitHub work on a thread that may block.
pub async fn blocking<T: Send + 'static>(
    app: &App,
    f: impl FnOnce(&App) -> Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    let app = app.clone();
    match tokio::task::spawn_blocking(move || f(&app)).await {
        Ok(result) => result.map_err(ApiError::from),
        Err(stopped) => Err(anyhow::Error::new(stopped).into()),
    }
}

/// Turns routes into the final router: the body limit, and JSON answers for unknown paths and methods.
pub fn finish(routes: Router<App>, app: App) -> Router {
    routes
        .fallback(|| async {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "no_such_route",
                "There is nothing at this address.",
                "Check the address. If the preci CLI sent this, update preci-server.",
            )
        })
        .method_not_allowed_fallback(|| async {
            ApiError::new(
                StatusCode::METHOD_NOT_ALLOWED,
                "wrong_method",
                "This address doesn't accept this kind of request.",
                "If the preci CLI sent this, update preci-server.",
            )
        })
        .layer(middleware::from_fn(limit_body))
        .with_state(app)
}

/// Reads the whole body first, so the limit also holds for handlers that ignore it.
async fn limit_body(request: Request, next: Next) -> Response {
    let (parts, body) = request.into_parts();
    let read = axum::body::to_bytes(body, MAX_BODY);
    let Ok(read) = tokio::time::timeout(BODY_TIMEOUT, read).await else {
        return ApiError::new(
            StatusCode::REQUEST_TIMEOUT,
            "body_too_slow",
            "The request didn't arrive within 30 seconds.",
            "Check the connection and send it again.",
        )
        .into_response();
    };
    match read {
        Ok(bytes) => {
            next.run(Request::from_parts(parts, Body::from(bytes)))
                .await
        }
        // Also a connection that broke while sending, but then nobody reads the answer.
        Err(_) => ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "body_too_large",
            "The request is larger than 1 MiB.",
            "Send less data.",
        )
        .into_response(),
    }
}
