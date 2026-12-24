//! Provisioning through SCIM, driven over the real router the way Okta and Entra call it.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use preci_attest::keys::SecretKey;
use preci_server::auth::{SESSION_COOKIE, hash_secret, new_secret};
use preci_server::clock::ManualClock;
use preci_server::identity::devices;
use preci_server::scim::{self, may_sign_in};
use preci_server::settings::{self, DatabaseUrl, Urls};
use preci_server::store::{Row, Store, Val, open_postgres};
use preci_server::testutil::{
    START, admin_cookie, device_session, setup_token, test_app, user_cookie,
};
use preci_server::{App, router, vals};
use preci_stubs::StubOidc;
use serde_json::{Value, json};
use tower::ServiceExt;
use url::Url;

const ADMIN: &str = "admin@acme.test";
const ANN: &str = "ann@acme.test";
const USER: &str = "urn:ietf:params:scim:schemas:core:2.0:User";
const PATCH: &str = "urn:ietf:params:scim:api:messages:2.0:PatchOp";
const ERROR: &str = "urn:ietf:params:scim:api:messages:2.0:Error";
const LIST: &str = "urn:ietf:params:scim:api:messages:2.0:ListResponse";

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|_| panic!("not JSON: {}", self.body))
    }

    #[track_caller]
    fn is(self, status: StatusCode) -> Self {
        assert_eq!(self.status, status, "{}", self.body);
        self
    }

    /// An error in SCIM's own form (RFC 7644, section 3.12). Returns its `detail`.
    #[track_caller]
    fn scim_error(&self, status: StatusCode, kind: Option<&str>) -> String {
        assert_eq!(self.status, status, "{}", self.body);
        assert_eq!(
            self.headers[header::CONTENT_TYPE],
            "application/scim+json",
            "{}",
            self.body
        );
        let body = self.json();
        assert_eq!(body["schemas"], json!([ERROR]));
        assert_eq!(body["status"], status.as_str());
        assert_eq!(body.get("scimType").and_then(Value::as_str), kind);
        let detail = body["detail"].as_str().unwrap();
        assert!(!detail.is_empty());
        detail.to_string()
    }

    fn cookie(&self, name: &str) -> Option<String> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|line| line.to_str().unwrap())
            .find(|line| line.starts_with(&format!("{name}=")))
            .map(|line| line.split(';').next().unwrap().to_string())
    }
}

async fn send(app: &App, request: Request<Body>) -> Answer {
    let response = router(app.clone()).oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    Answer {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8(body.to_vec()).unwrap(),
    }
}

async fn call(
    app: &App,
    method: Method,
    path: &str,
    login: (header::HeaderName, String),
    body: Option<Value>,
) -> Answer {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(login.0, login.1)
        .header(header::ORIGIN, app.urls.origin())
        .header(header::CONTENT_TYPE, "application/scim+json")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .unwrap();
    send(app, request).await
}

fn bearer(token: &str) -> (header::HeaderName, String) {
    (header::AUTHORIZATION, format!("Bearer {token}"))
}

fn cookie(value: &str) -> (header::HeaderName, String) {
    (header::COOKIE, value.to_string())
}

async fn new_token(app: &App) -> String {
    scim::new_token(app.store.as_ref()).unwrap()
}

/// The identity provider's side.
struct Idp<'a> {
    app: &'a App,
    token: String,
}

impl<'a> Idp<'a> {
    async fn new(app: &'a App) -> Self {
        let token = new_token(app).await;
        // The admin who made the token must not count as the last one, or as another one.
        app.store
            .exec("UPDATE users SET admin = 0 WHERE subject <> 'x'", &[])
            .unwrap();
        Self { app, token }
    }

    async fn send(&self, method: Method, path: &str, body: Option<Value>) -> Answer {
        let path = format!("/scim/v2{path}");
        call(self.app, method, &path, bearer(&self.token), body).await
    }

    async fn get(&self, path: &str) -> Answer {
        self.send(Method::GET, path, None).await
    }

    async fn find(&self, filter: &str) -> Answer {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("filter", filter)
            .finish();
        self.get(&format!("/Users?{query}")).await
    }

    async fn add(&self, email: &str) -> String {
        let answer = self
            .send(Method::POST, "/Users", Some(person(email)))
            .await
            .is(StatusCode::CREATED);
        answer.json()["id"].as_str().unwrap().to_string()
    }

    async fn patch(&self, id: &str, operations: Value) -> Answer {
        let body = json!({"schemas": [PATCH], "Operations": operations});
        self.send(Method::PATCH, &format!("/Users/{id}"), Some(body))
            .await
    }

    async fn set_active(&self, id: &str, active: bool) -> Answer {
        self.patch(
            id,
            json!([{"op": "replace", "path": "active", "value": active}]),
        )
        .await
    }

    async fn delete(&self, id: &str) -> Answer {
        self.send(Method::DELETE, &format!("/Users/{id}"), None)
            .await
    }
}

fn person(email: &str) -> Value {
    json!({
        "schemas": [USER],
        "userName": email,
        "externalId": format!("ext-{email}"),
        "displayName": "Some One",
        "emails": [{"value": email, "type": "work", "primary": true}],
        "active": true,
    })
}

/// Someone who has signed in, with a browser session, a laptop and a build host.
struct Account {
    user: i64,
    cookie: String,
    laptop: String,
    host: String,
    host_key: SecretKey,
}

fn add_user(app: &App, email: &str, admin: bool) -> i64 {
    app.store
        .query(
            "INSERT INTO users (issuer, subject, email, admin, created_at, last_login_at) \
             VALUES ('https://id.test', $1, $2, $3, $4, $4) RETURNING id",
            &vals![format!("sub-{email}"), email, admin, START],
        )
        .unwrap()[0]
        .int("id")
        .unwrap()
}

fn add_token(app: &App, device: &str) -> String {
    let token = new_secret().unwrap();
    app.store
        .exec(
            "INSERT INTO tokens (token_hash, kind, device_id, created_at, expires_at) \
             VALUES ($1, 'session', $2, $3, $4)",
            &vals![hash_secret(&token), device, START, START + 3600],
        )
        .unwrap();
    token
}

/// A build host, enrolled with a token that this user made. Returns a CLI token of it.
async fn add_host(app: &App, user: i64, key: &SecretKey) -> String {
    let secret = add_enroll_token(app, user);
    let answer = enroll(app, &secret, key).await.is(StatusCode::OK);
    let device = answer.json()["device_id"].as_str().unwrap().to_string();
    add_token(app, &device)
}

fn add_enroll_token(app: &App, user: i64) -> String {
    let secret = new_secret().unwrap();
    app.store
        .exec(
            "INSERT INTO enroll_tokens (token_hash, created_by, created_at, expires_at) \
             VALUES ($1, $2, $3, $4)",
            &vals![hash_secret(&secret), user, START, START + 3600],
        )
        .unwrap();
    secret
}

async fn enroll(app: &App, token: &str, key: &SecretKey) -> Answer {
    let body =
        json!({"token": token, "device_name": "builder", "public_key": key.public().to_string()});
    let request = Request::post("/api/v1/login/enroll")
        .body(Body::from(body.to_string()))
        .unwrap();
    send(app, request).await
}

