//! User provisioning by the org's identity provider (SCIM 2.0: RFC 7643 and RFC 7644).
//!
//! The provider adds people, and ends their access. It can't give rights: who is an admin is decided
//! at sign-in.
//!
//! SCIM is on once there is a token and the provider has sent someone. From then on only people it
//! lists as active may sign in or enroll a device. Whoever it made inactive or removed stays out,
//! also when SCIM is turned off.
//!
//! Every write, sign-in and enrollment first locks the token's row, see [`lock`]. So one that runs at
//! the same time as a deactivation is either undone by it or refused.

use std::collections::HashMap;
use std::fmt;

use anyhow::{Context, Result};
use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::QueryRejection;
use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::app::App;
use crate::auth::{hash_secret, new_secret};
use crate::evaluate;
use crate::http::{ApiError, blocking};
use crate::identity::issuer;
use crate::store::{Row, Store};
use crate::{settings, vals};

/// The key of the token's hash in the settings table.
const TOKEN: &str = "scim_token_hash";

const USER: &str = "urn:ietf:params:scim:schemas:core:2.0:User";
const CONTENT_TYPE: &str = "application/scim+json";
/// The most people one answer lists, also when the client doesn't say.
const PAGE: i64 = 200;

const COLUMNS: &str =
    "id, user_name, external_id, issuer, email, name, active, user_id, created_at, updated_at";
/// Leaves out removed people. Their `user_name_key` is [`removed_key`], which no name can be: it
/// starts with a tab. That frees the name, as RFC 7644 asks in section 3.6.
const LIVE: &str = "user_name_key NOT LIKE '\tremoved %'";

fn removed_key(id: &str) -> String {
    format!("\tremoved {id}")
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/scim/v2/ServiceProviderConfig", get(provider_config))
        .route("/scim/v2/ResourceTypes", get(resource_types))
        .route("/scim/v2/Schemas", get(schemas))
        .route("/scim/v2/Users", get(list).post(create))
        .route(
            "/scim/v2/Users/{id}",
            get(read).put(replace).patch(patch).delete(remove),
        )
}

// --- Who may sign in -----------------------------------------------------------------------------

/// Someone who signs in or enrolls a device.
pub(crate) struct Login<'a> {
    pub issuer: &'a str,
    pub subject: &'a str,
    pub email: &'a str,
    /// False when the provider says that it didn't check the address. Such an address can keep
    /// someone out, but not let them in.
    pub email_checked: bool,
}

enum Access {
    /// The entry of the active person this is.
    Listed(String),
    /// SCIM is off and never ended this person's access.
    NotAsked,
    Refused,
}

/// Whether this person may sign in: not when SCIM knows them as inactive, nor when it is on and
/// doesn't know them.
pub fn may_sign_in(app: &App, issuer: &str, subject: &str, email: &str) -> Result<bool> {
    let login = Login {
        issuer,
        subject,
        email,
        email_checked: true,
    };
    Ok(!matches!(
        access(app.store.as_ref(), &login)?,
        Access::Refused
    ))
}

/// Refuses a sign-in that SCIM doesn't allow. Call it in the transaction that saves the session, and
/// give the result to [`link`].
pub(crate) fn admit(tx: &dyn Store, login: &Login) -> Result<Option<String>> {
    lock(tx)?;
    match access(tx, login)? {
        Access::Listed(id) => Ok(Some(id)),
        Access::NotAsked => Ok(None),
        Access::Refused => Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "no_access",
            "Your organization's sign-in provider hasn't given you access to preci, or has ended it.",
            "Ask whoever manages accounts at your organization to give you access to preci, then sign in again.",
        )
        .into()),
    }
}

/// [`admit`] for someone who has signed in before and now enrolls a device.
pub(crate) fn admit_user(tx: &dyn Store, user: i64) -> Result<()> {
    let rows = tx.query(
        "SELECT issuer, subject, email FROM users WHERE id = $1",
        &vals![user],
    )?;
    let row = rows.first().context("the user is gone")?;
    let login = Login {
        issuer: row.text("issuer")?,
        subject: row.text("subject")?,
        email: row.text("email")?,
        email_checked: true,
    };
    admit(tx, &login).map(drop)
}

/// Remembers which account a listed person signed in with, so that they are still found after either
/// side renames them.
pub(crate) fn link(tx: &dyn Store, entry: &str, user: i64) -> Result<()> {
    tx.exec(
        "UPDATE scim_users SET user_id = $1 WHERE id = $2",
        &vals![user, entry],
    )?;
    Ok(())
}

/// Whether there is a token, so that the provider can use SCIM.
pub fn has_token(store: &dyn Store) -> Result<bool> {
    Ok(settings::get(store, TOKEN)?.is_some())
}

