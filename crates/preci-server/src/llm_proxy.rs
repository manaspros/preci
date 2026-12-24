//! The org model proxy: model calls with the org's key, within its budgets.
//!
//! A run is one trial of one eval. Its token opens nothing but `/llm/…`, for 2 hours at most, and
//! only while its device may use the server. What a run may do comes from the newest policy, on each
//! call.
//!
//! **Budgets.** [`reserve`] writes a receipt with the estimate before a call is sent, in the
//! transaction that checks the caps, and [`Call::settle`] corrects it afterwards. Nothing about money
//! is kept in memory, so neither parallel calls nor a restart can overspend, and a call that breaks
//! off has already counted its estimate.
//!
//! **The key** goes from the `settings` table into the request to the provider and nowhere else.
//! Prompts and answers are never logged. Answers are stored only while the policy has `cache_hours`.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, Read};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures_util::StreamExt;
use preci_core::config::{Budget, Price};
use preci_core::policy::{ModelProxy, PolicySet};
use preci_core::repo_name::RepoName;
use preci_llm::{
    CallFacts, ForwardReply, ForwardRequest, HideUsage, MAX_BODY, Provider, Refused, Upstream,
    Usage, UsageReader, ask_for_usage, check_public, classify, send_public,
};
use serde::de::{Error as _, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};

use crate::app::App;
use crate::auth::{EnrolledCaller, hash_secret, new_secret};
use crate::bundles::{self, no_policy, read_body};
use crate::http::{ApiError, blocking};
use crate::identity::counting;
use crate::intake::Refusal;
use crate::store::{Row, Store};
use crate::{settings, vals};

/// The build fails without the `max_level_debug` feature of `log`, in every profile. At `trace`, ureq
/// logs whole requests, keys included.
const _: () = assert!(log::STATIC_MAX_LEVEL as usize <= log::LevelFilter::Debug as usize);

const RUN_SECONDS: i64 = 2 * 3600;
const DAY_SECONDS: i64 = 24 * 3600;
/// Far more trials than a config can ask for.
const MAX_TRIAL: u8 = 100;
const CHECK_CHARS: usize = 200;
const KEY_CHARS: usize = 1000;
/// Calls to providers at the same time, each on its own thread: a slow provider must not use up the
/// threads that the database needs.
const CALLS: usize = 64;
/// How long a call waits for one of them.
const QUEUE_TIMEOUT: Duration = Duration::from_secs(60);
const BODY_TIMEOUT: Duration = Duration::from_secs(120);
/// Chunks waiting for a slow client.
const CHUNKS: usize = 16;
/// How often a running answer looks whether its run may go on.
const LOOK_AGAIN: Duration = Duration::from_secs(1);
/// A longer answer isn't kept.
const MAX_CACHED: usize = 4 << 20;
/// The largest number in a receipt, so that no sum of them leaves the range of the database.
const MAX_COUNT: u64 = 1_000_000_000_000;
/// The row that calls lock while they compare what is spent with a cap.
const LOCK: &str = "llm_budget_lock";

/// What is passed on from the caller. Anything else could describe their computer or choose another
/// account.
const TO_PROVIDER: [&str; 6] = [
    "accept",
    "anthropic-beta",
    "anthropic-version",
    "content-type",
    "openai-beta",
    "user-agent",
];
/// Those of them that can change an answer.
const IN_CACHE_KEY: [&str; 3] = ["anthropic-beta", "anthropic-version", "openai-beta"];
/// What is passed back. The others name the org's account.
const FROM_PROVIDER: [&str; 5] = [
    "content-type",
    "request-id",
    "retry-after",
    "x-request-id",
    "x-should-retry",
];

pub fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/llm/runs", post(start_run))
        .route("/api/v1/llm/runs/{id}", get(read_run))
}

/// The address that model calls go to. It is apart from [`routes`] because the 1 MiB body limit
/// and the shared error answers don't apply to it: it has to bring its own.
pub fn forward_routes() -> Router<App> {
    let gate = Arc::new(Gate {
        bodies: Arc::new(Semaphore::new(CALLS)),
        calls: Arc::new(Semaphore::new(CALLS)),
    });
    Router::new()
        .route("/llm/{provider}/{*path}", get(call_model).post(call_model))
        .layer(Extension(gate))
}

fn bad(what: impl fmt::Display) -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "bad_request",
        format!("{what}."),
        "Correct the request. If the preci CLI sent it, update preci and preci-server to the same version.",
    )
}

// ---- the providers ----------------------------------------------------------

fn name_of(provider: Provider) -> &'static str {
    match provider {
        Provider::Anthropic => "anthropic",
        Provider::Openai => "openai",
    }
}

/// The key in the `settings` table.
fn setting(provider: Provider) -> String {
    format!("model_provider_{}", name_of(provider))
}

/// Has no `Debug`, so that the key can't get into a log. It is stored as it is, like the server's
/// other credentials.
#[derive(Serialize, Deserialize)]
struct Account {
    base_url: String,
    api_key: String,
}

impl Account {
    fn upstream(self) -> Upstream {
        Upstream {
            anthropic: self.base_url.clone(),
            openai: self.base_url,
            bearer: Some(self.api_key),
        }
    }
}

fn account(store: &dyn Store, provider: Provider) -> Result<Option<Account>> {
    let Some(saved) = settings::get(store, &setting(provider))? else {
        return Ok(None);
    };
    // The error could quote the key.
    let account = serde_json::from_str(&saved)
        .map_err(|_| anyhow!("the saved model provider can't be read"))?;
    Ok(Some(account))
}

