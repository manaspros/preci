//! The setup wizard: static files from `wizard/dist`, built into the binary.
//!
//! The page holds no data. Its script reads it from the API, and builds it from text nodes, so a
//! name from a repo or a developer is never read as HTML.

use std::borrow::Cow;

use anyhow::Result;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderName, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;

use crate::app::App;
use crate::http::{ApiError, blocking};
use crate::settings;

/// `wizard/dist`, which is committed so that building the server needs no Node.
#[derive(rust_embed::RustEmbed)]
#[folder = "../../wizard/dist"]
pub struct Assets;

/// Scripts and styles only from our own files, and no page of ours inside another site.
///
/// There is no `form-action`: the wizard posts a form to GitHub, and browsers apply the rule to
/// the redirects after it too, which can lead to a company's own sign-in page.
const POLICY: &str =
    "default-src 'self'; base-uri 'none'; object-src 'none'; frame-ancestors 'none'";

pub fn routes() -> Router<App> {
    Router::new()
        .route("/setup", get(setup))
        .route("/assets/{file}", get(asset))
}

/// The wizard. The token in the link isn't checked here, because the page itself is no secret: every
/// call it makes needs the token.
async fn setup(State(app): State<App>) -> Result<Response, ApiError> {
    if blocking(&app, |app| settings::setup_finished(app.store.as_ref())).await? {
        return Ok(Redirect::to(&format!("{}/", app.urls.public)).into_response());
    }
    Ok(file("setup.html", "text/html; charset=utf-8"))
}

async fn asset(Path(name): Path<String>) -> Response {
    let kind = match name.rsplit_once('.') {
        Some((_, "js")) => "text/javascript; charset=utf-8",
        Some((_, "css")) => "text/css; charset=utf-8",
        _ => return no_such_file(),
    };
    file(&name, kind)
}

fn file(name: &str, kind: &'static str) -> Response {
    let Some(file) = Assets::get(name) else {
        return no_such_file();
    };
    let headers: [(HeaderName, &str); 5] = [
        (header::CONTENT_TYPE, kind),
        (header::CONTENT_SECURITY_POLICY, POLICY),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        // The setup link has the token in its query, so other sites get our origin at most.
        (header::REFERRER_POLICY, "strict-origin-when-cross-origin"),
        // The names stay the same when the server is updated.
        (header::CACHE_CONTROL, "no-cache"),
    ];
    let body = match file.data {
        Cow::Borrowed(bytes) => bytes.into_response(),
        Cow::Owned(bytes) => bytes.into_response(),
    };
    (headers, body).into_response()
}

fn no_such_file() -> Response {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "no_such_file",
        "The server has no such file.",
        "Reload the page.",
    )
    .into_response()
}