/// Turns SCIM off. The people it knows stay in the database, and the inactive ones stay out.
pub(crate) fn turn_off(tx: &dyn Store) -> Result<()> {
    settings::remove(tx, TOKEN)
}

/// Makes other SCIM writes, sign-ins and enrollments wait for this transaction. False when SCIM is
/// off. SQLite takes turns anyway; Postgres doesn't.
fn lock(tx: &dyn Store) -> Result<bool> {
    let locked = tx.exec(
        "UPDATE settings SET value = value WHERE key = $1",
        &vals![TOKEN],
    )?;
    Ok(locked > 0)
}

pub(crate) fn is_on(store: &dyn Store) -> Result<bool> {
    Ok(has_token(store)?
        && !store
            .query("SELECT id FROM scim_users LIMIT 1", &[])?
            .is_empty())
}

fn access(store: &dyn Store, login: &Login) -> Result<Access> {
    let users = store.query(
        "SELECT id FROM users WHERE issuer = $1 AND subject = $2",
        &vals![login.issuer, login.subject],
    )?;
    let user = users.first().map(|row| row.int("id")).transpose()?;
    // `LOWER` in SQLite knows only ASCII, so the address as it is written counts too.
    let rows = store.query(
        &format!(
            "SELECT {COLUMNS}, CASE WHEN {LIVE} THEN 1 ELSE 0 END AS live FROM scim_users \
             WHERE user_id = $1 OR (external_id = $2 AND (issuer IS NULL OR issuer = $5)) \
             OR user_name_key = $3 \
             OR LOWER(user_name) = $3 OR LOWER(email) = $3 OR user_name = $4 OR email = $4"
        ),
        &vals![
            user.unwrap_or(-1),
            login.subject,
            login.email.to_lowercase(),
            login.email,
            login.issuer
        ],
    )?;
    let mut live = Vec::new();
    let mut ended = false;
    for row in &rows {
        let entry = Entry::from_row(row)?;
        ended |= !entry.person.active;
        if row.int("live")? == 1 {
            live.push(entry);
        }
    }
    // The surest match decides alone. Several entries can have one address; an active one wins.
    live.sort_by_key(|entry| !entry.person.active);
    let found = live
        .iter()
        .find(|entry| user.is_some() && entry.user_id == user)
        .or_else(|| {
            live.iter()
                .find(|entry| entry.has_subject(login.issuer, login.subject))
        })
        .or_else(|| live.first().filter(|_| login.email_checked));
    match found {
        Some(entry) if entry.person.active => Ok(Access::Listed(entry.id.clone())),
        Some(_) => Ok(Access::Refused),
        None if ended || is_on(store)? => Ok(Access::Refused),
        None => Ok(Access::NotAsked),
    }
}

// --- The token -----------------------------------------------------------------------------------

/// Makes the token for the identity provider. The one before stops working.
pub fn new_token(store: &dyn Store) -> Result<String> {
    let token = new_secret()?;
    settings::set(store, TOKEN, &hash_secret(&token))?;
    Ok(token)
}

/// The identity provider, with the token from [`new_token`].
struct ScimCaller;

impl FromRequestParts<App> for ScimCaller {
    type Rejection = ScimError;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, ScimError> {
        let token = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, token)| hash_secret(token.trim()));
        let Some(hash) = token else {
            return Err(wrong_token());
        };
        let known = work(app, |app| settings::get(app.store.as_ref(), TOKEN)).await?;
        if known.is_some_and(|known| known == hash) {
            return Ok(Self);
        }
        Err(wrong_token())
    }
}

fn wrong_token() -> ScimError {
    ScimError {
        status: StatusCode::UNAUTHORIZED,
        kind: None,
        detail: "The SCIM token is missing, wrong, or was replaced. Ask a preci admin for a new one and save it in the identity provider.".into(),
    }
}

// --- Answers -------------------------------------------------------------------------------------

/// An error in the form of RFC 7644, section 3.12. `kind` is its `scimType`.
#[derive(Debug)]
struct ScimError {
    status: StatusCode,
    kind: Option<&'static str>,
    detail: String,
}

impl ScimError {
    fn bad(kind: &'static str, detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            kind: Some(kind),
            detail: detail.into(),
        }
    }
}

impl fmt::Display for ScimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for ScimError {}

impl From<ApiError> for ScimError {
    fn from(error: ApiError) -> Self {
        Self {
            status: error.status,
            kind: None,
            detail: format!("{} {}", error.message, error.next),
        }
    }
}