/// Saves the org's account at a model provider. The key is always asked for: with an address alone,
/// an admin could send the saved key to a server of their own.
pub fn save_provider(app: &App, provider: Provider, base_url: &str, api_key: &str) -> Result<()> {
    if api_key.is_empty()
        || api_key.len() > KEY_CHARS
        || !api_key.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "bad_key",
            "The key is empty, too long, or has a character that no key has.",
            "Copy the key from the provider's console again.",
        )
        .into());
    }
    let account = Account {
        base_url: base_url.to_string(),
        api_key: api_key.to_string(),
    };
    let saved = serde_json::to_string(&account)?;
    if let Err(error) = check_public(&account.upstream(), provider) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "bad_address",
            format!("This address can't be used: {error}"),
            "Enter the provider's public https:// address, such as https://api.anthropic.com or https://api.openai.com/v1.",
        )
        .into());
    }
    settings::set(app.store.as_ref(), &setting(provider), &saved)?;
    tracing::info!(
        "the {} account of the model proxy was changed",
        name_of(provider)
    );
    Ok(())
}

// ---- the policy -------------------------------------------------------------

/// `model_proxy` of the newest policy. Not inside a transaction.
fn rules(app: &App) -> Result<ModelProxy> {
    let policy = bundles::latest(app)?.ok_or_else(no_policy)?.payload;
    if policy.expires_at <= app.clock.now() {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "bundle_expired",
            "The org policy on this server has expired, so its model proxy is closed.",
            "Ask an admin to run the release workflow of the policy repo.",
        )
        .into());
    }
    let set = PolicySet::from_files(&policy.files).map_err(|error| anyhow!("{error}"))?;
    set.org.model_proxy.ok_or_else(|| {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "model_proxy_off",
            "The org's model proxy is off.",
            "To turn it on, add `model_proxy:` to org.yml in the policy repo and run its release workflow.",
        )
        .into()
    })
}

// ---- runs -------------------------------------------------------------------

#[derive(Deserialize)]
struct RunRequest {
    repo: String,
    commit: String,
    check: String,
    trial: u8,
    budget: Budget,
}

/// `POST /api/v1/llm/runs`
async fn start_run(
    State(app): State<App>,
    caller: EnrolledCaller,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let ask: RunRequest = read_body(&body)?;
    let repo = RepoName::parse(&ask.repo)
        .ok_or_else(|| bad("The repo isn't a name such as github.com/acme/app"))?
        .to_string();
    let commit = ask.commit.to_ascii_lowercase();
    if ![40, 64].contains(&commit.len()) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad("The commit isn't a full commit hash"));
    }
    let check = ask.check;
    if check.trim().is_empty()
        || check.chars().count() > CHECK_CHARS
        || check.chars().any(char::is_control)
    {
        return Err(bad(format!(
            "The check must have 1 to {CHECK_CHARS} visible characters"
        )));
    }
    if !(1..=MAX_TRIAL).contains(&ask.trial) {
        return Err(bad(format!("The trial must be between 1 and {MAX_TRIAL}")));
    }
    let asked = ask.budget;
    if asked.tokens == Some(0) || asked.micro_usd == Some(0) {
        return Err(bad("The budget is 0, so no call could be made"));
    }
    blocking(&app, move |app| {
        let store = app.store.as_ref();
        let now = app.clock.now();
        let active = store.query(
            &format!(
                "SELECT id FROM devices WHERE id = $1 AND {}",
                counting("devices")
            ),
            &vals![&caller.device_id],
        )?;
        if active.is_empty() {
            let (what, next) = Refusal::DeviceInactive.message();
            return Err(ApiError::new(StatusCode::FORBIDDEN, "device_inactive", what, next).into());
        }
        if caller.host && !holds_job(store, &caller.device_id, &repo, &commit, &check, now)? {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "not_your_job",
                "This build host has no running job for this repo, commit and check.",
                "Stop working on it and ask for the next job.",
            )
            .into());
        }
        let rules = rules(app)?;
        forget_answers(store, &rules, now)?;
        if account(store, Provider::Anthropic)?.is_none()
            && account(store, Provider::Openai)?.is_none()
        {
            return Err(no_provider("any model provider").into());
        }
        if asked.micro_usd.is_some() && rules.prices.is_empty() {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "no_prices",
                "The budget is in dollars, and the org policy has no prices to count them with.",
                "Add `prices:` under `model_proxy:` in org.yml of the policy repo, or give the eval a token cap: `budget: { tokens: … }`.",
            )
            .into());
        }

        let today = spent_today(store, now)?;
        let left = |cap: Option<u64>, spent: u64| cap.map(|cap| cap.saturating_sub(spent));
        let left = [
            left(rules.tokens_per_day, today.tokens),
            left(rules.micro_usd_per_day, today.micro_usd),
        ];
        if left.contains(&Some(0)) {
            return Err(org_budget_spent().into());
        }
        let smaller = |a: Option<u64>, b: Option<u64>| a.into_iter().chain(b).min();
        let budget = Budget {
            tokens: smaller(asked.tokens, left[0]),
            micro_usd: smaller(asked.micro_usd, left[1]),
        };
        if budget == Budget::default() {
            return Err(bad("The budget has no cap").into());
        }

        let id = format!("run_{}", &new_secret()?[..24]);
        let token = new_secret()?;
        let expires_at = now + RUN_SECONDS;
        store.exec(
            "INSERT INTO llm_runs (id, token_hash, device_id, repo, sha, check_name, trial, \
             max_tokens, max_micro_usd, created_at, expires_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
            &vals![
                &id,
                hash_secret(&token),
                &caller.device_id,
                &repo,
                &commit,
                &check,
                i64::from(ask.trial),
                budget.tokens.map(cap_value),
                budget.micro_usd.map(cap_value),
                now,
                expires_at
            ],
        )?;
        Ok(Json(json!({
            "id": id, "token": token, "budget": budget, "expires_at": expires_at,
        })))
    })
    .await
}

fn cap_value(cap: u64) -> i64 {
    i64::try_from(cap).unwrap_or(i64::MAX)
}