async fn account(app: &App, email: &str, admin: bool) -> Account {
    let user = add_user(app, email, admin);
    let session = new_secret().unwrap();
    app.store
        .exec(
            "INSERT INTO web_sessions (token_hash, user_id, created_at, expires_at) \
             VALUES ($1, $2, $3, $4)",
            &vals![hash_secret(&session), user, START, START + 3600],
        )
        .unwrap();
    let laptop = format!("dev_{email}");
    app.store
        .exec(
            "INSERT INTO devices (id, user_id, name, public_key, created_at, expires_at) \
             VALUES ($1, $2, 'laptop', $3, $4, $5)",
            &vals![
                &laptop,
                user,
                SecretKey::generate().public().to_string(),
                START,
                START + 30 * 24 * 3600
            ],
        )
        .unwrap();
    let host_key = SecretKey::generate();
    Account {
        user,
        cookie: format!("{SESSION_COOKIE}={session}"),
        laptop: add_token(app, &laptop),
        host: add_host(app, user, &host_key).await,
        host_key,
    }
}

impl Account {
    /// The answers to a session, a laptop and a host that ask for something.
    async fn tries(&self, app: &App) -> [StatusCode; 3] {
        let ask = |method, path, token: &str| {
            let login = bearer(token);
            async move {
                let answer = call(app, method, path, login, Some(json!({}))).await;
                assert!(!answer.body.contains("no_such_route"), "{path}");
                answer.status
            }
        };
        let laptop = ask(Method::GET, "/api/v1/bundles/latest", &self.laptop).await;
        let host = ask(Method::POST, "/api/v1/host/claim", &self.host).await;
        let page = call(
            app,
            Method::GET,
            "/login/device",
            cookie(&self.cookie),
            None,
        )
        .await
        .status;
        [page, laptop, host]
    }

    #[track_caller]
    fn is_admin(&self, app: &App) -> bool {
        let rows = app
            .store
            .query("SELECT admin FROM users WHERE id = $1", &vals![self.user])
            .unwrap();
        rows[0].int("admin").unwrap() == 1
    }

    fn live_devices(&self, app: &App) -> usize {
        app.store
            .query(
                "SELECT id FROM devices WHERE user_id = $1 AND revoked_at IS NULL",
                &vals![self.user],
            )
            .unwrap()
            .len()
    }

    async fn assert_in(&self, app: &App) {
        let [page, laptop, host] = self.tries(app).await;
        assert_eq!(page, StatusCode::OK);
        assert_ne!(laptop, StatusCode::UNAUTHORIZED);
        assert_ne!(host, StatusCode::UNAUTHORIZED);
        assert_eq!(self.live_devices(app), 2);
    }

    async fn assert_out(&self, app: &App) {
        let [page, laptop, host] = self.tries(app).await;
        // This page sends people who aren't signed in to the provider, or says that there is none.
        let signed_out = [StatusCode::SEE_OTHER, StatusCode::SERVICE_UNAVAILABLE];
        assert!(signed_out.contains(&page), "{page}");
        assert_eq!(laptop, StatusCode::UNAUTHORIZED);
        assert_eq!(host, StatusCode::UNAUTHORIZED);
        assert_eq!(self.live_devices(app), 0);
        let sessions = app
            .store
            .query(
                "SELECT token_hash FROM web_sessions WHERE user_id = $1",
                &vals![self.user],
            )
            .unwrap();
        assert!(sessions.is_empty());
    }
}

// --- The token -----------------------------------------------------------------------------------

const ROUTES: [(Method, &str); 9] = [
    (Method::GET, "/scim/v2/ServiceProviderConfig"),
    (Method::GET, "/scim/v2/ResourceTypes"),
    (Method::GET, "/scim/v2/Schemas"),
    (Method::GET, "/scim/v2/Users"),
    (Method::POST, "/scim/v2/Users"),
    (Method::GET, "/scim/v2/Users/nobody"),
    (Method::PUT, "/scim/v2/Users/nobody"),
    (Method::PATCH, "/scim/v2/Users/nobody"),
    (Method::DELETE, "/scim/v2/Users/nobody"),
];

#[tokio::test]
async fn only_the_scim_token_opens_scim_routes() {
    let app = test_app();
    let scim = new_token(&app).await;
    let device = device_session(&app).1;
    let host = add_host(
        &app,
        add_user(&app, "ops@acme.test", true),
        &SecretKey::generate(),
    )
    .await;
    let llm_run = new_secret().unwrap();
    let rows = app
        .store
        .query("SELECT device_id FROM tokens LIMIT 1", &[])
        .unwrap();
    app.store
        .exec(
            "INSERT INTO llm_runs (id, token_hash, device_id, repo, sha, check_name, trial, \
             created_at, expires_at) VALUES ('run', $1, $2, 'r', 's', 'c', 1, $3, $4)",
            &vals![
                hash_secret(&llm_run),
                rows[0].text("device_id").unwrap(),
                START,
                START + 7200
            ],
        )
        .unwrap();
    let others = [
        ("wrong", bearer(&"0".repeat(64))),
        ("empty", bearer("")),
        ("hash", bearer(&hash_secret(&scim))),
        ("not bearer", (header::AUTHORIZATION, scim.clone())),
        ("device", bearer(&device)),
        ("host", bearer(&host)),
        ("setup", bearer(&setup_token(&app))),
        ("llm_run", bearer(&llm_run)),
        ("person", cookie(&user_cookie(&app))),
        ("admin", cookie(&admin_cookie(&app))),
    ];
    for (method, path) in ROUTES {
        for (kind, login) in &others {
            let answer = call(
                &app,
                method.clone(),
                path,
                login.clone(),
                Some(person("eve@acme.test")),
            )
            .await;
            assert_eq!(
                answer.status,
                StatusCode::UNAUTHORIZED,
                "{method} {path} as {kind}"
            );
            answer.scim_error(StatusCode::UNAUTHORIZED, None);
            assert_eq!(answer.headers[header::WWW_AUTHENTICATE], "Bearer");
        }
        let body = Some(person("ok@acme.test"));
        let answer = call(&app, method.clone(), path, bearer(&scim), body).await;
        let expected = match (path.ends_with("nobody"), &method) {
            (true, _) => StatusCode::NOT_FOUND,
            (false, &Method::POST) => StatusCode::CREATED,
            (false, _) => StatusCode::OK,
        };
        assert_eq!(answer.status, expected, "{method} {path}: {}", answer.body);
    }
    // None of the refused calls added anyone.
    let people = app
        .store
        .query("SELECT user_name FROM scim_users", &[])
        .unwrap();
    assert_eq!(people.len(), 1);
    assert_eq!(people[0].text("user_name").unwrap(), "ok@acme.test");
}

#[tokio::test]
async fn the_scim_token_opens_nothing_else() {
    let app = test_app();
    let scim = new_token(&app).await;
    for (method, path) in [
        (Method::GET, "/api/v1/bundles/latest"),
        (Method::GET, "/api/v1/setup/admin"),
    ] {
        call(&app, method, path, bearer(&scim), None)
            .await
            .is(StatusCode::UNAUTHORIZED);
    }
}