impl IntoResponse for ScimError {
    fn into_response(self) -> Response {
        let mut body = json!({
            "schemas": ["urn:ietf:params:scim:api:messages:2.0:Error"],
            "status": self.status.as_str(),
            "detail": self.detail,
        });
        if let Some(kind) = self.kind {
            body["scimType"] = kind.into();
        }
        let mut response = scim_json(self.status, &body);
        if self.status == StatusCode::UNAUTHORIZED {
            let scheme = header::HeaderValue::from_static("Bearer");
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, scheme);
        }
        response
    }
}

fn scim_json(status: StatusCode, body: &Value) -> Response {
    let kind = [(header::CONTENT_TYPE, CONTENT_TYPE)];
    (status, kind, body.to_string()).into_response()
}

fn list_of(total: i64, start: i64, resources: &[Value]) -> Response {
    let body = json!({
        "schemas": ["urn:ietf:params:scim:api:messages:2.0:ListResponse"],
        "totalResults": total,
        "startIndex": start,
        "itemsPerPage": resources.len(),
        "Resources": resources,
    });
    scim_json(StatusCode::OK, &body)
}

/// [`blocking`], for work whose errors can be a [`ScimError`].
async fn work<T: Send + 'static>(
    app: &App,
    f: impl FnOnce(&App) -> Result<T> + Send + 'static,
) -> Result<T, ScimError> {
    blocking(app, move |app| match f(app) {
        Ok(value) => Ok(Ok(value)),
        Err(error) => error.downcast::<ScimError>().map(Err),
    })
    .await?
}

// --- What the server supports --------------------------------------------------------------------

/// `GET /scim/v2/ServiceProviderConfig`
async fn provider_config(State(app): State<App>, _: ScimCaller) -> Response {
    let no = json!({"supported": false});
    scim_json(
        StatusCode::OK,
        &json!({
            "schemas": ["urn:ietf:params:scim:schemas:core:2.0:ServiceProviderConfig"],
            "patch": {"supported": true},
            "bulk": {"supported": false, "maxOperations": 0, "maxPayloadSize": 0},
            "filter": {"supported": true, "maxResults": PAGE},
            "changePassword": no,
            "sort": no,
            "etag": no,
            "authenticationSchemes": [{
                "type": "oauthbearertoken",
                "name": "Bearer token",
                "description": "The token that a preci admin created for SCIM.",
                "primary": true,
            }],
            "meta": {
                "resourceType": "ServiceProviderConfig",
                "location": format!("{}/scim/v2/ServiceProviderConfig", app.urls.public),
            },
        }),
    )
}

/// `GET /scim/v2/ResourceTypes`: users only, no groups.
async fn resource_types(State(app): State<App>, _: ScimCaller) -> Response {
    let user = json!({
        "schemas": ["urn:ietf:params:scim:schemas:core:2.0:ResourceType"],
        "id": "User",
        "name": "User",
        "endpoint": "/Users",
        "description": "Someone who may use preci",
        "schema": USER,
        "meta": {
            "resourceType": "ResourceType",
            "location": format!("{}/scim/v2/ResourceTypes/User", app.urls.public),
        },
    });
    list_of(1, 1, &[user])
}

/// `GET /scim/v2/Schemas`: the attributes that preci keeps.
async fn schemas(State(app): State<App>, _: ScimCaller) -> Response {
    let attribute = |name: &str, kind: &str, more: Value| {
        let mut attribute = json!({
            "name": name,
            "type": kind,
            "multiValued": false,
            "required": false,
            "mutability": "readWrite",
            "returned": "default",
        });
        if kind == "string" {
            attribute["caseExact"] = false.into();
            attribute["uniqueness"] = "none".into();
        }
        for (key, value) in more.as_object().into_iter().flatten() {
            attribute[key.as_str()] = value.clone();
        }
        attribute
    };
    let user = json!({
        "schemas": ["urn:ietf:params:scim:schemas:core:2.0:Schema"],
        "id": USER,
        "name": "User",
        "description": "Someone who may use preci",
        "attributes": [
            attribute("userName", "string", json!({
                "required": true, "uniqueness": "server",
                "description": "Best the address this person signs in with",
            })),
            attribute("displayName", "string", json!({"description": "The full name"})),
            attribute("emails", "complex", json!({
                "multiValued": true,
                "description": "Only the primary address is kept, or the first work address",
                "subAttributes": [
                    attribute("value", "string", json!({"description": "The address"})),
                    attribute("type", "string", json!({
                        "description": "Always work", "canonicalValues": ["work"],
                    })),
                    attribute("primary", "boolean", json!({"description": "Always true"})),
                ],
            })),
            attribute("active", "boolean", json!({
                "description": "False ends this person's sessions, devices and build hosts at once",
            })),
        ],
        "meta": {
            "resourceType": "Schema",
            "location": format!("{}/scim/v2/Schemas/{USER}", app.urls.public),
        },
    });
    list_of(1, 1, &[user])
}

// --- People --------------------------------------------------------------------------------------