/// `GET /api/v1/llm/runs/{id}`. Calls that are still running count as their estimates.
async fn read_run(
    State(app): State<App>,
    caller: EnrolledCaller,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    blocking(&app, move |app| {
        let store = app.store.as_ref();
        let known = store.query(
            "SELECT id FROM llm_runs WHERE id = $1 AND device_id = $2",
            &vals![&id, &caller.device_id],
        )?;
        if known.is_empty() {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "no_such_run",
                "This device didn't start a model run with this id.",
                "preci run",
            )
            .into());
        }
        let billed = sum(store, "run_id = $1 AND cached = 0", &vals![&id])?;
        let cached = sum(store, "run_id = $1 AND cached = 1", &vals![&id])?;
        let spent = Budget {
            tokens: Some(billed.tokens),
            micro_usd: billed.known_cost(),
        };
        Ok(Json(json!({
            "spent": spent, "calls": billed.calls, "cached": cached.calls,
        })))
    })
    .await
}

/// Whether a build host is working on this check now, and may still work for this repo.
fn holds_job(
    store: &dyn Store,
    device_id: &str,
    repo: &str,
    sha: &str,
    check: &str,
    now: i64,
) -> Result<bool> {
    let jobs = store.query(
        "SELECT host_jobs.checks, hosts.repos FROM host_jobs \
         JOIN hosts ON hosts.device_id = host_jobs.host_id \
         WHERE host_jobs.host_id = $1 AND host_jobs.repo = $2 AND host_jobs.sha = $3 \
         AND host_jobs.state = 'running' AND host_jobs.lease_until > $4",
        &vals![device_id, repo, sha, now],
    )?;
    for job in &jobs {
        let names = |column: &str, name: &str| -> Result<bool> {
            let list: Vec<String> = serde_json::from_str(job.text(column)?)?;
            Ok(list.iter().any(|one| one == name))
        };
        if names("checks", check)? && names("repos", repo)? {
            return Ok(true);
        }
    }
    Ok(false)
}

struct Run {
    id: String,
    repo: String,
    trial: i64,
    budget: Budget,
}

/// The run that a token belongs to, if it may make calls now.
///
/// Asked on each call and again while an answer passes through, so a device that is revoked or
/// suspended, a person who is deactivated, and a build host whose job ended lose access at once.
fn live_run(store: &dyn Store, token_hash: &str, now: i64) -> Result<Option<Run>> {
    let rows = store.query(
        &format!(
            "SELECT llm_runs.id, llm_runs.device_id, llm_runs.repo, llm_runs.sha, \
             llm_runs.check_name, llm_runs.trial, llm_runs.max_tokens, llm_runs.max_micro_usd, \
             (SELECT COUNT(*) FROM enroll_tokens \
              WHERE enroll_tokens.device_id = llm_runs.device_id) AS host \
             FROM llm_runs JOIN devices ON devices.id = llm_runs.device_id \
             WHERE llm_runs.token_hash = $1 AND llm_runs.expires_at > $2 \
             AND devices.expires_at > $2 AND {}",
            counting("devices")
        ),
        &vals![token_hash, now],
    )?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let repo = row.text("repo")?;
    if row.int("host")? > 0 {
        let (device, sha) = (row.text("device_id")?, row.text("sha")?);
        if !holds_job(store, device, repo, sha, row.text("check_name")?, now)? {
            return Ok(None);
        }
    }
    let cap = |column: &str| -> Result<Option<u64>> {
        Ok(row
            .opt_int(column)?
            .map(|cap| u64::try_from(cap).unwrap_or(0)))
    };
    Ok(Some(Run {
        id: row.text("id")?.to_string(),
        repo: repo.to_string(),
        trial: row.int("trial")?,
        budget: Budget {
            tokens: cap("max_tokens")?,
            micro_usd: cap("max_micro_usd")?,
        },
    }))
}

fn run_ended() -> ApiError {
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        "run_ended",
        "This isn't the token of a running eval: it is wrong or older than 2 hours, its device lost access, or its build host lost the job.",
        "Run the check again with `preci run`.",
    )
}

fn no_provider(which: &str) -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "no_model_provider",
        format!("The org's model proxy has no key for {which} yet."),
        "Ask an admin to run `preci-server admin model-key` on the server.",
    )
}

fn org_budget_spent() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "org_budget_spent",
        "The org's model budget for today is spent, or this call could pass it.",
        "Try again after 00:00 UTC, or ask an admin to raise the daily cap under `model_proxy:` in org.yml.",
    )
}

// ---- receipts and budgets ---------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sum {
    pub(crate) tokens: u64,
    /// Without the calls whose cost isn't known.
    pub(crate) micro_usd: u64,
    /// Calls that used tokens.
    pub(crate) calls: u64,
    pub(crate) unpriced: u64,
}

impl Sum {
    fn known_cost(&self) -> Option<u64> {
        (self.unpriced == 0).then_some(self.micro_usd)
    }
}

/// `which` is SQL from this file.
fn sum(store: &dyn Store, which: &str, args: &[crate::store::Val]) -> Result<Sum> {
    let rows = store.query(
        &format!(
            "SELECT CAST(COALESCE(SUM(input_tokens + output_tokens), 0) AS BIGINT) AS tokens, \
             CAST(COALESCE(SUM(micro_usd), 0) AS BIGINT) AS micro_usd, COUNT(*) AS calls, \
             COUNT(*) - COUNT(micro_usd) AS unpriced \
             FROM llm_receipts WHERE input_tokens + output_tokens > 0 AND {which}"
        ),
        args,
    )?;
    let row = rows.first().context("a sum has one row")?;
    let number = |column: &str| Ok::<_, anyhow::Error>(u64::try_from(row.int(column)?)?);
    Ok(Sum {
        tokens: number("tokens")?,
        micro_usd: number("micro_usd")?,
        calls: number("calls")?,
        unpriced: number("unpriced")?,
    })
}

