//! Helpers for tests. Behind the `testutil` feature, so a released server doesn't contain them.

use std::any::Any;
use std::sync::Arc;

use anyhow::Result;
use axum::extract::FromRequestParts;
use axum::http::{Request, StatusCode, header};
use preci_attest::keys::SecretKey;
use tempfile::TempDir;

use crate::App;
use crate::auth::{WebCaller, hash_secret, new_secret, session_cookie};
use crate::clock::ManualClock;
use crate::http::ApiError;
use crate::settings::{self, Urls};
use crate::store::{Row, Store, Val, open_sqlite};
use crate::vals;

/// Where the manual clock starts.
pub const START: i64 = 1_800_000_000;

/// A store that deletes its folder when dropped.
struct TempStore {
    // Dropped first: Windows can't delete an open file.
    store: Arc<dyn Store>,
    _folder: TempDir,
}

impl Store for TempStore {
    fn exec(&self, sql: &str, args: &[Val]) -> Result<u64> {
        self.store.exec(sql, args)
    }

    fn query(&self, sql: &str, args: &[Val]) -> Result<Vec<Row>> {
        self.store.query(sql, args)
    }

    fn tx(&self, f: &mut dyn FnMut(&dyn Store) -> Result<()>) -> Result<()> {
        self.store.tx(f)
    }
}

/// A server state on a temporary SQLite database, with a clock that only [`advance`] moves.
/// Setup isn't finished, and no workers run: call `app.jobs.run_due(&app)`.
pub fn test_app() -> App {
    let folder = tempfile::tempdir().expect("a temporary folder");
    let store = open_sqlite(&folder.path().join("preci.db")).expect("a new database");
    let store = Arc::new(TempStore {
        store,
        _folder: folder,
    });
    let urls = Urls::new("http://127.0.0.1:8787").expect("a valid address");
    App::new(store, Arc::new(ManualClock::new(START)), urls).expect("a new server state")
}

/// Moves the clock of a [`test_app`].
pub fn advance(app: &App, seconds: i64) {
    let clock: &dyn Any = app.clock.as_ref();
    clock
        .downcast_ref::<ManualClock>()
        .expect("a test_app")
        .advance(seconds);
}

fn new_user(app: &App, admin: bool) -> i64 {
    let subject = new_secret().expect("random bytes");
    let email = format!("{}@acme.test", &subject[..8]);
    app.store
        .query(
            "INSERT INTO users (issuer, subject, email, admin, created_at) \
             VALUES ('https://id.test', $1, $2, $3, $4) RETURNING id",
            &vals![subject, email, admin, app.clock.now()],
        )
        .and_then(|rows| rows[0].int("id"))
        .expect("a new user")
}

/// Enrolls a new device of a new user and logs it in for an hour. Returns its key and its token.
pub fn device_session(app: &App) -> (SecretKey, String) {
    let key = SecretKey::generate();
    let token = new_secret().expect("random bytes");
    let device = format!("dev_{}", &new_secret().expect("random bytes")[..16]);
    let user = new_user(app, false);
    let now = app.clock.now();
    app.store
        .exec(
            "INSERT INTO devices (id, user_id, name, public_key, created_at, expires_at) \
             VALUES ($1, $2, 'test laptop', $3, $4, $5)",
            &vals![
                &device,
                user,
                key.public().to_string(),
                now,
                now + 30 * 24 * 3600
            ],
        )
        .expect("a new device");
    app.store
        .exec(
            "INSERT INTO tokens (token_hash, kind, device_id, created_at, expires_at) \
             VALUES ($1, 'session', $2, $3, $4)",
            &vals![hash_secret(&token), &device, now, now + 3600],
        )
        .expect("a new token");
    (key, token)
}

/// Like [`device_session`], for a build host: a device that was enrolled with an enrollment token.
/// It has no repos yet.
pub fn host_session(app: &App) -> (SecretKey, String) {
    let (key, token) = device_session(app);
    app.store
        .exec(
            "INSERT INTO enroll_tokens (token_hash, created_by, created_at, expires_at, used_at, device_id) \
             SELECT $1, user_id, $2, $2, $2, id FROM devices WHERE public_key = $3",
            &vals![
                new_secret().expect("random bytes"),
                app.clock.now(),
                key.public().to_string()
            ],
        )
        .expect("a used enrollment token");
    (key, token)
}

/// The `Cookie` header of a signed-in admin, valid for 12 hours.
pub fn admin_cookie(app: &App) -> String {
    web_session(app, true)
}

/// The `Cookie` header of a signed-in user who isn't an admin.
pub fn user_cookie(app: &App) -> String {
    web_session(app, false)
}

fn web_session(app: &App, admin: bool) -> String {
    let session = new_secret().expect("random bytes");
    let now = app.clock.now();
    app.store
        .exec(
            "INSERT INTO web_sessions (token_hash, user_id, created_at, expires_at) VALUES ($1, $2, $3, $4)",
            &vals![hash_secret(&session), new_user(app, admin), now, now + 12 * 3600],
        )
        .expect("a new session");
    format!("{}={session}", session_cookie(&app.urls))
}

/// A working setup token, as printed at the first start.
pub fn setup_token(app: &App) -> String {
    settings::start_setup(app)
        .expect("a setup token")
        .expect("setup isn't finished")
}

/// What an admin function answered, shaped like an answer over HTTP, so that tests can check a
/// refusal's status, code and next step.
pub fn outcome<T>(result: Result<T>) -> (StatusCode, serde_json::Value) {
    match result {
        Ok(_) => (StatusCode::NO_CONTENT, serde_json::Value::Null),
        Err(error) => {
            let refused = error
                .downcast_ref::<ApiError>()
                .unwrap_or_else(|| panic!("not a refusal: {error:#}"));
            let body = serde_json::json!({
                "error": refused.code,
                "message": refused.message,
                "next": refused.next,
            });
            (refused.status, body)
        }
    }
}

/// Who a browser with this cookie is: refused as not signed in, "admin_only", or an admin (204).
pub async fn signed_in_admin(app: &App, cookie: &str) -> (StatusCode, serde_json::Value) {
    let request = Request::get("/")
        .header(header::COOKIE, cookie)
        .body(())
        .expect("a request");
    let (mut parts, ()) = request.into_parts();
    match WebCaller::from_request_parts(&mut parts, app).await {
        Ok(caller) if caller.admin => (StatusCode::NO_CONTENT, serde_json::Value::Null),
        Ok(_) => outcome::<()>(Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "admin_only",
            "Not an admin.",
            "Ask an admin.",
        )
        .into())),
        Err(refused) => outcome::<()>(Err(refused.into())),
    }
}

/// A new admin's id, for what records who did it.
pub fn admin_id(app: &App) -> i64 {
    new_user(app, true)
}