/// What the provider says about someone.
#[derive(Debug, Clone, Default)]
struct Person {
    user_name: String,
    external_id: Option<String>,
    email: Option<String>,
    name: Option<String>,
    active: bool,
}

/// A row of `scim_users`.
#[derive(Debug, Clone)]
struct Entry {
    id: String,
    person: Person,
    /// Whose id `external_id` is.
    issuer: Option<String>,
    user_id: Option<i64>,
    created_at: i64,
    updated_at: i64,
}

impl Entry {
    fn from_row(row: &Row) -> Result<Self> {
        let text = |column| Ok::<_, anyhow::Error>(row.opt_text(column)?.map(str::to_string));
        Ok(Self {
            id: row.text("id")?.to_string(),
            person: Person {
                user_name: row.text("user_name")?.to_string(),
                external_id: text("external_id")?,
                email: text("email")?,
                name: text("name")?,
                active: row.int("active")? != 0,
            },
            issuer: text("issuer")?,
            user_id: row.opt_int("user_id")?,
            created_at: row.int("created_at")?,
            updated_at: row.int("updated_at")?,
        })
    }

    /// Whether the directory names this account. The same subject at another issuer is someone else.
    fn has_subject(&self, issuer: &str, subject: &str) -> bool {
        self.person.external_id.as_deref() == Some(subject)
            && self.issuer.as_deref().is_none_or(|known| known == issuer)
    }

    fn address(&self, app: &App) -> String {
        format!("{}/scim/v2/Users/{}", app.urls.public, self.id)
    }

    fn json(&self, app: &App) -> Result<Value> {
        let time = |seconds| -> Result<String> {
            Ok(OffsetDateTime::from_unix_timestamp(seconds)?.format(&Rfc3339)?)
        };
        let mut user = json!({
            "schemas": [USER],
            "id": self.id,
            "userName": self.person.user_name,
            "active": self.person.active,
            "meta": {
                "resourceType": "User",
                "created": time(self.created_at)?,
                "lastModified": time(self.updated_at)?,
                "location": self.address(app),
            },
        });
        if let Some(id) = &self.person.external_id {
            user["externalId"] = id.as_str().into();
        }
        if let Some(name) = &self.person.name {
            user["displayName"] = name.as_str().into();
        }
        if let Some(email) = &self.person.email {
            user["emails"] = json!([{"value": email, "type": "work", "primary": true}]);
        }
        Ok(user)
    }
}

fn no_such_user() -> anyhow::Error {
    ScimError {
        status: StatusCode::NOT_FOUND,
        kind: None,
        detail: "There is no user with this id.".into(),
    }
    .into()
}

fn load(store: &dyn Store, id: &str) -> Result<Entry> {
    let rows = store.query(
        &format!("SELECT {COLUMNS} FROM scim_users WHERE id = $1 AND {LIVE}"),
        &vals![id],
    )?;
    rows.first()
        .map(Entry::from_row)
        .transpose()?
        .ok_or_else(no_such_user)
}