/// People whom the identity provider never listed keep their devices until those expire.
#[tokio::test]
async fn devices_of_people_that_scim_never_listed_are_marked() {
    let app = test_app();
    account(&app, "ana@acme.test", false).await;
    account(&app, "bob@acme.test", false).await;
    let unlisted = || {
        let mut owners: Vec<String> = devices::all(&app)
            .unwrap()
            .into_iter()
            .filter(|device| device.unlisted)
            .map(|device| device.owner)
            .collect();
        owners.dedup();
        owners
    };
    assert!(unlisted().is_empty(), "without SCIM nobody is missing");

    let token = new_token(&app).await;
    let body = Some(person("ana@acme.test"));
    let path = "/scim/v2/Users";
    call(&app, Method::POST, path, bearer(&token), body)
        .await
        .is(StatusCode::CREATED);
    assert_eq!(unlisted(), ["bob@acme.test"]);
}

#[tokio::test]
async fn wrong_token_is_401() {
    let app = test_app();
    let wrong = || bearer(&"0".repeat(64));
    // Before there is any token, and after.
    call(&app, Method::GET, "/scim/v2/Users", wrong(), None)
        .await
        .scim_error(StatusCode::UNAUTHORIZED, None);
    new_token(&app).await;
    call(&app, Method::GET, "/scim/v2/Users", wrong(), None)
        .await
        .scim_error(StatusCode::UNAUTHORIZED, None);
}

#[tokio::test]
async fn token_stored_as_hash() {
    let app = test_app();
    let token = new_token(&app).await;
    let rows = app.store.query("SELECT value FROM settings", &[]).unwrap();
    let values: Vec<_> = rows.iter().map(|row| row.text("value").unwrap()).collect();
    assert!(values.contains(&hash_secret(&token).as_str()));
    assert!(!values.iter().any(|value| value.contains(&token)));
}

#[tokio::test]
async fn new_token_ends_the_old_one() {
    let app = test_app();
    let old = new_token(&app).await;
    let new = new_token(&app).await;
    assert_ne!(old, new);
    call(&app, Method::GET, "/scim/v2/Users", bearer(&old), None)
        .await
        .is(StatusCode::UNAUTHORIZED);
    call(&app, Method::GET, "/scim/v2/Users", bearer(&new), None)
        .await
        .is(StatusCode::OK);
}

// --- People --------------------------------------------------------------------------------------

#[tokio::test]
async fn create_read_and_filter() {
    let app = test_app();
    let idp = Idp::new(&app).await;
    let made = idp
        .send(Method::POST, "/Users", Some(person("Ann@acme.test")))
        .await
        .is(StatusCode::CREATED);
    assert_eq!(made.headers[header::CONTENT_TYPE], "application/scim+json");
    let user = made.json();
    let id = user["id"].as_str().unwrap();
    let address = format!("http://127.0.0.1:8787/scim/v2/Users/{id}");
    assert_eq!(made.headers[header::LOCATION], address.as_str());
    assert_eq!(user["schemas"], json!([USER]));
    assert_eq!(user["userName"], "Ann@acme.test");
    assert_eq!(user["externalId"], "ext-Ann@acme.test");
    assert_eq!(user["displayName"], "Some One");
    assert_eq!(user["emails"][0]["value"], "Ann@acme.test");
    assert_eq!(user["active"], true);
    assert_eq!(user["meta"]["resourceType"], "User");
    assert_eq!(user["meta"]["location"], address);
    assert_eq!(user["meta"]["created"], "2027-01-15T08:00:00Z");

    let read = idp.get(&format!("/Users/{id}")).await.is(StatusCode::OK);
    assert_eq!(read.json(), user);

    idp.add("bob@acme.test").await;
    for filter in [
        // userName is compared without case (RFC 7643, section 4.1.1), names and operators too.
        r#"userName eq "ann@ACME.test""#,
        r#"USERNAME EQ "ann@acme.test""#,
        r#"urn:ietf:params:scim:schemas:core:2.0:User:userName eq "ann@acme.test""#,
        r#"externalId eq "ext-Ann@acme.test""#,
    ] {
        let list = idp.find(filter).await.is(StatusCode::OK).json();
        assert_eq!(list["schemas"], json!([LIST]));
        assert_eq!(list["totalResults"], 1, "{filter}");
        assert_eq!(list["Resources"], json!([user]), "{filter}");
    }
    for filter in [
        r#"userName eq "nobody@acme.test""#,
        // externalId is compared with case.
        r#"externalId eq "ext-ann@acme.test""#,
        r#"userName eq "a\" or \"1""#,
    ] {
        let list = idp.find(filter).await.is(StatusCode::OK).json();
        assert_eq!(list["totalResults"], 0, "{filter}");
        assert_eq!(list["Resources"], json!([]), "{filter}");
    }
}

#[tokio::test]
async fn duplicate_user_is_409_uniqueness() {
    let app = test_app();
    let idp = Idp::new(&app).await;
    idp.add(ANN).await;
    let bob = idp.add("bob@acme.test").await;
    let conflict = |answer: Answer| {
        answer.scim_error(StatusCode::CONFLICT, Some("uniqueness"));
    };
    let ann = person("ANN@acme.test");
    conflict(idp.send(Method::POST, "/Users", Some(ann.clone())).await);
    let path = format!("/Users/{bob}");
    conflict(idp.send(Method::PUT, &path, Some(ann)).await);
    let rename = json!([{"op": "replace", "path": "userName", "value": ANN}]);
    conflict(idp.patch(&bob, rename).await);
    let same = json!([{"op": "replace", "path": "userName", "value": "BOB@acme.test"}]);
    idp.patch(&bob, same).await.is(StatusCode::OK);
}

#[tokio::test]
async fn unknown_user_is_404_scim_error() {
    let app = test_app();
    let idp = Idp::new(&app).await;
    for (method, body) in [
        (Method::GET, None),
        (Method::PUT, Some(person(ANN))),
        (Method::PATCH, Some(json!({"Operations": []}))),
        (Method::DELETE, None),
    ] {
        idp.send(method, "/Users/nobody", body)
            .await
            .scim_error(StatusCode::NOT_FOUND, None);
    }
}

#[tokio::test]
async fn unsupported_filter_is_400() {
    let app = test_app();
    let idp = Idp::new(&app).await;
    for filter in [
        r#"userName sw "ann""#,
        r#"displayName eq "Ann""#,
        r#"userName eq "a" or userName eq "b""#,
        "userName eq ann",
        "userName pr",
        "userName",
        "",
    ] {
        idp.find(filter)
            .await
            .scim_error(StatusCode::BAD_REQUEST, Some("invalidFilter"));
    }
}