/// What the whole org spent since midnight UTC, with the estimates of running calls. A call counts
/// on the day it started.
pub(crate) fn spent_today(store: &dyn Store, now: i64) -> Result<Sum> {
    let midnight = now - now.rem_euclid(DAY_SECONDS);
    sum(store, "created_at >= $1 AND cached = 0", &vals![midnight])
}

/// What the server itself knows about the model calls of one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunReceipts {
    pub run: String,
    pub device_id: String,
    pub repo: String,
    pub commit: String,
    pub check: String,
    pub trial: u8,
    /// With the usage of answers from the cache, because the meter on the laptop counts that too, and
    /// with the estimates of calls that broke off.
    pub tokens: u64,
    /// What it cost the org, so answers from the cache are free. `None` when a call's cost isn't known.
    pub micro_usd: Option<u64>,
    pub calls: u64,
}

/// The receipts of these runs. A run that this server doesn't know is left out.
///
/// They prove that the calls were made through this server, not that the answers were graded
/// honestly.
pub fn receipts(app: &App, runs: &[String]) -> Result<Vec<RunReceipts>> {
    let store = app.store.as_ref();
    let mut found = Vec::new();
    for id in runs {
        let rows = store.query(
            "SELECT device_id, repo, sha, check_name, trial FROM llm_runs WHERE id = $1",
            &vals![id],
        )?;
        let Some(run) = rows.first() else {
            continue;
        };
        let all = sum(store, "run_id = $1", &vals![id])?;
        found.push(RunReceipts {
            run: id.clone(),
            device_id: run.text("device_id")?.into(),
            repo: run.text("repo")?.into(),
            commit: run.text("sha")?.into(),
            check: run.text("check_name")?.into(),
            trial: u8::try_from(run.int("trial")?)?,
            tokens: all.tokens,
            micro_usd: all.known_cost(),
            calls: all.calls,
        });
    }
    Ok(found)
}

/// Why a call doesn't fit the budgets, or its cost for the receipt.
fn price_call(
    facts: &CallFacts,
    rules: &ModelProxy,
    run: (Budget, Sum),
    today: Sum,
) -> Result<Option<u64>, ApiError> {
    let over = |cap: Option<u64>, spent: u64, more: u64| {
        cap.is_some_and(|cap| spent.saturating_add(more) > cap)
    };
    let (budget, spent) = run;
    let tokens = facts.estimate.total();
    let cost = facts.cost(rules.prices.get(&facts.model), &facts.estimate);
    if budget.micro_usd.or(rules.micro_usd_per_day).is_some() {
        if let Some(what) = &facts.extra_cost {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "extra_cost",
                Refused::ExtraCost(what.clone()).to_string(),
                "The cap can also be `usd_per_day` in the org policy.",
            ));
        }
        if cost.is_none() {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "no_price",
                format!(
                    "The budget is in dollars, and the org policy has no price for the model `{}`.",
                    shown(&facts.model)
                ),
                "Add it to `prices:` under `model_proxy:` in org.yml of the policy repo.",
            ));
        }
    }
    let dollars = cost.unwrap_or(0);
    if over(budget.tokens, spent.tokens, tokens) || over(budget.micro_usd, spent.micro_usd, dollars)
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "budget_spent",
            "This eval's budget is spent: the call could pass its cap.",
            "Raise `budget:` in the check's `eval:` block.",
        ));
    }
    if over(rules.tokens_per_day, today.tokens, tokens)
        || over(rules.micro_usd_per_day, today.micro_usd, dollars)
    {
        return Err(org_budget_spent());
    }
    Ok(cost)
}

/// Text from a request, short and without control characters.
fn shown(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(100).collect()
}

fn count(n: u64) -> i64 {
    n.min(MAX_COUNT) as i64
}

// ---- the cache --------------------------------------------------------------

/// Removes answers that are too old, and all of them when the policy keeps none.
fn forget_answers(store: &dyn Store, rules: &ModelProxy, now: i64) -> Result<()> {
    store.exec(
        "DELETE FROM llm_cache WHERE expires_at <= $1 OR created_at <= $2",
        &vals![now, now - cache_seconds(rules)],
    )?;
    Ok(())
}

fn cache_seconds(rules: &ModelProxy) -> i64 {
    i64::from(rules.cache_hours) * 3600
}

struct Cached {
    content_type: String,
    body: Vec<u8>,
    usage: Usage,
}

fn cached_answer(
    store: &dyn Store,
    key: &str,
    rules: &ModelProxy,
    now: i64,
) -> Result<Option<Cached>> {
    let rows = store.query(
        "SELECT content_type, body, input_tokens, output_tokens FROM llm_cache \
         WHERE cache_key = $1 AND expires_at > $2 AND created_at > $3",
        &vals![key, now, now - cache_seconds(rules)],
    )?;
    let read = |row: &Row| -> Result<Cached> {
        Ok(Cached {
            content_type: row.text("content_type")?.into(),
            body: STANDARD.decode(row.text("body")?)?,
            usage: Usage {
                input: u64::try_from(row.int("input_tokens")?)?,
                output: u64::try_from(row.int("output_tokens")?)?,
                cache_write: 0,
            },
        })
    };
    rows.first().map(read).transpose()
}

// ---- one call ---------------------------------------------------------------

struct Gate {
    /// Requests whose body is being read or waits for a call. It bounds the memory they take.
    bodies: Arc<Semaphore>,
    calls: Arc<Semaphore>,
}

/// `/llm/{provider}/{*path}`. Errors have the provider's own shape, so that its SDK shows them.
async fn call_model(
    State(app): State<App>,
    Extension(gate): Extension<Arc<Gate>>,
    request: Request,
) -> Response {
    // As it was sent: decoding could turn a harmless path into another one.
    let target = target(request.uri().path());
    let provider = target.as_ref().map(|(provider, _)| *provider);
    let answer = relay(&app, &gate, target, request).await;
    answer.unwrap_or_else(|error| provider_error(provider, &error))
}