/// `GET /scim/v2/Users`
async fn list(
    State(app): State<App>,
    _: ScimCaller,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> Result<Response, ScimError> {
    let Query(query) =
        query.map_err(|_| ScimError::bad("invalidValue", "The query can't be read."))?;
    let number = |name: &str| {
        let value = query.get(name).map(|value| value.trim().parse::<i64>());
        value.transpose().map_err(|_| {
            ScimError::bad("invalidValue", format!("`{name}` must be a whole number."))
        })
    };
    // RFC 7644, table 6.
    let start = number("startIndex")?.unwrap_or(1).max(1);
    let count = number("count")?.unwrap_or(PAGE).clamp(0, PAGE);
    let (condition, value) = match query.get("filter") {
        Some(filter) => {
            let (column, value) = parse_filter(filter)?;
            (format!("{LIVE} AND {column} = $1"), vec![value])
        }
        None => (LIVE.to_string(), Vec::new()),
    };
    work(&app, move |app| {
        let mut args: Vec<_> = value.into_iter().map(Into::into).collect();
        let total = app.store.query(
            &format!("SELECT COUNT(*) AS n FROM scim_users WHERE {condition}"),
            &args,
        )?;
        let total = total.first().context("no count")?.int("n")?;
        let next = args.len() + 1;
        args.extend(vals![count, start - 1]);
        let rows = app.store.query(
            &format!(
                "SELECT {COLUMNS} FROM scim_users WHERE {condition} \
                 ORDER BY created_at, id LIMIT ${next} OFFSET ${}",
                next + 1
            ),
            &args,
        )?;
        let people = rows
            .iter()
            .map(|row| Entry::from_row(row)?.json(app))
            .collect::<Result<Vec<_>>>()?;
        Ok(list_of(total, start, &people))
    })
    .await
}

/// The column and value of `userName eq "…"` or `externalId eq "…"`.
fn parse_filter(filter: &str) -> Result<(&'static str, String), ScimError> {
    let refused = || {
        ScimError::bad(
            "invalidFilter",
            "This server supports only the filters `userName eq \"…\"` and `externalId eq \"…\"`.",
        )
    };
    let mut parts = filter.trim().splitn(3, ' ');
    let (Some(name), Some(operator), Some(value)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(refused());
    };
    // RFC 7644, section 3.4.2.2: the value is a JSON value.
    let value: String = serde_json::from_str(value).map_err(|_| refused())?;
    if !operator.eq_ignore_ascii_case("eq") {
        return Err(refused());
    }
    match attribute(name).as_str() {
        "username" => Ok(("user_name_key", value.to_lowercase())),
        "externalid" => Ok(("external_id", value)),
        _ => Err(refused()),
    }
}

/// `POST /scim/v2/Users`
async fn create(State(app): State<App>, _: ScimCaller, body: Bytes) -> Result<Response, ScimError> {
    let body = read_object(&body)?;
    let mut person = Person {
        active: true,
        ..Person::default()
    };
    person.set_all(&body)?;
    person.check()?;
    work(&app, move |app| {
        let now = app.clock.now();
        let entry = Entry {
            id: new_secret()?[..32].to_string(),
            person,
            issuer: None,
            user_id: None,
            created_at: now,
            updated_at: now,
        };
        let entry = write(app, |_| Ok((None, entry.clone())))?;
        let mut response = scim_json(StatusCode::CREATED, &entry.json(app)?);
        let address = header::HeaderValue::from_str(&entry.address(app))?;
        response.headers_mut().insert(header::LOCATION, address);
        Ok(response)
    })
    .await
}

/// `GET /scim/v2/Users/{id}`
async fn read(
    State(app): State<App>,
    _: ScimCaller,
    Path(id): Path<String>,
) -> Result<Response, ScimError> {
    work(&app, move |app| {
        let entry = load(app.store.as_ref(), &id)?;
        Ok(scim_json(StatusCode::OK, &entry.json(app)?))
    })
    .await
}

/// `PUT /scim/v2/Users/{id}`. What the body leaves out is removed, except `active`: leaving that out
/// must not bring someone back.
async fn replace(
    State(app): State<App>,
    _: ScimCaller,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Response, ScimError> {
    let body = read_object(&body)?;
    change(&app, id, move |person| {
        *person = Person {
            active: person.active,
            ..Person::default()
        };
        person.set_all(&body)
    })
    .await
}

/// `PATCH /scim/v2/Users/{id}`: all of its operations, or none.
async fn patch(
    State(app): State<App>,
    _: ScimCaller,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Response, ScimError> {
    let body = read_object(&body)?;
    change(&app, id, move |person| {
        let operations = field(&body, "Operations").and_then(Value::as_array);
        let operations = operations
            .ok_or_else(|| ScimError::bad("invalidSyntax", "`Operations` must be a list."))?;
        operations
            .iter()
            .try_for_each(|operation| person.operate(operation))
    })
    .await
}

async fn change(
    app: &App,
    id: String,
    edit: impl Fn(&mut Person) -> Result<(), ScimError> + Send + 'static,
) -> Result<Response, ScimError> {
    work(app, move |app| {
        let entry = write(app, |tx| {
            let before = load(tx, &id)?;
            let mut after = before.clone();
            edit(&mut after.person)?;
            after.person.check()?;
            after.updated_at = app.clock.now();
            Ok((Some(before), after))
        })?;
        Ok(scim_json(StatusCode::OK, &entry.json(app)?))
    })
    .await
}

/// `DELETE /scim/v2/Users/{id}`: ends the person's access and frees their user name. The row stays,
/// so that they stay out if SCIM is turned off later.
async fn remove(
    State(app): State<App>,
    _: ScimCaller,
    Path(id): Path<String>,
) -> Result<StatusCode, ScimError> {
    work(&app, move |app| {
        let mut ended = Vec::new();
        app.store.tx(&mut |tx| {
            hold(tx)?;
            let entry = load(tx, &id)?;
            ended = accounts_of(tx, &[&entry])?;
            end_access(app, tx, &ended)?;
            tx.exec(
                "UPDATE scim_users SET active = 0, user_name_key = $1, updated_at = $2 WHERE id = $3",
                &vals![removed_key(&id), app.clock.now(), &id],
            )?;
            Ok(())
        })?;
        forget_logins(app, &ended)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// [`lock`] for a write of the provider. The token may have gone since the request was let in.
fn hold(tx: &dyn Store) -> Result<()> {
    if !lock(tx)? {
        return Err(wrong_token().into());
    }
    Ok(())
}

/// Saves what `edit` makes of an entry, given as before (none for a new one) and after, and ends the
/// person's access when they are inactive.
fn write(app: &App, edit: impl Fn(&dyn Store) -> Result<(Option<Entry>, Entry)>) -> Result<Entry> {
    let mut saved = None;
    let mut ended = Vec::new();
    app.store.tx(&mut |tx| {
        hold(tx)?;
        let (before, mut after) = edit(tx)?;
        let key = after.person.user_name.to_lowercase();
        let taken = tx.query(
            "SELECT id FROM scim_users WHERE user_name_key = $1 AND id <> $2",
            &vals![&key, &after.id],
        )?;
        if !taken.is_empty() {
            return Err(ScimError {
                status: StatusCode::CONFLICT,
                kind: Some("uniqueness"),
                detail: "Another user has this userName.".into(),
            }
            .into());
        }
        let known = before.as_ref().and_then(|b| b.person.external_id.as_ref());
        if known != after.person.external_id.as_ref() {
            after.issuer = issuer(tx)?;
        }
        let accounts = accounts_of(tx, &[before.as_ref().unwrap_or(&after), &after])?;
        if after.user_id.is_none() {
            // The one they used last.
            let last = accounts.iter().max_by_key(|account| account.last_login_at);
            after.user_id = last.map(|account| account.id);
        }
        let person = &after.person;
        tx.exec(
            "INSERT INTO scim_users (id, user_name, user_name_key, external_id, email, name, \
             active, user_id, created_at, updated_at, issuer) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) ON CONFLICT (id) DO UPDATE SET \
             user_name = excluded.user_name, user_name_key = excluded.user_name_key, \
             external_id = excluded.external_id, email = excluded.email, name = excluded.name, \
             active = excluded.active, user_id = excluded.user_id, \
             updated_at = excluded.updated_at, issuer = excluded.issuer",
            &vals![
                &after.id,
                &person.user_name,
                &key,
                person.external_id.as_deref(),
                person.email.as_deref(),
                person.name.as_deref(),
                person.active,
                after.user_id,
                after.created_at,
                after.updated_at,
                after.issuer.as_deref()
            ],
        )?;
        if !person.active {
            end_access(app, tx, &accounts)?;
            ended = accounts;
        }
        saved = Some(after);
        Ok(())
    })?;
    forget_logins(app, &ended)?;
    saved.context("the transaction didn't run")
}

// --- Ending access -------------------------------------------------------------------------------

/// A row of `users`.
#[derive(Debug)]
struct Account {
    id: i64,
    email: String,
    admin: bool,
    last_login_at: Option<i64>,
}

/// The accounts of one person, given their entry at different times. There can be several, for
/// example from before the org changed its sign-in provider. One that belongs to another entry isn't
/// theirs, even with the same address.
fn accounts_of(tx: &dyn Store, entries: &[&Entry]) -> Result<Vec<Account>> {
    let rows = tx.query(
        &format!(
            "SELECT id, issuer, subject, email, admin, last_login_at FROM users WHERE id NOT IN \
             (SELECT user_id FROM scim_users WHERE user_id IS NOT NULL AND id <> $1 AND {LIVE})"
        ),
        &vals![entries.first().map(|entry| entry.id.as_str())],
    )?;
    let mut accounts = Vec::new();
    for row in &rows {
        let (id, subject, email) = (row.int("id")?, row.text("subject")?, row.text("email")?);
        let issuer = row.text("issuer")?;
        let address = email.to_lowercase();
        let theirs = entries.iter().any(|entry| {
            let person = &entry.person;
            entry.user_id == Some(id)
                || entry.has_subject(issuer, subject)
                || person.user_name.to_lowercase() == address
                || person.email.as_ref().map(|email| email.to_lowercase()) == Some(address.clone())
        });
        if theirs {
            accounts.push(Account {
                id,
                email: email.to_string(),
                admin: row.int("admin")? != 0,
                last_login_at: row.opt_int("last_login_at")?,
            });
        }
    }
    Ok(accounts)
}

/// Ends sessions and admin rights, and revokes every device, which includes the build hosts that
/// someone enrolled. Refuses to do it to the last admin.
fn end_access(app: &App, tx: &dyn Store, accounts: &[Account]) -> Result<()> {
    let going: Vec<_> = accounts.iter().filter(|account| account.admin).collect();
    if !going.is_empty() {
        let admins = tx.query("SELECT id FROM users WHERE admin = 1", &[])?;
        if admins.len() <= going.len() {
            let names: Vec<_> = going.iter().map(|admin| admin.email.as_str()).collect();
            return Err(ScimError {
                status: StatusCode::CONFLICT,
                kind: None,
                detail: format!(
                    "{} is the only admin of this preci server, so nothing was changed. In preci, save the sign-in provider with another admin's address and let that person sign in, then try again.",
                    names.join(", ")
                ),
            }
            .into());
        }
    }
    let now = app.clock.now();
    for account in accounts {
        // What their results turned green must not stay so, as when an admin revokes a device.
        let devices = tx.query(
            "SELECT id FROM devices WHERE user_id = $1 LIMIT 1",
            &vals![account.id],
        )?;
        if let Some(device) = devices.first() {
            evaluate::queue_heads_of(app, tx, device.text("id")?, now)?;
        }
        for statement in [
            "DELETE FROM web_sessions WHERE user_id = $1",
            "UPDATE users SET admin = 0 WHERE id = $1",
        ] {
            tx.exec(statement, &vals![account.id])?;
        }
        tx.exec(
            "UPDATE devices SET revoked_at = $1 WHERE user_id = $2 AND revoked_at IS NULL",
            &vals![now, account.id],
        )?;
        tx.exec(
            "DELETE FROM tokens WHERE device_id IN (SELECT id FROM devices WHERE user_id = $1)",
            &vals![account.id],
        )?;
        tx.exec(
            "UPDATE llm_runs SET expires_at = $1 WHERE expires_at > $1 \
             AND device_id IN (SELECT id FROM devices WHERE user_id = $2)",
            &vals![now, account.id],
        )?;
    }
    if !accounts.is_empty() {
        tracing::info!("SCIM ended the access of {} account(s)", accounts.len());
    }
    Ok(())
}

/// Removes unused login codes and enrollment tokens, or they would work again if the person comes
/// back soon. Until then [`admit_user`] refuses them.
///
/// Not in the transaction: an enrollment holds such a row while it waits for [`lock`], and the two
/// would block each other. If this fails, so does the request, and the provider sends it again.
fn forget_logins(app: &App, accounts: &[Account]) -> Result<()> {
    for account in accounts {
        for statement in [
            "DELETE FROM enroll_tokens WHERE created_by = $1 AND used_at IS NULL",
            "DELETE FROM login_codes WHERE user_id = $1 AND used_at IS NULL",
            "DELETE FROM device_codes WHERE user_id = $1 AND status = 'approved' AND used_at IS NULL",
        ] {
            app.store.exec(statement, &vals![account.id])?;
        }
    }
    Ok(())
}

// --- Reading a person ----------------------------------------------------------------------------

/// A JSON object. The content type doesn't matter, as clients differ.
fn read_object(body: &[u8]) -> Result<Map<String, Value>, ScimError> {
    serde_json::from_slice(body)
        .map_err(|_| ScimError::bad("invalidSyntax", "The body must be a JSON object."))
}

/// Attribute names have no case (RFC 7643, section 2.1).
fn field<'a>(object: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    object
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

/// An attribute name or path in lower case, without the user schema in front of it.
fn attribute(path: &str) -> String {
    let path = path.trim().to_ascii_lowercase();
    let schema = format!("{}:", USER.to_ascii_lowercase());
    path.strip_prefix(&schema)
        .map(str::to_string)
        .unwrap_or(path)
}

/// One text. Entra sends some as `[{"value": "…"}]`. An empty one is none.
fn text(name: &str, value: &Value) -> Result<Option<String>, ScimError> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text.clone()).filter(|text| !text.is_empty())),
        Value::Array(values) if values.len() == 1 => text(name, &values[0]),
        Value::Object(object) if field(object, "value").is_some_and(|value| !value.is_object()) => {
            text(name, field(object, "value").unwrap_or(&Value::Null))
        }
        _ => Err(ScimError::bad(
            "invalidValue",
            format!("`{name}` must be a text."),
        )),
    }
}

/// Entra may send the text "False". Anything unclear is an error, so that nobody keeps access
/// because we misread it.
fn truth(value: &Value) -> Result<bool, ScimError> {
    match value {
        Value::Bool(value) => return Ok(*value),
        Value::String(text) if text.eq_ignore_ascii_case("true") => return Ok(true),
        Value::String(text) if text.eq_ignore_ascii_case("false") => return Ok(false),
        _ => {}
    }
    Err(ScimError::bad(
        "invalidValue",
        "`active` must be true or false.",
    ))
}

/// The address to keep of a list: the primary one, else the work one, else the first.
fn main_address(value: &Value) -> Result<Option<String>, ScimError> {
    let Value::Array(all) = value else {
        return text("emails", value);
    };
    let has = |one: &Value, name: &str, wanted: &str| {
        let found = one.as_object().and_then(|one| field(one, name));
        found.is_some_and(|found| match found {
            Value::String(found) => found.eq_ignore_ascii_case(wanted),
            Value::Bool(found) => *found && wanted == "true",
            _ => false,
        })
    };
    let main = all
        .iter()
        .find(|one| has(one, "primary", "true"))
        .or_else(|| all.iter().find(|one| has(one, "type", "work")))
        .or(all.first());
    main.map_or(Ok(None), |one| text("emails", one))
}

impl Person {
    /// Attributes that preci doesn't keep are ignored, `roles` among them.
    fn set(&mut self, path: &str, value: &Value) -> Result<(), ScimError> {
        match attribute(path).as_str() {
            "username" => self.user_name = text("userName", value)?.unwrap_or_default(),
            "externalid" => self.external_id = text("externalId", value)?,
            "displayname" | "name.formatted" => self.name = text("displayName", value)?,
            "name" => {
                if let Value::Object(name) = value {
                    self.name = full_name(name)?;
                }
            }
            "active" => self.active = truth(value)?,
            "emails" => self.email = main_address(value)?,
            path if is_main_address(path) => self.email = text("emails", value)?,
            _ => {}
        }
        Ok(())
    }

    fn set_all(&mut self, object: &Map<String, Value>) -> Result<(), ScimError> {
        // `displayName` last, because it wins over `name`.
        let (last, first): (Vec<_>, Vec<_>) = object
            .iter()
            .partition(|(path, _)| attribute(path) == "displayname");
        for (path, value) in first.into_iter().chain(last) {
            // Null means the same as leaving it out (RFC 7643, section 2.5).
            if !(value.is_null() && attribute(path) == "active") {
                self.set(path, value)?;
            }
        }
        Ok(())
    }

    /// One operation of a PATCH (RFC 7644, section 3.5.2).
    fn operate(&mut self, operation: &Value) -> Result<(), ScimError> {
        let object = operation
            .as_object()
            .ok_or_else(|| ScimError::bad("invalidSyntax", "An operation must be an object."))?;
        let path = match field(object, "path") {
            None | Some(Value::Null) => None,
            Some(Value::String(path)) if !path.trim().is_empty() => Some(path.as_str()),
            Some(_) => return Err(ScimError::bad("invalidPath", "`path` must be a text.")),
        };
        let value = field(object, "value").unwrap_or(&Value::Null);
        let name = field(object, "op").and_then(Value::as_str);
        // Entra writes `Replace`.
        match (name.unwrap_or_default().to_ascii_lowercase().as_str(), path) {
            ("add" | "replace", Some(path)) => self.set(path, value),
            ("add" | "replace", None) => match value {
                Value::Object(values) => self.set_all(values),
                _ => Err(ScimError::bad(
                    "invalidValue",
                    "Without a `path`, `value` must be an object.",
                )),
            },
            ("remove", Some(path)) => match attribute(path).as_str() {
                "username" | "active" => Err(ScimError::bad(
                    "invalidValue",
                    "`userName` and `active` can't be removed. To end someone's access, set `active` to false.",
                )),
                _ => self.set(path, &Value::Null),
            },
            ("remove", None) => Err(ScimError::bad("noTarget", "`remove` needs a `path`.")),
            _ => Err(ScimError::bad(
                "invalidSyntax",
                "`op` must be add, replace or remove.",
            )),
        }
    }

    fn check(&self) -> Result<(), ScimError> {
        let name = &self.user_name;
        if name.trim().is_empty()
            || name.chars().count() > 256
            || name.chars().any(char::is_control)
        {
            return Err(ScimError::bad(
                "invalidValue",
                "`userName` is required: 1 to 256 characters, without control characters.",
            ));
        }
        Ok(())
    }
}

/// `emails[type eq "work"].value` and the like, in lower case.
fn is_main_address(path: &str) -> bool {
    if path == "emails.value" {
        return true;
    }
    let filter = path
        .strip_prefix("emails[")
        .and_then(|rest| rest.split_once(']'))
        .filter(|(_, rest)| matches!(*rest, "" | ".value"));
    filter.is_some_and(|(filter, _)| {
        let filter: String = filter.chars().filter(|c| *c != ' ' && *c != '"').collect();
        matches!(filter.as_str(), "typeeqwork" | "primaryeqtrue")
    })
}

/// `formatted`, or the first and last name.
fn full_name(name: &Map<String, Value>) -> Result<Option<String>, ScimError> {
    let part = |part: &str| match field(name, part) {
        Some(value) => text("name", value),
        None => Ok(None),
    };
    if let Some(formatted) = part("formatted")? {
        return Ok(Some(formatted));
    }
    let parts: Vec<_> = [part("givenName")?, part("familyName")?]
        .into_iter()
        .flatten()
        .collect();
    Ok(Some(parts.join(" ")).filter(|name| !name.is_empty()))
}