#[tokio::test]
async fn paging_counts_from_1() {
    let app = test_app();
    let idp = Idp::new(&app).await;
    let mut all = Vec::new();
    for name in ["a", "b", "c", "d", "e"] {
        all.push(json!(idp.add(&format!("{name}@acme.test")).await));
    }
    let page = |query: &'static str| {
        let idp = &idp;
        async move {
            let list = idp
                .get(&format!("/Users{query}"))
                .await
                .is(StatusCode::OK)
                .json();
            assert_eq!(list["totalResults"], 5, "{query}");
            let ids: Vec<Value> = list["Resources"]
                .as_array()
                .unwrap()
                .iter()
                .map(|user| user["id"].clone())
                .collect();
            assert_eq!(list["itemsPerPage"], ids.len(), "{query}");
            (list["startIndex"].as_i64().unwrap(), ids)
        }
    };
    let (_, everyone) = page("").await;
    assert_eq!(everyone.len(), 5);
    assert!(all.iter().all(|id| everyone.contains(id)));
    let slice = |from: usize, to: usize| everyone[from..to].to_vec();
    assert_eq!(page("?startIndex=1&count=2").await, (1, slice(0, 2)));
    assert_eq!(page("?startIndex=3&count=2").await, (3, slice(2, 4)));
    assert_eq!(page("?startIndex=5&count=9").await, (5, slice(4, 5)));
    assert_eq!(page("?startIndex=9").await, (9, vec![]));
    // RFC 7644, table 6: less than 1 is 1, and a negative count is 0.
    assert_eq!(page("?startIndex=0&count=1").await, (1, slice(0, 1)));
    assert_eq!(page("?startIndex=-4&count=1").await, (1, slice(0, 1)));
    assert_eq!(page("?count=0").await, (1, vec![]));
    assert_eq!(page("?count=-1").await, (1, vec![]));
    idp.get("/Users?count=many")
        .await
        .scim_error(StatusCode::BAD_REQUEST, Some("invalidValue"));
}

#[tokio::test]
async fn bad_people_are_refused() {
    let app = test_app();
    let idp = Idp::new(&app).await;
    let id = idp.add(ANN).await;
    for (body, kind) in [
        (json!({"active": true}), "invalidValue"),
        (json!({"userName": " "}), "invalidValue"),
        (json!({"userName": 5}), "invalidValue"),
        (json!({"userName": "a\u{0}b"}), "invalidValue"),
        (json!({"userName": "a\tb"}), "invalidValue"),
        (json!({"userName": "x", "active": "maybe"}), "invalidValue"),
        (json!({"userName": "x", "active": 0}), "invalidValue"),
        (json!(["userName"]), "invalidSyntax"),
    ] {
        for (method, path) in [
            (Method::POST, "/Users".to_string()),
            (Method::PUT, format!("/Users/{id}")),
        ] {
            idp.send(method, &path, Some(body.clone()))
                .await
                .scim_error(StatusCode::BAD_REQUEST, Some(kind));
        }
    }
    let user = idp.get(&format!("/Users/{id}")).await.json();
    assert_eq!(user["userName"], ANN);
}

#[tokio::test]
async fn put_replaces_and_patch_changes() {
    let app = test_app();
    let idp = Idp::new(&app).await;
    let id = idp.add(ANN).await;
    let path = format!("/Users/{id}");
    let body = json!({
        "userName": "ann.b@acme.test",
        "name": {"givenName": "Ann", "familyName": "Bee"},
        // Not kept, and no reason to refuse.
        "title": "Boss",
        "urn:ietf:params:scim:schemas:extension:enterprise:2.0:User": {"department": "x"},
    });
    let user = idp
        .send(Method::PUT, &path, Some(body))
        .await
        .is(StatusCode::OK)
        .json();
    assert_eq!(user["id"], id.as_str());
    assert_eq!(user["userName"], "ann.b@acme.test");
    assert_eq!(user["displayName"], "Ann Bee");
    assert_eq!(user["active"], true);
    assert!(user.get("externalId").is_none(), "{user}");
    assert!(user.get("emails").is_none(), "{user}");

    // The forms of Entra and Okta, with and without a path.
    let user = idp
        .patch(
            &id,
            json!([
                {"op": "Add", "path": "externalId", "value": "e1"},
                {"op": "Replace", "path": "emails[type eq \"work\"].value", "value": "w@acme.test"},
                {"op": "Add", "path": "displayName", "value": [{"value": "Ann C"}]},
                {"op": "Replace", "path": "name.familyName", "value": "Cee"},
                {"op": "replace", "value": {"userName": "ann.c@acme.test", "title": "Chief"}},
            ]),
        )
        .await
        .is(StatusCode::OK)
        .json();
    assert_eq!(user["userName"], "ann.c@acme.test");
    assert_eq!(user["externalId"], "e1");
    assert_eq!(user["emails"][0]["value"], "w@acme.test");
    assert_eq!(user["displayName"], "Ann C");

    // Another kind of address isn't the one people sign in with.
    let home =
        json!([{"op": "replace", "path": "emails[type eq \"home\"].value", "value": "h@x.test"}]);
    let user = idp.patch(&id, home).await.is(StatusCode::OK).json();
    assert_eq!(user["emails"][0]["value"], "w@acme.test");

    let removed =
        json!([{"op": "remove", "path": "externalId"}, {"op": "Remove", "path": "emails"}]);
    let user = idp.patch(&id, removed).await.is(StatusCode::OK).json();
    assert!(user.get("externalId").is_none(), "{user}");
    assert!(user.get("emails").is_none(), "{user}");

    // One bad operation, and none of them counts.
    for (bad, kind) in [
        (json!({"op": "remove", "path": "userName"}), "invalidValue"),
        (json!({"op": "remove", "path": "active"}), "invalidValue"),
        (json!({"op": "remove"}), "noTarget"),
        (json!({"op": "move", "path": "active"}), "invalidSyntax"),
        (json!({"op": "replace", "value": "x"}), "invalidValue"),
    ] {
        let operations = json!([{"op": "replace", "path": "displayName", "value": "Zed"}, bad]);
        idp.patch(&id, operations)
            .await
            .scim_error(StatusCode::BAD_REQUEST, Some(kind));
    }
    assert_eq!(idp.get(&path).await.json(), user);
}

#[tokio::test]
async fn describes_what_it_supports() {
    let app = test_app();
    let idp = Idp::new(&app).await;
    let config = idp.get("/ServiceProviderConfig").await.is(StatusCode::OK);
    assert_eq!(
        config.headers[header::CONTENT_TYPE],
        "application/scim+json"
    );
    let config = config.json();
    for (feature, supported) in [
        ("patch", true),
        ("filter", true),
        ("bulk", false),
        ("changePassword", false),
        ("sort", false),
        ("etag", false),
    ] {
        assert_eq!(config[feature]["supported"], supported, "{feature}");
    }
    assert_eq!(
        config["authenticationSchemes"][0]["type"],
        "oauthbearertoken"
    );

    let types = idp.get("/ResourceTypes").await.is(StatusCode::OK).json();
    assert_eq!(types["totalResults"], 1, "groups aren't supported");
    assert_eq!(types["Resources"][0]["endpoint"], "/Users");
    let schemas = idp.get("/Schemas").await.is(StatusCode::OK).json();
    assert_eq!(schemas["totalResults"], 1);
    assert_eq!(schemas["Resources"][0]["id"], USER);
    let attributes = schemas["Resources"][0]["attributes"].as_array().unwrap();
    let names: Vec<_> = attributes
        .iter()
        .map(|one| one["name"].as_str().unwrap())
        .collect();
    for name in ["userName", "displayName", "emails", "active"] {
        assert!(names.contains(&name), "{name}");
    }
    assert!(!names.contains(&"groups"));
}

// --- Ending someone's access ---------------------------------------------------------------------