/// The provider, and the path on it.
fn target(path: &str) -> Option<(Provider, String)> {
    let (provider, path) = path.strip_prefix("/llm/")?.split_once('/')?;
    let provider = match provider {
        "anthropic" => Provider::Anthropic,
        "openai" => Provider::Openai,
        _ => return None,
    };
    Some((provider, format!("/{path}")))
}

/// <https://platform.claude.com/docs/en/api/errors>, `Error` in
/// <https://github.com/openai/openai-openapi>
fn provider_error(provider: Option<Provider>, error: &ApiError) -> Response {
    let message = format!("preci: {} {}", error.message, error.next);
    let again = error.status.is_server_error();
    let body = match provider {
        Some(Provider::Openai) => {
            let kind = if again {
                "server_error"
            } else {
                "invalid_request_error"
            };
            json!({"error": {"message": message, "type": kind, "param": null, "code": error.code}})
        }
        Some(Provider::Anthropic) | None => {
            let kind = match error.status {
                StatusCode::UNAUTHORIZED => "authentication_error",
                StatusCode::FORBIDDEN => "permission_error",
                StatusCode::NOT_FOUND => "not_found_error",
                StatusCode::PAYLOAD_TOO_LARGE => "request_too_large",
                _ if again => "api_error",
                _ => "invalid_request_error",
            };
            json!({"type": "error", "error": {"type": kind, "message": message}})
        }
    };
    let mut response = (error.status, Json(body)).into_response();
    if !again {
        // Both SDKs obey it. Trying again can't help.
        let no = HeaderValue::from_static("false");
        response.headers_mut().insert("x-should-retry", no);
    }
    response
}

/// The token in `Authorization: Bearer …`, or in `x-api-key` as Anthropic's SDKs send it.
fn run_token(headers: &HeaderMap) -> Option<&str> {
    let text = |name: &str| headers.get(name)?.to_str().ok();
    match text("authorization") {
        Some(value) => {
            let (scheme, token) = value.split_once(' ')?;
            scheme
                .eq_ignore_ascii_case("bearer")
                .then_some(token.trim())
        }
        None => text("x-api-key"),
    }
}

async fn relay(
    app: &App,
    gate: &Gate,
    target: Option<(Provider, String)>,
    request: Request,
) -> Result<Response, ApiError> {
    let (parts, body) = request.into_parts();
    let known = match run_token(&parts.headers).map(hash_secret) {
        None => None,
        Some(hash) => {
            blocking(app, move |app| {
                let run = live_run(app.store.as_ref(), &hash, app.clock.now())?;
                Ok(run.map(|_| hash))
            })
            .await?
        }
    };
    let Some(token_hash) = known else {
        discard(body).await;
        return Err(run_ended());
    };

    // Before the body is read. Only exact paths are known, so none can lead anywhere else.
    let method = parts.method.clone();
    let probe = |(provider, path): &(Provider, String)| {
        classify(*provider, method.as_str(), path, b"{}").map(|_| ())
    };
    let refused = match &target {
        None => Some("The model proxy knows the providers `anthropic` and `openai`.".to_string()),
        Some(target) => probe(target).err().map(|refused| format!("{refused}.")),
    };
    let (Some((provider, mut path)), None) = (target, &refused) else {
        discard(body).await;
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "no_such_model_route",
            refused.unwrap_or_default(),
            "Check the address that the tool calls.",
        ));
    };
    if let Some(query) = parts.uri.query() {
        path = format!("{path}?{query}");
    }

    let length = parts.headers.get(header::CONTENT_LENGTH);
    let length = length.and_then(|value| value.to_str().ok()?.parse::<u64>().ok());
    let too_large = || {
        ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "body_too_large",
            format!("The request is larger than {} MiB.", MAX_BODY >> 20),
            "Send less data.",
        )
    };
    if length.is_some_and(|length| length > MAX_BODY as u64) {
        return Err(too_large());
    }
    let turn = permit(&gate.bodies).await?;
    let body = tokio::time::timeout(BODY_TIMEOUT, to_bytes(body, MAX_BODY))
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::REQUEST_TIMEOUT,
                "body_too_slow",
                format!(
                    "The request didn't arrive within {} seconds.",
                    BODY_TIMEOUT.as_secs()
                ),
                "Check the connection and send it again.",
            )
        })?
        .map_err(|_| too_large())?;
    let call_permit = permit(&gate.calls).await?;
    drop(turn);

    let mut headers = HeaderMap::new();
    for name in TO_PROVIDER {
        for value in parts.headers.get_all(name) {
            headers.append(name, value.clone());
        }
    }
    let call = Call {
        app: app.clone(),
        token_hash,
        provider,
        method,
        path,
        headers,
        body,
        looked: Instant::now(),
        _permit: call_permit,
    };
    let (head, answered) = oneshot::channel();
    let (chunks, coming) = mpsc::channel(CHUNKS);
    // Not a thread of tokio's: the server would wait for it when it stops.
    std::thread::Builder::new()
        .name("preci-llm".into())
        .spawn(move || call.run(head, &chunks))
        .map_err(anyhow::Error::new)?;
    let (status, headers) = answered
        .await
        .map_err(|_| anyhow!("a model call ended without an answer"))??;
    let body = futures_util::stream::unfold(coming, |mut coming| async {
        coming.recv().await.map(|chunk| (chunk, coming))
    });
    let mut response = Response::new(Body::from_stream(body));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    let headers = response.headers_mut();
    for (name, value) in [
        ("cache-control", "no-store"),
        ("x-content-type-options", "nosniff"),
        // nginx would hold a stream back.
        ("x-accel-buffering", "no"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    Ok(response)
}

async fn permit(from: &Arc<Semaphore>) -> Result<OwnedSemaphorePermit, ApiError> {
    let turn = tokio::time::timeout(QUEUE_TIMEOUT, from.clone().acquire_owned()).await;
    turn.ok().and_then(Result::ok).ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "busy",
            "Too many model calls are running on this server.",
            "Try again in a minute.",
        )
    })
}