#[tokio::test]
async fn deactivated_user_loses_devices_and_sessions() {
    let app = test_app();
    let ann = account(&app, ANN, false).await;
    let bob = account(&app, "bob@acme.test", false).await;
    let idp = Idp::new(&app).await;
    let id = idp.add(ANN).await;
    idp.add("bob@acme.test").await;
    ann.assert_in(&app).await;

    // Things that would let her back in later.
    let enroll_token = add_enroll_token(&app, ann.user);
    app.store
        .exec(
            "INSERT INTO login_codes (code_hash, user_id, device_name, public_key, code_challenge, \
             redirect_uri, created_at, expires_at) VALUES ('c', $1, 'n', 'k', 'x', 'r', $2, $3)",
            &vals![ann.user, START, START + 60],
        )
        .unwrap();
    app.store
        .exec(
            "INSERT INTO device_codes (device_code_hash, user_code_hash, device_name, public_key, \
             status, user_id, interval_seconds, created_at, expires_at) \
             VALUES ('d', 'u', 'n', 'k', 'approved', $1, 5, $2, $3)",
            &vals![ann.user, START, START + 900],
        )
        .unwrap();
    app.store
        .exec(
            "INSERT INTO llm_runs (id, token_hash, device_id, repo, sha, check_name, trial, \
             created_at, expires_at) VALUES ('run', 'h', $1, 'r', 's', 'c', 1, $2, $3)",
            &vals![format!("dev_{ANN}"), START, START + 7200],
        )
        .unwrap();

    let answer = idp.set_active(&id, false).await.is(StatusCode::OK);
    assert_eq!(answer.json()["active"], false);
    ann.assert_out(&app).await;
    let login = bearer(&ann.laptop);
    call(
        &app,
        Method::POST,
        "/api/v1/attestations",
        login,
        Some(json!({})),
    )
    .await
    .is(StatusCode::UNAUTHORIZED);

    for table in ["login_codes", "device_codes"] {
        let rows = app
            .store
            .query(&format!("SELECT * FROM {table}"), &[])
            .unwrap();
        assert!(rows.is_empty(), "{table}");
    }
    enroll(&app, &enroll_token, &SecretKey::generate())
        .await
        .is(StatusCode::BAD_REQUEST);
    let run = app
        .store
        .query("SELECT expires_at FROM llm_runs", &[])
        .unwrap();
    assert!(run[0].int("expires_at").unwrap() <= START);

    bob.assert_in(&app).await;
}

#[tokio::test]
async fn active_as_text_is_understood() {
    let app = test_app();
    let idp = Idp::new(&app).await;
    for (n, value) in [json!("False"), json!("false"), json!(false)]
        .into_iter()
        .enumerate()
    {
        for with_path in [true, false] {
            let email = format!("p{n}{with_path}@acme.test");
            let id = idp.add(&email).await;
            let person = account(&app, &email, false).await;
            let operation = if with_path {
                json!([{"op": "Replace", "path": "active", "value": value}])
            } else {
                json!([{"op": "replace", "value": {"active": value}}])
            };
            let answer = idp.patch(&id, operation).await.is(StatusCode::OK);
            assert_eq!(answer.json()["active"], false);
            person.assert_out(&app).await;
        }
    }
    let id = idp.add(ANN).await;
    for (value, active) in [("False", false), ("True", true)] {
        let operation = json!([{"op": "Replace", "path": "active", "value": value}]);
        let answer = idp.patch(&id, operation).await.is(StatusCode::OK);
        assert_eq!(answer.json()["active"], active);
    }
    let unclear = json!([{"op": "Replace", "path": "active", "value": "no"}]);
    idp.patch(&id, unclear)
        .await
        .scim_error(StatusCode::BAD_REQUEST, Some("invalidValue"));
}

#[tokio::test]
async fn put_and_post_can_deactivate_too() {
    let app = test_app();
    let ann = account(&app, ANN, false).await;
    let bob = account(&app, "bob@acme.test", false).await;
    let idp = Idp::new(&app).await;
    let id = idp.add(ANN).await;
    let mut body = person(ANN);
    body["active"] = json!(false);
    let path = format!("/Users/{id}");
    idp.send(Method::PUT, &path, Some(body))
        .await
        .is(StatusCode::OK);
    ann.assert_out(&app).await;
    // Leaving `active` out doesn't bring anyone back.
    let answer = idp
        .send(Method::PUT, &path, Some(json!({"userName": ANN})))
        .await;
    assert_eq!(answer.is(StatusCode::OK).json()["active"], false);

    let mut body = person("bob@acme.test");
    body["active"] = json!(false);
    idp.send(Method::POST, "/Users", Some(body))
        .await
        .is(StatusCode::CREATED);
    bob.assert_out(&app).await;
}

#[tokio::test]
async fn delete_deactivates_and_returns_204() {
    let app = test_app();
    let ann = account(&app, ANN, false).await;
    let idp = Idp::new(&app).await;
    let id = idp.add(ANN).await;
    let gone = idp.delete(&id).await.is(StatusCode::NO_CONTENT);
    assert_eq!(gone.body, "");
    ann.assert_out(&app).await;
    let rows = app
        .store
        .query("SELECT active FROM scim_users", &[])
        .unwrap();
    assert_eq!(rows[0].int("active").unwrap(), 0, "the row stays");
    assert!(!may_sign_in(&app, "https://id.test", &format!("sub-{ANN}"), ANN).unwrap());

    // RFC 7644, section 3.6: a deleted person is gone for the client, and the name is free.
    idp.get(&format!("/Users/{id}"))
        .await
        .is(StatusCode::NOT_FOUND);
    idp.delete(&id).await.is(StatusCode::NOT_FOUND);
    idp.set_active(&id, true).await.is(StatusCode::NOT_FOUND);
    let found = idp.find(&format!("userName eq \"{ANN}\"")).await.json();
    assert_eq!(found["totalResults"], 0);
    assert_eq!(idp.get("/Users").await.json()["totalResults"], 0);
    let again = idp.add(ANN).await;
    assert_ne!(again, id);
    assert!(may_sign_in(&app, "https://id.test", &format!("sub-{ANN}"), ANN).unwrap());
    assert_eq!(ann.live_devices(&app), 0);
}

#[tokio::test]
async fn deactivated_user_is_still_listed() {
    let app = test_app();
    let idp = Idp::new(&app).await;
    let id = idp.add(ANN).await;
    idp.set_active(&id, false).await.is(StatusCode::OK);
    let read = idp.get(&format!("/Users/{id}")).await.is(StatusCode::OK);
    assert_eq!(read.json()["active"], false);
    let found = idp.find(&format!("userName eq \"{ANN}\"")).await.json();
    assert_eq!(found["Resources"][0]["active"], false);
    assert_eq!(idp.get("/Users").await.json()["totalResults"], 1);
}

#[tokio::test]
async fn reactivated_user_must_log_in_again() {
    let app = test_app();
    let ann = account(&app, ANN, false).await;
    let idp = Idp::new(&app).await;
    let id = idp.add(ANN).await;
    idp.set_active(&id, false).await.is(StatusCode::OK);
    idp.set_active(&id, true).await.is(StatusCode::OK);
    ann.assert_out(&app).await;
    assert!(may_sign_in(&app, "https://id.test", &format!("sub-{ANN}"), ANN).unwrap());
    // Nor can the host's old key be enrolled again.
    let token = add_enroll_token(&app, ann.user);
    enroll(&app, &token, &ann.host_key)
        .await
        .is(StatusCode::FORBIDDEN);
}

/// The provider may rename someone after they signed in here, and end their access later.
#[tokio::test]
async fn renamed_user_still_loses_access() {
    let app = test_app();
    let ann = account(&app, "Ann@Acme.test", false).await;
    let idp = Idp::new(&app).await;
    let id = idp.add(ANN).await;
    let new = json!({"userName": "smith@acme.test", "emails": [{"value": "smith@acme.test"}]});
    idp.send(Method::PUT, &format!("/Users/{id}"), Some(new))
        .await
        .is(StatusCode::OK);
    ann.assert_in(&app).await;
    idp.set_active(&id, false).await.is(StatusCode::OK);
    ann.assert_out(&app).await;
}

/// Someone found by the provider's own id, whose user name isn't an email address.
#[tokio::test]
async fn external_id_that_is_the_subject_matches() {
    let app = test_app();
    let ann = account(&app, ANN, false).await;
    let idp = Idp::new(&app).await;
    let body = json!({"userName": "ann", "externalId": format!("sub-{ANN}"), "active": true});
    let made = idp
        .send(Method::POST, "/Users", Some(body))
        .await
        .is(StatusCode::CREATED);
    let id = made.json()["id"].as_str().unwrap().to_string();
    assert!(
        may_sign_in(
            &app,
            "https://id.test",
            &format!("sub-{ANN}"),
            "new@acme.test"
        )
        .unwrap()
    );
    idp.set_active(&id, false).await.is(StatusCode::OK);
    ann.assert_out(&app).await;
}

/// The ids of two providers can be the same without being the same person.
#[tokio::test]
async fn external_id_of_another_provider_is_someone_else() {
    let app = test_app();
    let ann = account(&app, ANN, false).await;
    let idp = Idp::new(&app).await;
    idp.add(ANN).await;
    // The org uses another provider than the one Ann's account is from.
    let oidc = with_oidc(&app).await;
    let subject = format!("sub-{ANN}");
    let body = json!({"userName": "ben", "externalId": subject, "active": true});
    let made = idp
        .send(Method::POST, "/Users", Some(body))
        .await
        .is(StatusCode::CREATED);
    let ben = made.json()["id"].as_str().unwrap().to_string();
    let may = |issuer: &str| may_sign_in(&app, issuer, &subject, "new@acme.test").unwrap();
    assert!(may(&oidc.issuer()));
    assert!(!may("https://other.test"));
    idp.set_active(&ben, false).await.is(StatusCode::OK);
    assert!(!may(&oidc.issuer()));
    ann.assert_in(&app).await;
    assert!(may_sign_in(&app, "https://id.test", &subject, ANN).unwrap());
}

/// An old entry with the same address must not end the access of the person who has it now.
#[tokio::test]
async fn another_entry_with_the_address_does_not_end_access() {
    let app = test_app();
    let ann = account(&app, ANN, false).await;
    let idp = Idp::new(&app).await;
    idp.add(ANN).await;
    let old = json!({"userName": "ann.old", "emails": [{"value": ANN}], "active": false});
    idp.send(Method::POST, "/Users", Some(old))
        .await
        .is(StatusCode::CREATED);
    ann.assert_in(&app).await;
    assert!(may_sign_in(&app, "https://id.test", &format!("sub-{ANN}"), ANN).unwrap());
}

#[tokio::test]
async fn last_admin_cannot_be_deactivated() {
    let app = test_app();
    let ann = account(&app, ANN, true).await;
    let bob = account(&app, "bob@acme.test", true).await;
    let token = new_token(&app).await;
    app.store
        .exec(
            "UPDATE users SET admin = 0 WHERE id NOT IN ($1, $2)",
            &vals![ann.user, bob.user],
        )
        .unwrap();
    let idp = Idp { app: &app, token };
    let ann_id = idp.add(ANN).await;
    let bob_id = idp.add("bob@acme.test").await;

    // One of two may go, and is no admin any more.
    idp.set_active(&bob_id, false).await.is(StatusCode::OK);
    bob.assert_out(&app).await;
    assert!(!bob.is_admin(&app));

    let mut off = person(ANN);
    off["active"] = json!(false);
    for answer in [
        idp.set_active(&ann_id, false).await,
        idp.delete(&ann_id).await,
        idp.send(Method::PUT, &format!("/Users/{ann_id}"), Some(off))
            .await,
    ] {
        let detail = answer.scim_error(StatusCode::CONFLICT, None);
        assert!(detail.contains(ANN), "{detail}");
    }
    let user = idp.get(&format!("/Users/{ann_id}")).await.json();
    assert_eq!(user["active"], true);
    ann.assert_in(&app).await;
    assert!(ann.is_admin(&app));
}

#[tokio::test]
async fn scim_cannot_make_an_admin() {
    let app = test_app();
    let ann = account(&app, ANN, false).await;
    let idp = Idp::new(&app).await;
    let mut body = person(ANN);
    body["admin"] = json!(true);
    body["roles"] = json!([{"value": "admin", "primary": true}]);
    body["entitlements"] = json!([{"value": "admin"}]);
    let made = idp
        .send(Method::POST, "/Users", Some(body.clone()))
        .await
        .is(StatusCode::CREATED);
    let id = made.json()["id"].as_str().unwrap().to_string();
    idp.send(Method::PUT, &format!("/Users/{id}"), Some(body))
        .await
        .is(StatusCode::OK);
    let operations = json!([
        {"op": "add", "path": "roles", "value": [{"value": "admin"}]},
        {"op": "replace", "value": {"admin": true}},
    ]);
    idp.patch(&id, operations).await.is(StatusCode::OK);
    assert!(!ann.is_admin(&app));
    let admins = app
        .store
        .query("SELECT id FROM users WHERE admin = 1", &[])
        .unwrap();
    assert!(admins.is_empty());
}

// --- Signing in ----------------------------------------------------------------------------------

async fn with_oidc(app: &App) -> StubOidc {
    let oidc = StubOidc::start();
    let body = json!({
        "issuer": oidc.issuer(),
        "client_id": oidc.client_id(),
        "client_secret": oidc.client_secret(),
        "admin_email": ADMIN,
    });
    let login = bearer(&setup_token(app));
    call(app, Method::POST, "/api/v1/setup/oidc", login, Some(body))
        .await
        .is(StatusCode::NO_CONTENT);
    oidc
}

async fn get(app: &App, path: &str, with: &str) -> Answer {
    call(app, Method::GET, path, cookie(with), None).await
}

async fn sign_in(app: &App, oidc: &StubOidc, email: &str) -> Answer {
    oidc.sign_in_as(email);
    let started = get(app, "/auth/login", "").await.is(StatusCode::SEE_OTHER);
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .build()
        .into();
    let there = started.headers[header::LOCATION].to_str().unwrap();
    let response = agent.get(there).call().expect("the provider");
    let back = Url::parse(response.headers()["location"].to_str().unwrap()).unwrap();
    let path = format!("{}?{}", back.path(), back.query().unwrap());
    get(app, &path, &started.cookie("preci_sign_in").unwrap()).await
}

#[track_caller]
fn let_in(answer: &Answer) {
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    assert!(answer.cookie(SESSION_COOKIE).is_some());
}

#[track_caller]
fn kept_out(answer: &Answer) {
    assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
    assert_eq!(answer.json()["error"], "no_access");
    assert!(!answer.json()["next"].as_str().unwrap().is_empty());
    assert!(answer.cookie(SESSION_COOKIE).is_none());
}