/// Reads a body without keeping it. Answering before its end would reset the connection, and the
/// caller could miss the answer.
async fn discard(body: Body) {
    let read = async {
        let mut chunks = body.into_data_stream();
        let mut left = MAX_BODY;
        while let Some(Ok(chunk)) = chunks.next().await {
            match left.checked_sub(chunk.len()) {
                Some(rest) => left = rest,
                None => return,
            }
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(10), read).await;
}

/// The fields of a request. One that is there twice is an error: this server and the provider could
/// each read another one, and so disagree about the model or the output limit.
struct Fields(BTreeMap<String, Value>);

impl<'de> Deserialize<'de> for Fields {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        struct Reader;
        impl<'de> Visitor<'de> for Reader {
            type Value = Fields;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Fields, A::Error> {
                let mut fields = BTreeMap::new();
                while let Some((name, value)) = map.next_entry()? {
                    if fields.insert(name, value).is_some() {
                        return Err(A::Error::custom("a field is there twice"));
                    }
                }
                Ok(Fields(fields))
            }
        }
        from.deserialize_map(Reader)
    }
}

/// The models a request names: its own, and those of tools that ask another one.
fn models(fields: &Fields) -> Vec<&str> {
    let own = fields.0.get("model").and_then(Value::as_str);
    let tools = fields.0.get("tools").and_then(Value::as_array);
    let tools = tools.map(Vec::as_slice).unwrap_or_default();
    std::iter::once(own.unwrap_or_default())
        .chain(tools.iter().filter_map(|tool| tool["model"].as_str()))
        .collect()
}

type Chunk = io::Result<Bytes>;
type Head = Result<(StatusCode, HeaderMap), ApiError>;

/// One call, on its own thread.
struct Call {
    app: App,
    token_hash: String,
    provider: Provider,
    method: Method,
    path: String,
    headers: HeaderMap,
    body: Bytes,
    /// When the run was last found to be allowed to go on.
    looked: Instant,
    _permit: OwnedSemaphorePermit,
}

/// What the transaction decided about a call.
enum Decision {
    Cached(Cached),
    /// Send it. The estimate is counted, unless the endpoint is free.
    Send {
        receipt: Option<String>,
        /// Where to keep the answer.
        cache_key: Option<String>,
    },
}

impl Call {
    fn run(mut self, head: oneshot::Sender<Head>, chunks: &mpsc::Sender<Chunk>) {
        match self.start(&head) {
            Err(error) => {
                let _ = head.send(Err(error.into()));
            }
            Ok(None) => {}
            Ok(Some(Started::Cached(answer))) => {
                let mut headers = HeaderMap::new();
                if let Ok(kind) = HeaderValue::from_str(&answer.content_type) {
                    headers.insert(header::CONTENT_TYPE, kind);
                }
                headers.insert("x-preci-cached", HeaderValue::from_static("1"));
                if head.send(Ok((StatusCode::OK, headers))).is_ok() {
                    let _ = chunks.blocking_send(Ok(answer.body.into()));
                }
            }
            Ok(Some(Started::Sent(mut answer))) => {
                let headers = std::mem::take(&mut answer.headers);
                // On failure the caller is gone. The estimate stays counted.
                if head.send(Ok((answer.status, headers))).is_ok() {
                    self.pass_on(*answer, chunks);
                }
            }
        }
    }