fn count(app: &App, table: &str) -> usize {
    app.store
        .query(&format!("SELECT * FROM {table}"), &[])
        .unwrap()
        .len()
}

#[tokio::test]
async fn sign_in_refused_for_inactive_or_unknown_user() {
    let app = test_app();
    let oidc = with_oidc(&app).await;
    let idp = Idp::new(&app).await;
    let users = count(&app, "users");
    let sessions = count(&app, "web_sessions");
    let id = idp.add(ANN).await;
    kept_out(&sign_in(&app, &oidc, "eve@acme.test").await);
    assert_eq!(count(&app, "users"), users, "nothing is saved");

    let_in(&sign_in(&app, &oidc, "Ann@acme.test").await);
    idp.set_active(&id, false).await.is(StatusCode::OK);
    kept_out(&sign_in(&app, &oidc, "Ann@acme.test").await);
    assert_eq!(count(&app, "web_sessions"), sessions);
    idp.set_active(&id, true).await.is(StatusCode::OK);
    let_in(&sign_in(&app, &oidc, "Ann@acme.test").await);

    // Whoever is known to be inactive stays out under another address.
    idp.add("bob@acme.test").await;
    idp.set_active(&id, false).await.is(StatusCode::OK);
    let rows = app
        .store
        .query(
            "SELECT issuer, subject FROM users WHERE email = 'Ann@acme.test'",
            &[],
        )
        .unwrap();
    let (issuer, subject) = (
        rows[0].text("issuer").unwrap(),
        rows[0].text("subject").unwrap(),
    );
    assert!(!may_sign_in(&app, issuer, subject, "bob@acme.test").unwrap());
    assert!(may_sign_in(&app, issuer, "bobs-subject", "bob@acme.test").unwrap());
}

#[tokio::test]
async fn sign_in_unchanged_without_scim() {
    let app = test_app();
    let oidc = with_oidc(&app).await;
    let_in(&sign_in(&app, &oidc, ANN).await);
    assert!(may_sign_in(&app, "https://id.test", "s", "eve@acme.test").unwrap());

    // A token alone locks nobody out: SCIM is on once the provider has sent someone.
    let idp = Idp::new(&app).await;
    let_in(&sign_in(&app, &oidc, "eve@acme.test").await);
    idp.add(ANN).await;
    kept_out(&sign_in(&app, &oidc, "eve@acme.test").await);
    let_in(&sign_in(&app, &oidc, ANN).await);
}

/// Anyone could claim an address that the provider says it didn't check.
#[tokio::test]
async fn unverified_address_does_not_match_a_person() {
    let app = test_app();
    let oidc = with_oidc(&app).await;
    let idp = Idp::new(&app).await;
    idp.add(ANN).await;
    oidc.email_verified(false);
    kept_out(&sign_in(&app, &oidc, ANN).await);
    // Entra sends no such claim.
    oidc.no_email_verified();
    let_in(&sign_in(&app, &oidc, ANN).await);
}

/// The provider ends someone's access while their sign-in is on its way.
#[tokio::test(flavor = "multi_thread")]
async fn deactivation_during_a_sign_in_wins() {
    let app = test_app();
    let oidc = with_oidc(&app).await;
    let idp = Idp::new(&app).await;
    idp.add(ANN).await;
    let sessions = count(&app, "web_sessions");
    let store = app.store.clone();
    oidc.during_next_token(move || {
        store.exec("UPDATE scim_users SET active = 0", &[]).unwrap();
    });
    kept_out(&sign_in(&app, &oidc, ANN).await);
    assert_eq!(count(&app, "web_sessions"), sessions);
}

// --- Suspensions ---------------------------------------------------------------------------------

/// Being removed and added again, or getting a new account with the same address, ends nothing.
#[tokio::test]
async fn a_suspension_outlives_the_directory_entry() {
    let app = test_app();
    let ann = account(&app, ANN, false).await;
    let idp = Idp::new(&app).await;
    let id = idp.add(ANN).await;
    app.store
        .exec(
            "UPDATE devices SET suspended_at = $1, suspended_reason = 'x' WHERE public_key = $2",
            &vals![START, ann.host_key.public().to_string()],
        )
        .unwrap();
    idp.delete(&id).await.is(StatusCode::NO_CONTENT);
    idp.add(ANN).await;
    let anew = app
        .store
        .query(
            "INSERT INTO users (issuer, subject, email, created_at) \
             VALUES ('https://new.test', 'other', $1, $2) RETURNING id",
            &vals![ANN.to_uppercase(), START],
        )
        .unwrap()[0]
        .int("id")
        .unwrap();
    for user in [ann.user, anew] {
        let key = SecretKey::generate();
        let token = add_enroll_token(&app, user);
        let answer = enroll(&app, &token, &key).await.is(StatusCode::OK);
        assert!(answer.json()["suspended"].is_string(), "{}", answer.body);
    }
}

/// Their results stop counting, so what those turned green is judged again.
#[tokio::test]
async fn ending_access_judges_open_commits_again() {
    let app = test_app();
    account(&app, ANN, false).await;
    let idp = Idp::new(&app).await;
    let id = idp.add(ANN).await;
    let (repo, sha) = ("gitlab.com/acme/app", "1".repeat(40));
    for sql in [
        "INSERT INTO heads (repo, sha, pr, branch, author, first_seen_at) \
         VALUES ($1, $2, 1, 'b', 'ann', 1)"
            .to_string(),
        format!(
            "INSERT INTO attestations (repo, sha, device_id, nonce, bundle_version, compliance, \
             result, envelope, digest, received_at) \
             VALUES ($1, $2, 'dev_{ANN}', 'n', 1, 'x', 'x', 'x', '', 1)"
        ),
    ] {
        app.store.exec(&sql, &vals![repo, &sha]).unwrap();
    }
    let waiting = || {
        let sql = "SELECT job FROM jobs WHERE state = 'pending'";
        app.store.query(sql, &[]).unwrap().len()
    };
    assert_eq!(waiting(), 0);
    idp.set_active(&id, false).await.is(StatusCode::OK);
    assert_eq!(waiting(), 1);
}

// --- Enrolling a device while access ends --------------------------------------------------------

/// Codes that a deactivation didn't see, because they were being made or used at that moment. The
/// rows are put back here after it, which is what such a race leaves behind.
#[tokio::test]
async fn codes_from_before_a_deactivation_enroll_nothing() {
    // RFC 7636, appendix B.
    let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    let challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
    let app = test_app();
    let ann = account(&app, ANN, false).await;
    let idp = Idp::new(&app).await;
    let id = idp.add(ANN).await;

    for end in ["nothing", "deactivate", "remove", "reset"] {
        match end {
            "nothing" => {}
            "deactivate" => {
                idp.set_active(&id, false).await.is(StatusCode::OK);
            }
            "remove" => {
                idp.delete(&id).await.is(StatusCode::NO_CONTENT);
            }
            _ => {
                settings::reset_setup(app.store.as_ref()).unwrap();
            }
        }
        let before = ann.live_devices(&app);
        let key = || SecretKey::generate().public().to_string();
        app.store
            .exec(
                "INSERT INTO login_codes (code_hash, user_id, device_name, public_key, \
                 code_challenge, redirect_uri, created_at, expires_at) \
                 VALUES ($1, $2, 'n', $3, $4, 'r', $5, $6)",
                &vals![
                    hash_secret(end),
                    ann.user,
                    key(),
                    challenge,
                    START,
                    START + 60
                ],
            )
            .unwrap();
        app.store
            .exec(
                "INSERT INTO device_codes (device_code_hash, user_code_hash, device_name, \
                 public_key, status, user_id, interval_seconds, created_at, expires_at) \
                 VALUES ($1, $1, 'n', $2, 'approved', $3, 5, $4, $5)",
                &vals![hash_secret(end), key(), ann.user, START, START + 900],
            )
            .unwrap();
        let token = add_enroll_token(&app, ann.user);
        for (path, body) in [
            ("token", json!({"code": end, "code_verifier": verifier})),
            ("device/token", json!({"device_code": end})),
            (
                "enroll",
                json!({"token": token, "device_name": "b", "public_key": key()}),
            ),
        ] {
            let path = format!("/api/v1/login/{path}");
            let answer = call(&app, Method::POST, &path, cookie(""), Some(body)).await;
            if end == "nothing" {
                answer.is(StatusCode::OK);
            } else {
                assert_eq!(answer.status, StatusCode::FORBIDDEN, "{end} {path}");
                assert_eq!(answer.json()["error"], "no_access", "{end} {path}");
            }
        }
        let added = if end == "nothing" { 3 } else { 0 };
        assert_eq!(ann.live_devices(&app), before + added, "{end}");
    }
}

#[tokio::test]
async fn reset_setup_turns_scim_off_but_lets_nobody_back_in() {
    let app = test_app();
    let oidc = with_oidc(&app).await;
    let idp = Idp::new(&app).await;
    let inactive = idp.add(ANN).await;
    let removed = idp.add("bob@acme.test").await;
    idp.add("carol@acme.test").await;
    let_in(&sign_in(&app, &oidc, ANN).await);
    idp.set_active(&inactive, false).await.is(StatusCode::OK);
    idp.delete(&removed).await.is(StatusCode::NO_CONTENT);
    kept_out(&sign_in(&app, &oidc, "eve@acme.test").await);

    settings::reset_setup(app.store.as_ref()).unwrap();
    idp.get("/Users").await.is(StatusCode::UNAUTHORIZED);
    for email in [ANN, "bob@acme.test"] {
        kept_out(&sign_in(&app, &oidc, email).await);
        // Not under a new provider either, which gives them another subject.
        assert!(!may_sign_in(&app, "https://new.test", "new", email).unwrap());
    }
    // An address nobody checked can't let someone in, but it still keeps them out.
    oidc.email_verified(false);
    kept_out(&sign_in(&app, &oidc, ANN).await);
    oidc.email_verified(true);
    let_in(&sign_in(&app, &oidc, "eve@acme.test").await);
    let_in(&sign_in(&app, &oidc, "carol@acme.test").await);

    // A new token turns it on again, with the people it knew.
    let idp = Idp::new(&app).await;
    kept_out(&sign_in(&app, &oidc, "eve@acme.test").await);
    let_in(&sign_in(&app, &oidc, "carol@acme.test").await);
    idp.set_active(&inactive, true).await.is(StatusCode::OK);
    let_in(&sign_in(&app, &oidc, ANN).await);
}

// --- Postgres ------------------------------------------------------------------------------------

/// The Postgres client can't be used directly on a thread that runs async code.
struct InPlace(Arc<dyn Store>);

impl Store for InPlace {
    fn exec(&self, sql: &str, args: &[Val]) -> anyhow::Result<u64> {
        tokio::task::block_in_place(|| self.0.exec(sql, args))
    }

    fn query(&self, sql: &str, args: &[Val]) -> anyhow::Result<Vec<Row>> {
        tokio::task::block_in_place(|| self.0.query(sql, args))
    }

    fn tx(&self, f: &mut dyn FnMut(&dyn Store) -> anyhow::Result<()>) -> anyhow::Result<()> {
        tokio::task::block_in_place(|| self.0.tx(f))
    }
}

/// Every statement once, and enrollments that run at the same time as a deactivation, which only
/// Postgres does in parallel. Runs when `PRECI_TEST_POSTGRES_URL` is set, as in CI's Linux job.
#[test]
fn provisioning_works_on_postgres() {
    let Some(base) = std::env::var("PRECI_TEST_POSTGRES_URL")
        .ok()
        .filter(|url| !url.is_empty())
    else {
        eprintln!("PRECI_TEST_POSTGRES_URL is not set: skipped");
        return;
    };
    let admin = open_postgres(&DatabaseUrl::new(&base)).unwrap();
    let schema = format!("preci_scim_{}", std::process::id());
    admin.exec(&format!("CREATE SCHEMA {schema}"), &[]).unwrap();
    let joiner = if base.contains('?') { '&' } else { '?' };
    let url = format!("{base}{joiner}options=-c%20search_path%3D{schema}");
    let app = App::new(
        Arc::new(InPlace(open_postgres(&DatabaseUrl::new(&url)).unwrap())),
        Arc::new(ManualClock::new(START)),
        Urls::new("http://127.0.0.1:8787").unwrap(),
    )
    .unwrap();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let oidc = with_oidc(&app).await;
        let idp = Idp::new(&app).await;
        let id = idp.add(ANN).await;
        let_in(&sign_in(&app, &oidc, ANN).await);
        let found = idp.find(&format!("userName eq \"{ANN}\"")).await.json();
        assert_eq!(found["totalResults"], 1);
        assert_eq!(
            idp.get("/Users?startIndex=2&count=1").await.json()["totalResults"],
            1
        );
        idp.set_active(&id, false).await.is(StatusCode::OK);
        kept_out(&sign_in(&app, &oidc, ANN).await);
        idp.delete(&id).await.is(StatusCode::NO_CONTENT);

        let body = json!({"userName": "ben", "externalId": "sub-ben", "active": true});
        idp.send(Method::POST, "/Users", Some(body))
            .await
            .is(StatusCode::CREATED);
        let may = |issuer: &str| {
            let email = "new@acme.test";
            tokio::task::block_in_place(|| may_sign_in(&app, issuer, "sub-ben", email)).unwrap()
        };
        assert!(may(&oidc.issuer()));
        assert!(!may("https://other.test"));

        for round in 0..10 {
            let email = format!("r{round}@acme.test");
            let id = idp.add(&email).await;
            let person = account(&app, &email, false).await;
            let mut running = Vec::new();
            for _ in 0..6 {
                let (app, token) = (app.clone(), add_enroll_token(&app, person.user));
                running.push(tokio::spawn(async move {
                    enroll(&app, &token, &SecretKey::generate()).await.status
                }));
            }
            idp.set_active(&id, false).await.is(StatusCode::OK);
            for one in running {
                let status = one.await.unwrap();
                // Before it, refused by it, or its token was already gone.
                let fine = [
                    StatusCode::OK,
                    StatusCode::FORBIDDEN,
                    StatusCode::BAD_REQUEST,
                ];
                assert!(fine.contains(&status), "{status}");
            }
            person.assert_out(&app).await;
        }
    });
    drop(runtime);
    drop(app);
    admin
        .exec(&format!("DROP SCHEMA {schema} CASCADE"), &[])
        .unwrap();
}