    /// Decides about the call and sends it. `None`: the caller went away before it was sent.
    fn start(&mut self, head: &oneshot::Sender<Head>) -> Result<Option<Started>> {
        let rules = rules(&self.app)?;
        let facts = self.read_request(&rules)?;
        let store = self.app.store.clone();
        let account = account(store.as_ref(), self.provider)?
            .ok_or_else(|| no_provider(name_of(self.provider)))?;
        // A caller that gave up while this waited will ask again, and must not pay twice.
        if head.is_closed() {
            return Ok(None);
        }
        let (receipt, cache_key) = match self.reserve(&rules, &facts, &account.base_url)? {
            Decision::Cached(answer) => return Ok(Some(Started::Cached(answer))),
            Decision::Send { receipt, cache_key } => (receipt, cache_key),
        };
        let mut paid = Paid {
            app: self.app.clone(),
            price: rules.prices.get(&facts.model).copied(),
            facts,
            receipt,
        };
        if head.is_closed() {
            paid.settle(Usage::default());
            return Ok(None);
        }

        let asked = ask_for_usage(self.provider, &self.path, &self.body);
        let mut hide = asked.is_some().then(HideUsage::default);
        let request = ForwardRequest {
            method: self.method.clone(),
            path: self.path.clone(),
            headers: std::mem::take(&mut self.headers),
            body: asked.unwrap_or_else(|| self.body.to_vec()),
        };
        let reply = match send_public(&account.upstream(), self.provider, request) {
            Ok(reply) => reply,
            Err(error) => {
                if !error.may_have_cost() {
                    paid.settle(Usage::default());
                }
                // It names the host only.
                tracing::warn!("a model call failed: {error}");
                return Err(ApiError::new(
                    StatusCode::BAD_GATEWAY,
                    "provider_failed",
                    format!("The model call failed: {error}"),
                    "If it happens again, ask an admin to check the address and the server's network. The server connects directly to public addresses, so an HTTP proxy or an internal gateway can't be used.",
                )
                .into());
            }
        };
        let ForwardReply {
            status,
            headers: all,
            body,
        } = reply;
        // Providers don't charge for errors.
        if !status.is_success() {
            paid.settle(Usage::default());
        }
        if status == StatusCode::UNAUTHORIZED {
            // The provider's text can show a part of the key.
            tracing::warn!("{} refused the org's key", name_of(self.provider));
            return Err(ApiError::new(
                StatusCode::BAD_GATEWAY,
                "provider_refused_key",
                "The provider refused the org's key.",
                "Ask an admin to run `preci-server admin model-key` on the server.",
            )
            .into());
        }
        self.looked = Instant::now();
        if !self.may_go_on() {
            return Err(run_ended().into());
        }

        let mut headers = HeaderMap::new();
        for name in FROM_PROVIDER {
            if let Some(value) = all.get(name) {
                headers.insert(name, value.clone());
            }
        }
        let content_type = headers
            .get(header::CONTENT_TYPE)
            .and_then(|kind| kind.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let events = match content_type.as_str() {
            "" => paid.facts.stream,
            kind => kind
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("text/event-stream"),
        };
        if !events || !status.is_success() {
            hide = None;
        }
        let keep = cache_key
            .filter(|_| status == StatusCode::OK)
            .map(|key| Keep {
                key,
                content_type,
                seconds: cache_seconds(&rules),
                body: Vec::new(),
            });
        Ok(Some(Started::Sent(Box::new(Answer {
            status,
            headers,
            body,
            events,
            hide,
            paid,
            keep,
        }))))
    }

    /// What the call may cost, if the policy allows its model.
    fn read_request(&self, rules: &ModelProxy) -> Result<CallFacts, ApiError> {
        let cannot = |why: &dyn fmt::Display| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "cannot_be_metered",
                format!("The model proxy can't pass this request on: {why}."),
                "Change the request.",
            )
        };
        let facts = classify(self.provider, self.method.as_str(), &self.path, &self.body)
            .map_err(|refused| cannot(&refused))?;
        if self.method == Method::GET {
            return Ok(facts);
        }
        let fields: Fields =
            serde_json::from_slice(&self.body).map_err(|_| cannot(&"it has a field twice"))?;
        let stranger = models(&fields)
            .into_iter()
            .find(|name| !rules.models.is_empty() && !rules.models.iter().any(|one| one == name));
        if let Some(name) = stranger {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "model_not_allowed",
                format!(
                    "The org policy doesn't allow the model `{}`. Allowed: {}.",
                    shown(name),
                    rules.models.join(", ")
                ),
                "Use one of these, or ask an admin to add it to `models:` under `model_proxy:` in org.yml.",
            ));
        }
        Ok(facts)
    }

    /// Checks the budgets and writes the receipt with the estimate, in one transaction.
    fn reserve(&self, rules: &ModelProxy, facts: &CallFacts, base_url: &str) -> Result<Decision> {
        let request = hex::encode(Sha256::digest(&self.body));
        let receipt = format!("call_{}", &new_secret()?[..24]);
        let free = facts.estimate == Usage::default();
        let mut decision = None;
        self.app.store.tx(&mut |tx| {
            // Others wait here until this transaction ends, on Postgres too, so each sees what the
            // ones before it reserved.
            settings::set(tx, LOCK, "")?;
            let now = self.app.clock.now();
            let run = live_run(tx, &self.token_hash, now)?.ok_or_else(run_ended)?;
            if free {
                decision = Some(Decision::Send {
                    receipt: None,
                    cache_key: None,
                });
                return Ok(());
            }
            let write = |usage: Usage, cost: Option<u64>, cached: bool| {
                tx.exec(
                    "INSERT INTO llm_receipts (id, run_id, provider, model, request_sha256, \
                     input_tokens, output_tokens, micro_usd, cached, created_at) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
                    &vals![
                        &receipt,
                        &run.id,
                        name_of(self.provider),
                        &facts.model,
                        &request,
                        count(usage.input),
                        count(usage.output),
                        cost.map(count),
                        cached,
                        now
                    ],
                )
            };
            let mut cache_key = None;
            if rules.cache_hours > 0 {
                // Failed calls keep their row, so no two calls of a run get the same number.
                let earlier = tx.query(
                    "SELECT COUNT(*) AS n FROM llm_receipts \
                     WHERE run_id = $1 AND request_sha256 = $2",
                    &vals![&run.id, &request],
                )?;
                let nth = earlier.first().context("a count has one row")?.int("n")?;
                let key = self.cache_key(&run, base_url, &request, nth);
                if let Some(answer) = cached_answer(tx, &key, rules, now)? {
                    write(answer.usage, Some(0), true)?;
                    decision = Some(Decision::Cached(answer));
                    return Ok(());
                }
                cache_key = Some(key);
            }
            let spent = sum(tx, "run_id = $1 AND cached = 0", &vals![&run.id])?;
            let cost = price_call(facts, rules, (run.budget, spent), spent_today(tx, now)?)?;
            write(facts.estimate, cost, false)?;
            decision = Some(Decision::Send {
                receipt: Some(receipt.clone()),
                cache_key,
            });
            Ok(())
        })?;
        decision.context("the transaction decided nothing")
    }

    /// Everything that can change an answer, and what must not share one: another repo, another trial,
    /// and the same request asked again within a trial.
    fn cache_key(&self, run: &Run, base_url: &str, request: &str, nth: i64) -> String {
        let headers = IN_CACHE_KEY.map(|name| {
            let values = self.headers.get_all(name).iter();
            values
                .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
                .collect::<Vec<_>>()
        });
        let parts = json!([
            name_of(self.provider),
            base_url,
            self.path,
            headers,
            request,
            run.repo,
            run.trial,
            nth
        ]);
        hex::encode(Sha256::digest(parts.to_string()))
    }

    /// An error of the database ends the call too: then nobody knows.
    fn may_go_on(&self) -> bool {
        let store = self.app.store.as_ref();
        live_run(store, &self.token_hash, self.app.clock.now()).is_ok_and(|run| run.is_some())
    }

    fn pass_on(&mut self, answer: Answer, chunks: &mpsc::Sender<Chunk>) {
        let Answer {
            status,
            mut body,
            events,
            mut hide,
            mut paid,
            mut keep,
            ..
        } = answer;
        let mut usage = UsageReader::new(self.provider, events);
        let mut measured = None;
        let mut buffer = vec![0; 16 << 10];
        let broken = |why: &'static str| Err(io::Error::other(why));
        let mut last: Option<Chunk> = None;
        let mut gone = false;
        loop {
            let chunk = match body.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => &buffer[..count],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    last = Some(broken("the provider's answer broke off"));
                    break;
                }
            };
            usage.push(chunk);
            if self.looked.elapsed() >= LOOK_AGAIN {
                self.looked = Instant::now();
                if !self.may_go_on() {
                    last = Some(broken("the run has ended"));
                    break;
                }
            }
            // Before the caller sees the end, because the next call may follow at once.
            if measured.is_none()
                && let Some(used) = usage.done()
            {
                measured = Some(used);
                paid.settle(used);
            }
            let chunk = match &mut hide {
                Some(hide) => hide.push(chunk),
                None => chunk.to_vec(),
            };
            if let Some(kept) = &mut keep {
                kept.body.extend_from_slice(&chunk);
                if kept.body.len() > MAX_CACHED {
                    keep = None;
                }
            }
            // Failing means the caller hung up. Closing the connection stops the provider too.
            if !chunk.is_empty() && chunks.blocking_send(Ok(chunk.into())).is_err() {
                gone = true;
                break;
            }
        }
        if !status.is_success() {
            // Settled already.
        } else if events {
            paid.settle(usage.counted(&paid.facts.estimate));
        } else {
            let used = usage.counted(&paid.facts.estimate);
            measured = Some(used);
            paid.settle(used);
        }
        if last.is_none()
            && !gone
            && let Some(rest) = hide.take().map(HideUsage::finish)
            && !rest.is_empty()
        {
            if let Some(kept) = &mut keep {
                kept.body.extend_from_slice(&rest);
            }
            last = Some(Ok(rest.into()));
        }
        let whole = !gone && !matches!(last, Some(Err(_)));
        if let (true, Some(keep), Some(used)) = (whole, keep, measured)
            && keep.is_complete(self.provider, &self.path, events)
            && let Err(error) = keep.store(&self.app, used)
        {
            tracing::error!("a model answer could not be kept: {error:#}");
        }
        if let Some(last) = last {
            let _ = chunks.blocking_send(last);
        }
    }
}

enum Started {
    Cached(Cached),
    Sent(Box<Answer>),
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Box<dyn Read + Send>,
    events: bool,
    hide: Option<HideUsage>,
    paid: Paid,
    keep: Option<Keep>,
}

/// A call whose estimate is counted.
struct Paid {
    app: App,
    facts: CallFacts,
    price: Option<Price>,
    /// Taken when the call is settled. Whatever goes wrong before that, the estimate stands.
    receipt: Option<String>,
}

impl Paid {
    /// Replaces the estimate with what was used. A call that failed used `Usage::default()`.
    fn settle(&mut self, usage: Usage) {
        let Some(receipt) = self.receipt.take() else {
            return;
        };
        let cost = self.facts.cost(self.price.as_ref(), &usage);
        let cost = if usage == Usage::default() {
            Some(0)
        } else {
            cost
        };
        let saved = self.app.store.exec(
            "UPDATE llm_receipts SET input_tokens = $1, output_tokens = $2, micro_usd = $3 \
             WHERE id = $4",
            &vals![
                count(usage.input),
                count(usage.output),
                cost.map(count),
                receipt
            ],
        );
        if let Err(error) = saved {
            tracing::error!("a model call stays counted as its estimate: {error:#}");
        }
    }
}

/// An answer for the cache, as the caller sees it.
struct Keep {
    key: String,
    content_type: String,
    seconds: i64,
    body: Vec<u8>,
}

impl Keep {
    /// Whether the provider finished the answer. A 200 can still hold a failure.
    fn is_complete(&self, provider: Provider, path: &str, events: bool) -> bool {
        let responses = path.split('?').next() == Some("/v1/responses");
        if events {
            // JSON has no raw line breaks, so this can't be a part of the answer's text.
            let end: &[u8] = match (provider, responses) {
                (Provider::Anthropic, _) => b"event: message_stop",
                (Provider::Openai, true) => b"event: response.completed",
                (Provider::Openai, false) => b"data: [DONE]",
            };
            return self
                .body
                .split(|byte| *byte == b'\n')
                .any(|line| line.trim_ascii_end() == end);
        }
        serde_json::from_slice::<Value>(&self.body).is_ok_and(|answer| {
            answer["usage"].is_object() && (!responses || answer["status"] == "completed")
        })
    }

    fn store(&self, app: &App, usage: Usage) -> Result<()> {
        let now = app.clock.now();
        app.store.exec(
            "INSERT INTO llm_cache (cache_key, content_type, body, input_tokens, output_tokens, \
             created_at, expires_at) VALUES ($1, $2, $3, $4, $5, $6, $7) \
             ON CONFLICT (cache_key) DO UPDATE SET content_type = excluded.content_type, \
             body = excluded.body, input_tokens = excluded.input_tokens, \
             output_tokens = excluded.output_tokens, created_at = excluded.created_at, \
             expires_at = excluded.expires_at",
            &vals![
                &self.key,
                &self.content_type,
                STANDARD.encode(&self.body),
                count(usage.input),
                count(usage.output),
                now,
                now + self.seconds
            ],
        )?;
        Ok(())
    }
}
