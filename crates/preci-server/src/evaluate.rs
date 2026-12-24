//! Decides and posts `preci/verified` for one commit.
//!
//! [`evaluate`] reads every fact again each time, so it can run at any moment, twice in a row or
//! twice at once. [`sweep`] makes up for webhooks that never arrived.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use preci_attest::bundle::BundlePayload;
use preci_attest::dsse::Envelope;
use preci_attest::keys::PublicKey;
use preci_attest::statement::open_run;
use preci_core::config::{Config, HostedJob, OrgRef, parse_config};
use preci_core::policy::{Effective, PolicySet, Stage, effective};
use preci_core::repo_name::RepoName;
use preci_core::report::{GuardFlag, GuardRule};
use preci_guard::{Changed, GuardConfig};

use crate::app::PullRequest;
use crate::bundles;
use crate::decide::proof::{self, Evidence};
use crate::decide::{self, Decision, Facts, HostedRun, decide};
use crate::dispatch::{self, NotStarted, Started};
use crate::forge::{self, Forge, ForgeError, Kind};
use crate::github::{ChangedFile, CheckRun, CheckState};
use crate::identity::{accounts_of, counting};
use crate::intake::{Accepted, newest_for};
use crate::jobs::Job;
use crate::llm_proxy;
use crate::overrides::{self, Answer};
use crate::savings::{self, HeadOutcome, RanJob, RanWhy};
use crate::store::Store;
use crate::{App, hosts, settings, vals};

const REPO_CONFIG: &str = ".preci.yml";
/// A commit that waits for nothing but a person is looked at again by one sweep in this many. The
/// others are looked at by each. Eleven sweeps make up for a lost webhook within the hour. GitHub
/// allows an installation about 5000 requests an hour.
const SETTLED_EVERY: i64 = 11;
const SWEEP_SECONDS: i64 = 300;
/// After a push to the default branch at most this many waiting commits are looked at again, and not
/// more than once in this time. The sweeps find the others within the hour.
const WAITING_AT_ONCE: i64 = 50;
const WAITING_SECONDS: i64 = 600;
/// How long a started spot check is waited for. GitHub ends a run after 35 days at the latest.
const SPOT_SECONDS: i64 = 35 * 24 * 3600;
/// A result may arrive this long before the server first sees its PR.
const EARLY_SECONDS: i64 = 3600;

/// Decides what `preci/verified` says for `sha` and posts it if it changed.
///
/// Any error leaves the check as it is, and the job runs again later.
pub fn evaluate(app: &App, repo: &str, sha: &str) -> Result<()> {
    let name = RepoName::parse(repo).with_context(|| format!("`{repo}` isn't a repo name"))?;
    let repo = name.to_string();
    let latest = published(app, None)?;
    let stage = latest.as_ref().map(|latest| stage_of(latest, &name));
    let known = head(app, &repo, sha)?;
    if matches!(stage, None | Some(Ok(Stage::Draft))) && known.is_none() {
        return Ok(());
    }
    let forge = match forge::for_repo(app, &name) {
        Ok(forge) => forge,
        // There is nowhere to post to.
        Err(error @ (ForgeError::NotRegistered | ForgeError::NotInstalled)) => {
            not_looked_up(app, &name, &error);
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let forge = forge.as_ref();

    // Before anything about the PR: closing it or pushing again must not end a spot check.
    let started = settle(app, forge, &repo, sha)?;

    let prs = forge.open_prs_for(sha)?;
    if prs.is_empty() {
        // Perhaps a result came before its PR, or before the push. The webhook or the next sweep
        // brings the PR.
        close(app, &repo, sha)?;
        // A push to the default branch is such a commit. What waits may wait for just that.
        if !waiting(app, &repo)?.is_empty() {
            default_moved(app, &repo, &forge.default_branch()?.sha)?;
        }
        return Ok(());
    }

    let (Some(latest), Some(stage)) = (latest, stage) else {
        // The key of every policy was revoked. What passed under them no longer counts.
        let decision = Decision::ActionRequired {
            why: "This server has no valid org policy. An admin has to publish one signed with a registered key.".into(),
            next: release_command(forge.kind()).into(),
        };
        return post(app, forge, &repo, sha, Stage::Enforce, &decision);
    };

    // Who may sign policy is read from the default branch as it is now, never from the PR.
    let default = forge.default_branch()?;
    default_moved(app, &repo, &default.sha)?;
    let org = match readable(forge.file(REPO_CONFIG, &default.sha))? {
        Ok(None) => return Ok(()),
        Ok(Some(text)) => match parse_config(&text) {
            Ok(Config { org: None, .. }) => return Ok(()),
            Ok(Config { org: Some(org), .. }) => Ok(org),
            Err(_) if !text.lines().any(|line| line.starts_with("org:")) => return Ok(()),
            Err(error) => Err(error.to_string()),
        },
        Err(why) => Err(why),
    };
    let judged = Judge {
        app,
        forge,
        name: &name,
        repo: &repo,
        sha,
        prs: &prs,
        latest: &latest,
        default_sha: &default.sha,
        default_name: &default.name,
    };
    let (stage, decision, outcome, version) = match judged.judge(org, stage, started)? {
        Verdict::Nothing => return Ok(()),
        Verdict::Decided {
            stage,
            decision,
            outcome,
            version,
        } => (stage, decision, outcome, version),
    };
    post(app, forge, &repo, sha, stage, &decision)?;
    if let (Stage::Enforce, Decision::Success { .. }) = (stage, &decision) {
        app.store.exec(
            "INSERT INTO passes (repo, sha, tip, bundle_version) VALUES ($1, $2, $3, $4) \
             ON CONFLICT DO NOTHING",
            &vals![&repo, sha, &default.sha, i64::try_from(version)?],
        )?;
    }
    if let Some(outcome) = outcome {
        savings::record(app, &repo, sha, &outcome)?;
    }
    Ok(())
}

/// The open commits that a person has to do something about, the newest first.
fn waiting(app: &App, repo: &str) -> Result<Vec<String>> {
    let rows = app.store.query(
        "SELECT sha FROM heads WHERE repo = $1 AND decision = 'action_required' \
         AND closed_at IS NULL ORDER BY first_seen_at DESC, sha LIMIT $2",
        &vals![repo, WAITING_AT_ONCE],
    )?;
    rows.iter().map(|row| Ok(row.text("sha")?.into())).collect()
}

/// Queues what is [`waiting`] when the default branch is at another commit than before.
fn default_moved(app: &App, repo: &str, tip: &str) -> Result<()> {
    let store = app.store.as_ref();
    let key = format!("tip:{repo}");
    let last = settings::get(store, &key)?.unwrap_or_default();
    let (last_tip, last_time) = last.split_once(' ').unwrap_or_default();
    if last_tip == tip {
        return Ok(());
    }
    let now = app.clock.now();
    // A round that is still to come sees this commit too.
    let at = match last_time.parse::<i64>() {
        Ok(last) if last > now => last,
        Ok(last) => now.max(last + WAITING_SECONDS),
        Err(_) => now,
    };
    settings::set(store, &key, &format!("{tip} {at}"))?;
    for sha in waiting(app, repo)? {
        queue_unless_failing(app, repo, &sha, at)?;
    }
    Ok(())
}

/// The command that releases the org policy again. The policy repo is on GitHub, so it is of no use
/// in a repo elsewhere.
fn release_command(forge: Kind) -> &'static str {
    match forge {
        Kind::Github => "gh workflow run release.yml",
        Kind::Gitlab | Kind::Bitbucket => "",
    }
}

fn not_looked_up(app: &App, repo: &RepoName, error: &ForgeError) {
    match forge::find(app, repo) {
        Ok(_) => tracing::info!(%repo, "not evaluated: {error}"),
        Err(no) => tracing::warn!(%repo, "not evaluated: {} {}", no.what, no.next),
    }
}

/// Queues an evaluation of every open PR head, in each repo seen so far. This also finds heads that
/// no webhook told about. Deletes old reports of build hosts first, which needs no forge.
pub fn sweep(app: &App) -> Result<()> {
    crate::hosts::forget_reports(app.store.as_ref(), app.clock.now())?;
    let latest = published(app, None)?;
    let recently = app.clock.now() - 2 * SWEEP_SECONDS;
    let revoked = app.store.query(
        "SELECT public_key FROM bundle_keys WHERE revoked_at > $1",
        &vals![recently],
    )?;
    let new_policy = !revoked.is_empty()
        || latest
            .as_ref()
            .is_none_or(|latest| latest.published_at > recently);
    let mut failed = None;
    // Every repo of a host shares its limit, and the hosts have nothing to do with each other.
    let mut limited = BTreeMap::new();
    let mut reached = false;
    for row in app.store.query(
        "SELECT repo FROM heads UNION SELECT repo FROM attestations ORDER BY repo",
        &[],
    )? {
        let repo = row.text("repo")?;
        let host = repo.split('/').next().unwrap_or_default().to_string();
        if limited.contains_key(&host) {
            continue;
        }
        match sweep_repo(app, repo, latest.as_ref(), new_policy) {
            Ok(asked) => reached |= asked,
            Err(error) if matches!(error.downcast_ref(), Some(ForgeError::RateLimited { .. })) => {
                tracing::warn!(repo, "the rest of {host} isn't swept: {error:#}");
                limited.insert(host, error);
            }
            Err(error) => {
                tracing::warn!(repo, "not swept: {error:#}");
                failed.get_or_insert(error.context(format!("sweeping {repo}")));
            }
        }
    }
    // Waiting for one host would hold up the others. The next sweep asks it again.
    if let Some(error) = limited.into_values().next().filter(|_| !reached) {
        return Err(error);
    }
    failed.map_or(Ok(()), Err)
}

/// Whether the forge was asked.
fn sweep_repo(app: &App, repo: &str, latest: Option<&Published>, new_policy: bool) -> Result<bool> {
    let name = RepoName::parse(repo).with_context(|| format!("`{repo}` isn't a repo name"))?;
    if latest.is_some_and(|latest| matches!(stage_of(latest, &name), Ok(Stage::Draft))) {
        return Ok(false);
    }
    let forge = match forge::for_repo(app, &name) {
        Ok(forge) => forge,
        Err(ForgeError::NotRegistered | ForgeError::NotInstalled) => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let open: BTreeSet<String> = forge
        .open_prs()?
        .into_iter()
        .map(|pr| pr.head_sha)
        .collect();
    let mut settled = BTreeSet::new();
    for row in app.store.query(
        "SELECT sha, decision, closed_at FROM heads WHERE repo = $1",
        &vals![repo],
    )? {
        let sha = row.text("sha")?;
        if !open.contains(sha) {
            if row.opt_int("closed_at")?.is_none() {
                close(app, repo, sha)?;
            }
        } else if row.opt_int("closed_at")?.is_none()
            && matches!(
                row.opt_text("decision")?,
                Some("success" | "failure" | "action_required")
            )
        {
            settled.insert(sha.to_string());
        }
    }
    // Every turn since the last sweep of this repo, so that a late or failed one skips no commit.
    let key = format!("swept:{repo}");
    let turn = app.clock.now().div_euclid(SWEEP_SECONDS);
    let last = settings::get(app.store.as_ref(), &key)?.and_then(|last| last.parse::<i64>().ok());
    let turns = (turn - last.unwrap_or(turn - SETTLED_EVERY)).clamp(1, SETTLED_EVERY);
    // The spot checks of commits that no PR has any more.
    let mut all = open.clone();
    for row in app.store.query(
        "SELECT DISTINCT sha FROM hosted_runs WHERE repo = $1 AND why = $2 \
         AND finished_at IS NULL AND created_at > $3",
        &vals![
            repo,
            dispatch::why_text(RanWhy::SpotCheck),
            app.clock.now() - SPOT_SECONDS
        ],
    )? {
        let sha = row.text("sha")?.to_string();
        if !open.contains(&sha) {
            settled.insert(sha.clone());
            all.insert(sha);
        }
    }
    for sha in all {
        let slot = sha.bytes().map(i64::from).sum::<i64>();
        if settled.contains(&sha) && !new_policy && (turn + slot) % SETTLED_EVERY >= turns {
            continue;
        }
        queue_unless_failing(app, repo, &sha, app.clock.now())?;
    }
    settings::set(app.store.as_ref(), &key, &turn.to_string())?;
    Ok(true)
}

/// Queues an evaluation for `at`. One that waits after a failed try is left alone: a push would forget
/// how often it failed, so it would never be reported as failed.
fn queue_unless_failing(app: &App, repo: &str, sha: &str, at: i64) -> Result<()> {
    let job = Job::Evaluate {
        repo: repo.into(),
        sha: sha.into(),
    };
    let failing = app.store.query(
        "SELECT id FROM jobs WHERE job = $1 AND state = 'pending' AND last_error IS NOT NULL",
        &vals![serde_json::to_string(&job)?],
    )?;
    if !failing.is_empty() {
        return Ok(());
    }
    app.jobs.push(app.store.as_ref(), job, at)
}

// ---- policy -----------------------------------------------------------------

/// A bundle, when it was published here, and the registered keys that signed it.
struct Published {
    payload: BundlePayload,
    signers: Vec<String>,
    published_at: i64,
}

/// Bundle `version`, or the newest one. `None` also when the key that signed it was revoked.
fn published(app: &App, version: Option<u64>) -> Result<Option<Published>> {
    let found = match version {
        Some(version) => bundles::version(app, version)?,
        None => bundles::latest(app)?,
    };
    let Some(bundles::Published { payload, signers }) = found else {
        return Ok(None);
    };
    let rows = app.store.query(
        "SELECT published_at FROM bundles WHERE version = $1",
        &vals![i64::try_from(payload.version)?],
    )?;
    let row = rows.first().context("the bundle is gone")?;
    Ok(Some(Published {
        signers,
        published_at: row.int("published_at")?,
        payload,
    }))
}

impl Published {
    /// Whether a key that the repo names signed this. A leaked or retired key ends here.
    fn is_trusted_by(&self, org: &OrgRef) -> bool {
        let read = |key: &String| PublicKey::parse(key).ok().map(|key| key.to_string());
        let trusted: BTreeSet<String> = org.bundle_keys.iter().filter_map(read).collect();
        self.signers
            .iter()
            .filter_map(read)
            .any(|signer| trusted.contains(&signer))
    }

    fn set(&self) -> Result<PolicySet> {
        PolicySet::from_files(&self.payload.files).map_err(|error| anyhow!("{error}"))
    }
}

/// The rollout stage. `.preci.yml` can't set it, so an empty one does.
fn stage_of(bundle: &Published, repo: &RepoName) -> Result<Stage> {
    let nothing = parse_config("version: 1")?;
    let approved = effective(&bundle.set()?, repo, &nothing).map_err(|error| anyhow!("{error}"))?;
    Ok(approved.stage)
}

// ---- the facts --------------------------------------------------------------

struct Judge<'a> {
    app: &'a App,
    forge: &'a dyn Forge,
    name: &'a RepoName,
    repo: &'a str,
    sha: &'a str,
    /// Open PRs with this head; at least one.
    prs: &'a [PullRequest],
    latest: &'a Published,
    default_sha: &'a str,
    default_name: &'a str,
}

enum Verdict {
    Nothing,
    Decided {
        stage: Stage,
        decision: Decision,
        outcome: Option<HeadOutcome>,
        /// Of the policy it was judged by.
        version: u64,
    },
}

impl Judge<'_> {
    fn judge(
        &self,
        org: std::result::Result<OrgRef, String>,
        stage: Result<Stage>,
        started: Option<Vec<Started>>,
    ) -> Result<Verdict> {
        let (app, sha) = (self.app, self.sha);
        // Until the stage is known for sure, the strict one holds.
        let stuck = |why: String, next: &str| {
            self.see()?;
            Ok(Verdict::Decided {
                stage: Stage::Enforce,
                decision: Decision::ActionRequired {
                    why,
                    next: next.into(),
                },
                outcome: None,
                version: self.latest.payload.version,
            })
        };
        let org = match org {
            Ok(org) => org,
            Err(error) => {
                return stuck(
                    format!("On the default branch, {}", plain(&error)),
                    "preci doctor",
                );
            }
        };
        let untrusted = |bundle: &Published| {
            format!(
                "Org policy version {} isn't signed with a key that .preci.yml on the default branch lists under org.bundle_keys. An admin has to add the new key there, or publish a policy signed with a listed key.",
                bundle.payload.version
            )
        };
        if !self.latest.is_trusted_by(&org) {
            return stuck(untrusted(self.latest), "preci doctor");
        }
        let stage = match stage {
            Ok(Stage::Draft) => return Ok(Verdict::Nothing),
            Ok(stage) => stage,
            Err(error) => {
                return stuck(
                    format!(
                        "The org policy can't be used: {}",
                        plain(&error.to_string())
                    ),
                    "preci policy check",
                );
            }
        };
        if self.prs.iter().all(|pr| pr.fork_hidden) {
            return stuck(
                "preci can't read the fork that this PR comes from: it was deleted, or it is private. Push the branch to this repo and open the PR from there, or let the account that preci uses read the fork.".into(),
                "preci doctor",
            );
        }
        let head = self.see()?;

        // The checks come from the policy and from `.preci.yml` on the default branch as it is now.
        // The PR chooses where it leaves that branch, so an older version proves nothing.
        let passed = passed(app, self.repo, sha)?;
        let compared = match self.forge.compare(self.default_sha, sha) {
            Ok(compared) => compared,
            Err(ForgeError::NotFound) => {
                return stuck(
                    format!(
                        "This branch and {} have no commit in common, so nothing says what this PR changes. Merge {0} into it.",
                        self.default_name
                    ),
                    &self.update("--allow-unrelated-histories "),
                );
            }
            Err(error) => return Err(error.into()),
        };
        let fork_point = compared.merge_base.clone();
        let mut tip = self.default_sha;
        let mut on_tip = Err(ForgeError::NotFound);
        if let Some(passed) = &passed {
            tip = &passed.tip;
            on_tip = self.forge.file(REPO_CONFIG, tip);
        }
        if on_tip == Err(ForgeError::NotFound) {
            tip = self.default_sha;
            on_tip = self.forge.file(REPO_CONFIG, tip);
        }
        let on_tip = match readable(on_tip)? {
            Ok(on_tip) => on_tip,
            Err(why) => {
                return stuck(
                    format!("On the default branch, {}", plain(&why)),
                    "preci doctor",
                );
            }
        };
        let on_head = match readable(self.forge.file(REPO_CONFIG, sha))? {
            Ok(on_head) => on_head,
            Err(why) => {
                return stuck(
                    format!("In this commit, {}. Fix the file and push.", plain(&why)),
                    "preci doctor",
                );
            }
        };
        let changes_config = on_head != on_tip;
        if tip == self.default_sha && !same_checks(on_head.as_deref(), on_tip.as_deref()) {
            // A file that can't be read there isn't the one on the default branch.
            let at_fork = readable(self.forge.file(REPO_CONFIG, &fork_point))?;
            if !at_fork.is_ok_and(|text| same_checks(text.as_deref(), on_tip.as_deref())) {
                return stuck(
                    format!(
                        ".preci.yml on {} changed after this branch left it, so this commit doesn't have the approved checks. Update this branch.",
                        self.default_name
                    ),
                    &self.update(""),
                );
            }
        }
        let approved = match parse_config(on_tip.as_deref().unwrap_or("version: 1")) {
            Ok(config) => config,
            Err(error) => {
                return stuck(
                    format!("On the default branch, {}", plain(&error.to_string())),
                    "preci doctor",
                );
            }
        };

        let mut attestation = newest_for(app, self.repo, sha)?;
        let mut bundle = None;
        if let Some(a) = &attestation {
            // The policy that the run names, which may be newer than the one its nonce names.
            let version = a.statement.predicate.bundle_version;
            let Some(used) = published(app, Some(version))? else {
                return stuck(
                    format!(
                        "Org policy version {version}, which the local run used, is no longer valid: its signing key was revoked."
                    ),
                    "preci verify",
                );
            };
            if !used.is_trusted_by(&org) {
                return stuck(untrusted(&used), "preci verify");
            }
            // A commit that passed under this policy stays passed. Otherwise an older one counts only
            // where the result was made for this PR, or results could be kept for later.
            let passed = passed
                .as_ref()
                .is_some_and(|passed| passed.version == version);
            let expired = used.payload.expires_at <= app.clock.now();
            let kept = version < self.latest.payload.version
                && head.first_seen > a.received_at + EARLY_SECONDS;
            let draft = matches!(stage_of(&used, self.name), Ok(Stage::Draft));
            if !draft && !passed && (expired || kept) {
                let current = self.latest.payload.expires_at > app.clock.now();
                return stuck(
                    format!(
                        "The local run used org policy version {version}, which {}.{}",
                        if expired {
                            "has expired"
                        } else {
                            "is no longer the newest, before this PR was opened"
                        },
                        if current {
                            ""
                        } else {
                            " An admin has to run the release workflow of the policy repo first."
                        }
                    ),
                    if current {
                        "preci verify"
                    } else {
                        release_command(self.forge.kind())
                    },
                );
            }
            if draft {
                // Made before the policy was in use, so it doesn't speak for these checks.
                attestation = None;
            } else {
                bundle = Some(used);
            }
        }
        if bundle.is_none() && head.decision.as_deref() == Some("success") {
            // Hosted CI passed what was asked then. A newer policy doesn't take that back.
            bundle = published_before(app, head.decided_at.unwrap_or_default())?
                .filter(|then| then.is_trusted_by(&org))
                .filter(|then| !matches!(stage_of(then, self.name), Ok(Stage::Draft)));
        }
        let bundle = match &bundle {
            Some(bundle) => bundle,
            None if self.latest.payload.expires_at <= app.clock.now() => {
                return stuck(
                    format!(
                        "Org policy version {} has expired. An admin has to run the release workflow of the policy repo.",
                        self.latest.payload.version
                    ),
                    release_command(self.forge.kind()),
                );
            }
            None => self.latest,
        };
        let policy = match self.approved(bundle, &approved)? {
            Ok(policy) => policy,
            Err(why) => {
                return stuck(
                    format!("The approved checks can't be worked out: {}", plain(&why)),
                    "preci doctor",
                );
            }
        };

        let passed_from = match (&passed, &attestation) {
            (Some(passed), Some(a))
                if passed.tip != self.default_sha
                    && a.statement.predicate.base_commit != fork_point =>
            {
                match self.forge.compare(&passed.tip, sha) {
                    Ok(then) => Some(then.merge_base),
                    Err(ForgeError::NotFound) => None,
                    Err(error) => return Err(error.into()),
                }
            }
            _ => None,
        };

        let version = bundle.payload.version;
        let started = match started {
            _ if stage != Stage::Enforce => Vec::new(),
            Some(started) => started,
            None => dispatch::started(app, self.forge, self.repo, sha)?,
        };
        let runs: Vec<HostedRun> = match stage {
            Stage::Enforce => started.iter().map(|s| s.run.clone()).collect(),
            _ => dispatch::shadows(app, self.forge, self.repo, sha, &policy.config.hosted)?,
        };
        let limits = self.latest.set()?.org;
        let evidence = self.evidence(&policy, attestation.as_ref(), compared.files.as_deref())?;
        let mut facts = Facts {
            forge: self.forge.kind(),
            head: sha.into(),
            now: app.clock.now(),
            first_seen: head.first_seen,
            stage,
            fallback_after: i64::from(limits.fallback_after_minutes) * 60,
            expected_hash: policy.hash(),
            tree: self.forge.commit_tree(sha)?,
            fork_point: fork_point.clone(),
            passed_from,
            policy,
            device_active: match &attestation {
                Some(a) => counts(app, &a.device_id)?,
                None => false,
            },
            attestation,
            evidence,
            runs,
            changed_workflows: BTreeSet::new(),
            changed_includes: BTreeSet::new(),
            hidden_workflows: BTreeMap::new(),
            behind: None,
            outdated: BTreeSet::new(),
            found: Vec::new(),
            no_owners: false,
            overridden: false,
            approval_missing: String::new(),
            from_fork: self.prs.iter().all(|pr| pr.from_fork),
            spot: false,
            changes_config,
        };
        if stage == Stage::Enforce && decide::trusted(&facts) {
            facts.spot = self.spot(&facts, head.spot, limits.spot_check_percent)?;
        }
        let main = match tip == self.default_sha && fork_point != tip {
            true => self.main_changes(&fork_point)?,
            // This commit has all of it, or it passed before the default branch moved.
            false => Some(Vec::new()),
        };
        let own = compared.files.as_deref();
        self.compare_workflows(&mut facts, tip, own, main.as_deref())?;
        facts.found = self.guard(&facts.policy, own, &fork_point)?;
        match main {
            Some(main) => facts.outdated = self.outdated(&facts.policy, &main)?,
            None => facts.found.push(self.cut_off()),
        }
        if !facts.outdated.is_empty() {
            facts.behind = Some(self.update(""));
        }
        let files = decide::needs_owner(&facts);
        if !files.is_empty() {
            // The check counts for every PR of this commit. If one approval were enough, an owner
            // could approve their own change in a PR that somebody else opened for it.
            facts.overridden = !self.prs.is_empty();
            for pr in self.prs {
                let answer = overrides::check(app, self.repo, pr, &files)?;
                facts.no_owners = matches!(answer, Answer::NoOwners(_));
                if let Answer::Missing(why) | Answer::NoOwners(why) = answer {
                    facts.overridden = false;
                    facts.approval_missing = plain(&why);
                    break;
                }
            }
        }
        if facts.spot {
            self.note_claims(&facts, &approved, compared.files.as_deref())?;
        }
        if decide::picked_fork(&facts) && facts.overridden {
            finish_pick(app.store.as_ref(), self.repo, sha, app.clock.now())?;
        }

        let mut decision = decide(&facts);
        if let Decision::Waiting { dispatch, .. } = &decision {
            if dispatch.is_empty() && facts.attestation.is_none() {
                let deadline = facts.first_seen + facts.fallback_after;
                if deadline > facts.now {
                    self.evaluate_at(app.store.as_ref(), sha, deadline)?;
                }
            }
            let own = self.prs.iter().find(|pr| !pr.from_fork);
            if let (false, Some(pr)) = (dispatch.is_empty(), own) {
                let refused =
                    dispatch::start(app, self.forge, self.repo, sha, &pr.head_ref, dispatch)?;
                if let Some(refused) = not_started(self.forge.kind(), &refused, sha) {
                    decision = refused;
                }
            }
        }
        let outcome = outcome(&facts, &decision);
        Ok(Verdict::Decided {
            stage,
            decision,
            outcome,
            version,
        })
    }

    /// Looks up what a submission claims about build hosts, model calls and conditions.
    fn evidence(
        &self,
        policy: &Effective,
        attestation: Option<&Accepted>,
        files: Option<&[ChangedFile]>,
    ) -> Result<Evidence> {
        let mut evidence = Evidence::none(self.name.clone());
        let Some(a) = attestation else {
            return Ok(evidence);
        };
        match hosts::open_host_runs(self.app, a)? {
            Ok(runs) => evidence.host_runs = runs,
            Err(problem) => evidence.host_problem = Some(problem),
        }
        let on_hosts = evidence.host_runs.iter().map(|host| &host.statement);
        let checks = on_hosts
            .chain([&a.statement])
            .flat_map(|run| &run.predicate.checks);
        let runs: BTreeSet<String> = checks
            .filter_map(|check| check.eval.as_ref())
            .flat_map(|eval| eval.proxy_runs.iter().cloned())
            .collect();
        // One for the change and one for the base in each approved trial. More are never looked up, so
        // a submission that names more doesn't count.
        let evals = policy
            .config
            .checks
            .values()
            .filter_map(|def| def.eval.as_ref());
        let most: usize = evals.map(|eval| 2 * usize::from(eval.trials)).sum();
        let runs: Vec<String> = runs.into_iter().take(most).collect();
        evidence.receipts = llm_proxy::receipts(self.app, &runs)?;
        // A renamed file counts under both names, as it does for the laptop.
        let files: Option<Vec<String>> = files.map(|files| {
            let names = files.iter().map(|f| [Some(&f.path), f.old_path.as_ref()]);
            names.flatten().flatten().cloned().collect()
        });
        let branches: Vec<String> = self.prs.iter().map(|pr| pr.head_ref.clone()).collect();
        let needs = proof::needs(policy, self.name, files.as_deref(), &branches);
        evidence.needs = Arc::new(needs);
        Ok(evidence)
    }

    /// Notes the open PR, and returns the row.
    fn see(&self) -> Result<Head> {
        let pr = self
            .prs
            .iter()
            .find(|pr| !pr.from_fork)
            .unwrap_or(&self.prs[0]);
        self.app.store.exec(
            "INSERT INTO heads (repo, sha, pr, branch, author, first_seen_at) \
             VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (repo, sha) DO UPDATE SET \
             pr = excluded.pr, branch = excluded.branch, author = excluded.author, closed_at = NULL",
            &vals![
                self.repo,
                self.sha,
                i64::try_from(pr.number)?,
                &pr.head_ref,
                &pr.author,
                self.app.clock.now()
            ],
        )?;
        head(self.app, self.repo, self.sha)?.context("the commit's row is gone")
    }

    /// The approved checks under `bundle`, or why there are none.
    fn approved(
        &self,
        bundle: &Published,
        config: &Config,
    ) -> Result<std::result::Result<Effective, String>> {
        Ok(effective(&bundle.set()?, self.name, config).map_err(|error| error.to_string()))
    }

    /// Whether hosted CI re-runs everything. Drawn once per commit, after a result that counts. A PR
    /// that was picked stays picked until a check finished, whatever is pushed to it.
    fn spot(&self, facts: &Facts, drawn: Option<bool>, base: u8) -> Result<bool> {
        let Some(a) = &facts.attestation else {
            return Ok(drawn.unwrap_or(false));
        };
        let store = &self.app.store;
        store.exec(
            "INSERT INTO trusted_results (device_id, repo, sha) VALUES ($1, $2, $3) \
             ON CONFLICT DO NOTHING",
            &vals![&a.device_id, self.repo, self.sha],
        )?;
        if let Some(drawn) = drawn {
            return Ok(drawn);
        }
        let mut picked = false;
        for pr in self.prs {
            let waiting = store.query(
                "SELECT pr FROM spot_picks WHERE repo = $1 AND pr = $2 AND done_at IS NULL",
                &vals![self.repo, i64::try_from(pr.number)?],
            )?;
            picked |= !waiting.is_empty() && base > 0;
        }
        if !picked {
            let known = store.query(
                "SELECT COUNT(*) AS n FROM trusted_results WHERE device_id = $1",
                &vals![&a.device_id],
            )?;
            let known = known.first().context("a count has one row")?.int("n")?;
            // Without this commit.
            let earlier = u64::try_from(known - 1)?;
            let agent = a.statement.predicate.agent.is_some();
            picked = draw(decide::spot_rate(base, earlier, agent))?;
        }
        store.exec(
            "UPDATE heads SET spot_check = $1 WHERE repo = $2 AND sha = $3 AND spot_check IS NULL",
            &vals![picked, self.repo, self.sha],
        )?;
        let head = head(self.app, self.repo, self.sha)?;
        let picked = head.and_then(|head| head.spot).unwrap_or(picked);
        for pr in self.prs.iter().filter(|_| picked) {
            store.exec(
                "INSERT INTO spot_picks (repo, pr, sha, picked_at) VALUES ($1, $2, $3, $4) \
                 ON CONFLICT (repo, pr) DO UPDATE SET sha = excluded.sha, \
                 picked_at = excluded.picked_at, done_at = NULL",
                &vals![
                    self.repo,
                    i64::try_from(pr.number)?,
                    self.sha,
                    self.app.clock.now()
                ],
            )?;
        }
        Ok(picked)
    }

    /// The guard's rules that need only file names, so that they hold without a submission too, and
    /// whatever a submission says.
    fn guard(
        &self,
        policy: &Effective,
        files: Option<&[ChangedFile]>,
        fork_point: &str,
    ) -> Result<Vec<GuardFlag>> {
        let Some(files) = files else {
            return Ok(vec![self.cut_off()]);
        };
        let changes: Vec<Changed> = files.iter().cloned().map(named).collect();
        let mut config = GuardConfig::default();
        config.protected.extend(policy.protected.iter().cloned());
        let mut found = preci_guard::by_name(&changes, &config);
        for (file, section) in found.sections {
            let old = file.old_path.as_ref().unwrap_or(&file.path);
            let before = readable(self.forge.file(old, fork_point))?;
            let now = readable(self.forge.file(&file.path, self.sha))?;
            let same = match (before, now) {
                (Ok(before), Ok(now)) => !preci_guard::section_changed(
                    &before.unwrap_or_default(),
                    &now.unwrap_or_default(),
                    &section,
                ),
                // Nobody can tell.
                _ => false,
            };
            if !same {
                found.flags.push(GuardFlag {
                    rule: GuardRule::ProtectedFileEdited,
                    message: format!("{} is a protected file and was edited", file.path),
                    file: Some(file.path),
                    line: None,
                });
            }
        }
        Ok(found.flags)
    }

    fn cut_off(&self) -> GuardFlag {
        GuardFlag {
            rule: GuardRule::TestFileDeleted,
            file: None,
            line: None,
            message: format!(
                "too many files changed for {} to list them all",
                self.forge.kind().name()
            ),
        }
    }

    /// What the default branch changed after this one left it at `fork_point`. The author picks that
    /// commit, so what the PR changes says nothing about these files, and its list of changes doesn't
    /// show that they are old. `None` when the forge can't list them all.
    fn main_changes(&self, fork_point: &str) -> Result<Option<Vec<Changed>>> {
        let main = self.forge.compare(self.sha, self.default_sha)?;
        // With more than one common commit, both lists have to start from the same.
        let files = main.files.filter(|_| main.merge_base == fork_point);
        Ok(files.map(|files| files.into_iter().map(named).collect()))
    }

    /// The test files and protected files among `main` that this commit has in another version. An
    /// owner's approval doesn't help: they would have to know what the PR doesn't show.
    fn outdated(&self, policy: &Effective, main: &[Changed]) -> Result<BTreeSet<String>> {
        // What `.preci.yml` asks for is compared on its own.
        let main: Vec<Changed> = main
            .iter()
            .filter(|file| file.path != REPO_CONFIG)
            .cloned()
            .collect();
        let mut config = GuardConfig::default();
        config.protected.extend(policy.protected.iter().cloned());
        let found = preci_guard::by_name(&main, &config);
        let protected: BTreeSet<String> = found
            .flags
            .into_iter()
            .filter(|flag| flag.rule == GuardRule::ProtectedFileEdited)
            .filter_map(|flag| flag.file)
            .collect();
        let mut outdated = BTreeSet::new();
        for file in &main {
            let is_test = |path: &String| preci_guard::is_test(path);
            let counts = is_test(&file.path)
                || file.old_path.as_ref().is_some_and(is_test)
                || protected.contains(&file.path);
            if counts
                && self.forge.blob_sha(&file.path, self.default_sha)?
                    != self.forge.blob_sha(&file.path, self.sha)?
            {
                outdated.insert(file.path.clone());
            }
        }
        for (file, section) in found.sections {
            if outdated.contains(&file.path) {
                continue;
            }
            let there = readable(self.forge.file(&file.path, self.default_sha))?;
            let here = readable(self.forge.file(&file.path, self.sha))?;
            let same = matches!((there, here), (Ok(there), Ok(here)) if !preci_guard::section_changed(
                here.as_deref().unwrap_or_default(),
                there.as_deref().unwrap_or_default(),
                &section,
            ));
            if !same {
                outdated.insert(file.path);
            }
        }
        Ok(outdated)
    }

    /// The commands that bring the default branch into this one.
    fn update(&self, option: &str) -> String {
        let name = self.default_name;
        format!("git fetch origin && git merge {option}origin/{name}")
    }

    /// Finds what differs from `tip` in the workflows of needed jobs. `own` are the files that the
    /// PR changes and `main` those that the default branch changed meanwhile, if they are known.
    fn compare_workflows(
        &self,
        facts: &mut Facts,
        tip: &str,
        own: Option<&[ChangedFile]>,
        main: Option<&[Changed]>,
    ) -> Result<()> {
        let needed = decide::needed(facts);
        let files: BTreeSet<&str> = needed.iter().map(decide::workflow_of).collect();
        let changed = self.forge.changed_ci(&files, tip, self.sha)?;
        let by_pr = |path: &String| {
            own.is_none_or(|own| {
                own.iter()
                    .any(|file| file.path == *path || file.old_path.as_ref() == Some(path))
            })
        };
        let differs = !changed.files.is_empty();
        let by_main = |path: &String| {
            main.is_some_and(|main| {
                main.iter()
                    .any(|file| file.path == *path || file.old_path.as_ref() == Some(path))
            })
        };
        let old = changed.files.iter().any(by_main) || !changed.files.iter().any(by_pr);
        if differs && old && tip == self.default_sha {
            facts.behind = Some(self.update(""));
        }
        let named: BTreeSet<String> = changed
            .workflows
            .iter()
            .map(|file| decide::workflow_path(facts.forge, file))
            .collect();
        facts.changed_includes = &changed.files - &named;
        facts.changed_workflows = changed.workflows;
        facts.hidden_workflows = changed
            .hidden
            .into_iter()
            .map(|(file, why)| (file, plain(&why)))
            .collect();
        Ok(())
    }

    /// Writes down which hosted jobs each good result for this commit says pass. Jobs that a build
    /// host's result stands in for are left out: the developer wrote the code that ran there, so a
    /// failure must not suspend the host.
    fn note_claims(
        &self,
        facts: &Facts,
        config: &Config,
        files: Option<&[ChangedFile]>,
    ) -> Result<()> {
        let app = self.app;
        for claim in all_for(app, self.repo, self.sha)? {
            let version = claim.statement.predicate.bundle_version;
            let Some(bundle) = published(app, Some(version))? else {
                continue;
            };
            let Ok(policy) = self.approved(&bundle, config)? else {
                continue;
            };
            let claimed = Facts {
                evidence: self.evidence(&policy, Some(&claim), files)?,
                expected_hash: policy.hash(),
                policy,
                device_active: true,
                attestation: Some(claim.clone()),
                ..facts.clone()
            };
            if !decide::trusted(&claimed) {
                continue;
            }
            let mut legs = decide::vouched_for(&claimed);
            // The PR's own workflow may be what fails.
            legs.retain(|leg| {
                facts.changed_includes.is_empty()
                    && !facts.changed_workflows.contains(decide::workflow_of(leg))
            });
            app.store.exec(
                "INSERT INTO spot_claims (attestation, repo, sha, device_id, legs) \
                 VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
                &vals![
                    claim.id,
                    self.repo,
                    self.sha,
                    &claim.device_id,
                    serde_json::to_string(&legs)?
                ],
            )?;
        }
        Ok(())
    }

    fn evaluate_at(&self, store: &dyn Store, sha: &str, at: i64) -> Result<()> {
        let job = Job::Evaluate {
            repo: self.repo.into(),
            sha: sha.into(),
        };
        self.app.jobs.push(store, job, at)
    }
}

/// Compares finished spot checks of a commit with what devices claimed, once per run. A device that
/// claimed a pass for a job that failed is suspended. Returns the commit's runs if it read them.
fn settle(app: &App, forge: &dyn Forge, repo: &str, sha: &str) -> Result<Option<Vec<Started>>> {
    let waiting = app.store.query(
        "SELECT id FROM hosted_runs WHERE repo = $1 AND sha = $2 AND why = $3 \
         AND finished_at IS NULL LIMIT 1",
        &vals![repo, sha, dispatch::why_text(RanWhy::SpotCheck)],
    )?;
    if waiting.is_empty() {
        return Ok(None);
    }
    let started = dispatch::started(app, forge, repo, sha)?;
    for Started { row, run, settled } in &started {
        if *settled || !run.finished || run.why != RanWhy::SpotCheck {
            continue;
        }
        let ended = |leg: &HostedJob, how: &str| {
            dispatch::jobs_of(run)
                .any(|(of, job)| of == leg && job.conclusion.as_deref() == Some(how))
        };
        // Not `cancelled` or `timed_out`: those can be the runner's fault.
        let failed: Vec<_> = run
            .legs
            .iter()
            .filter(|leg| ended(leg, "failure"))
            .collect();
        let conclusive = !failed.is_empty() || run.legs.iter().all(|leg| ended(leg, "success"));
        let mut liars = BTreeMap::new();
        for claim in app.store.query(
            "SELECT device_id, legs FROM spot_claims WHERE repo = $1 AND sha = $2",
            &vals![repo, sha],
        )? {
            let covered: Vec<HostedJob> = serde_json::from_str(claim.text("legs")?)?;
            let wrong = failed
                .iter()
                .find(|leg| covered.iter().any(|own| decide::same_leg(own, leg)));
            if let Some(leg) = wrong {
                liars.insert(claim.text("device_id")?.to_string(), leg.name.clone());
            }
        }
        app.store.tx(&mut |tx| {
            let now = app.clock.now();
            if !dispatch::settle(tx, *row, now)? {
                return Ok(());
            }
            if conclusive {
                finish_pick(tx, repo, sha, now)?;
            }
            for (device, job) in &liars {
                let reason = format!(
                    "Its result said {job} passes, and hosted CI failed it: {repo} at {sha}"
                );
                suspend(app, tx, device, &reason, now)?;
            }
            Ok(())
        })?;
    }
    Ok(Some(started))
}

/// Ends the picks that wait for this commit's check.
fn finish_pick(store: &dyn Store, repo: &str, sha: &str, now: i64) -> Result<()> {
    store.exec(
        "UPDATE spot_picks SET done_at = $1 WHERE repo = $2 AND sha = $3 AND done_at IS NULL",
        &vals![now, repo, sha],
    )?;
    Ok(())
}

fn suspend(app: &App, tx: &dyn Store, device: &str, reason: &str, now: i64) -> Result<()> {
    let suspended = tx.exec(
        "UPDATE devices SET suspended_at = $1, suspended_reason = $2 \
         WHERE id = $3 AND suspended_at IS NULL",
        &vals![now, reason, device],
    )?;
    if suspended == 0 {
        return Ok(());
    }
    tracing::warn!(device, "device suspended: {reason}");
    // Every other result of this person stops counting too.
    queue_heads_of(app, tx, device, now)
}

/// Queues an evaluation of every open head that this device or another one of its owner sent a result
/// for, or ran a check for as a build host. For when their results start or stop counting.
pub(crate) fn queue_heads_of(app: &App, tx: &dyn Store, device: &str, now: i64) -> Result<()> {
    let person = accounts_of("(SELECT owner.user_id FROM devices AS owner WHERE owner.id = $1)");
    for row in tx.query(
        &format!(
            "SELECT heads.repo, heads.sha FROM heads JOIN attestations \
             ON attestations.repo = heads.repo AND attestations.sha = heads.sha \
             JOIN devices ON devices.id = attestations.device_id \
             WHERE devices.user_id IN ({person}) AND heads.closed_at IS NULL \
             UNION SELECT heads.repo, heads.sha FROM heads JOIN host_jobs \
             ON host_jobs.repo = heads.repo AND host_jobs.sha = heads.sha \
             JOIN devices ON devices.id = host_jobs.host_id \
             WHERE devices.user_id IN ({person}) AND host_jobs.used_by IS NOT NULL \
             AND heads.closed_at IS NULL"
        ),
        &vals![device],
    )? {
        let job = Job::Evaluate {
            repo: row.text("repo")?.into(),
            sha: row.text("sha")?.into(),
        };
        app.jobs.push(tx, job, now)?;
    }
    Ok(())
}

/// The newest policy that was published by `then`.
fn published_before(app: &App, then: i64) -> Result<Option<Published>> {
    let rows = app.store.query(
        "SELECT version FROM bundles WHERE published_at <= $1 ORDER BY version DESC LIMIT 1",
        &vals![then],
    )?;
    match rows.first() {
        Some(row) => published(app, Some(u64::try_from(row.int("version")?)?)),
        None => Ok(None),
    }
}

/// Whether the device's results count now. A login that ran out doesn't matter: intake checked it
/// when the result came in.
fn counts(app: &App, device: &str) -> Result<bool> {
    let rows = app.store.query(
        &format!(
            "SELECT id FROM devices WHERE id = $1 AND {}",
            counting("devices")
        ),
        &vals![device],
    )?;
    Ok(!rows.is_empty())
}

/// Every accepted result for a commit.
fn all_for(app: &App, repo: &str, sha: &str) -> Result<Vec<Accepted>> {
    app.store
        .query(
            "SELECT attestations.id, attestations.device_id, attestations.received_at, \
             attestations.envelope, devices.public_key \
             FROM attestations JOIN devices ON devices.id = attestations.device_id \
             WHERE attestations.repo = $1 AND attestations.sha = $2 ORDER BY attestations.id",
            &vals![repo, sha],
        )?
        .iter()
        .map(|row| {
            let envelope: Envelope = serde_json::from_str(row.text("envelope")?)?;
            let key = PublicKey::parse(row.text("public_key")?)?;
            Ok(Accepted {
                id: row.int("id")?,
                device_id: row.text("device_id")?.to_string(),
                received_at: row.int("received_at")?,
                statement: open_run(&envelope, &key).context("a stored result is damaged")?,
            })
        })
        .collect()
}

/// True in `percent` of 100 calls.
fn draw(percent: u8) -> Result<bool> {
    let mut bytes = [0; 8];
    getrandom::fill(&mut bytes).map_err(|error| anyhow!("no random numbers: {error}"))?;
    Ok(u64::from_le_bytes(bytes) % 100 < u64::from(percent))
}

fn not_started(forge: Kind, refused: &[NotStarted], sha: &str) -> Option<Decision> {
    let (why, next) = match refused.first()? {
        NotStarted::Refused { workflow, why } => {
            let said = plain(why.trim_end_matches('.'));
            match forge {
                Kind::Github => (
                    format!(
                        "GitHub didn't start the workflow {workflow}: {said}. It needs a workflow_dispatch trigger with the input preci_legs, on the default branch and on this one."
                    ),
                    "preci policy workflows".into(),
                ),
                Kind::Gitlab => (
                    format!("GitLab didn't start a pipeline for {workflow}: {said}."),
                    "glab ci lint".into(),
                ),
                Kind::Bitbucket => (
                    format!(
                        "Bitbucket didn't start a pipeline for {workflow}: {said}. bitbucket-pipelines.yml needs a custom pipeline named preci on this branch."
                    ),
                    String::new(),
                ),
            }
        }
        NotStarted::GaveUp {
            workflow,
            actors,
            bot,
        } => {
            let look = match bot {
                Some(bot) if !actors.is_empty() => format!(
                    "Runs that fit otherwise were started by {}, but preci only accepts runs started by {bot}. Check whether the GitHub App was renamed after it was registered with preci.",
                    plain(&actors.join(", "))
                ),
                _ => "No run could be told to be the right one. The preci-server log says why for each start.".into(),
            };
            (
                format!(
                    "preci started the workflow {workflow} {} times for this commit, but could not recognise any of the runs as its own, so it won't start it again. {look} An admin has to fix this. A new commit is then tried again.",
                    dispatch::MAX_UNRECOGNISED
                ),
                match forge {
                    Kind::Github => format!(
                        "gh run list --workflow {workflow} --commit {sha} --event workflow_dispatch"
                    ),
                    Kind::Gitlab => format!("glab ci list --sha {sha}"),
                    Kind::Bitbucket => String::new(),
                },
            )
        }
    };
    Some(Decision::ActionRequired { why, next })
}

/// What savings count for this commit. `None` while hosted jobs may still run for it.
pub fn outcome(facts: &Facts, decision: &Decision) -> Option<HeadOutcome> {
    if !matches!(
        decision,
        Decision::Success { .. } | Decision::Failure { .. }
    ) || facts.runs.iter().any(|run| !run.finished)
    {
        return None;
    }
    // Savings may be too low, never too high: jobs of a commit that didn't pass aren't saved.
    // Stage `report` compares results instead, so there it counts either way.
    let counted = decide::trusted(facts)
        && (matches!(decision, Decision::Success { .. }) || facts.stage == Stage::Report);
    // Hosted CI may have skipped a job that a condition skips, so that saves nothing.
    let covered = if counted {
        decide::ran_elsewhere(facts)
    } else {
        Vec::new()
    };
    let ran = facts.runs.iter().flat_map(|run| {
        dispatch::jobs_of(run).filter_map(|(leg, job)| {
            let how = job.conclusion.as_deref().unwrap_or_default();
            let compared = matches!(how, "success" | "failure" | "timed_out");
            // A cancelled job took minutes, but says nothing about whether results agree.
            (compared || (how != "skipped" && run.why != RanWhy::Shadow)).then(|| RanJob {
                job: leg.clone(),
                passed: how == "success",
                seconds: u32::try_from(dispatch::seconds(job)).unwrap_or(u32::MAX),
                why: run.why,
            })
        })
    });
    Some(HeadOutcome {
        stage: facts.stage,
        covered,
        ran: ran.collect(),
        hosted: facts.policy.config.hosted.clone(),
    })
}

// ---- the commit's row and its check -----------------------------------------

struct Head {
    first_seen: i64,
    check_run_id: Option<i64>,
    decision: Option<String>,
    detail: Option<String>,
    decided_at: Option<i64>,
    spot: Option<bool>,
}

fn head(app: &App, repo: &str, sha: &str) -> Result<Option<Head>> {
    let rows = app.store.query(
        "SELECT first_seen_at, check_run_id, decision, decision_detail, decided_at, spot_check \
         FROM heads WHERE repo = $1 AND sha = $2",
        &vals![repo, sha],
    )?;
    rows.first()
        .map(|row| {
            Ok(Head {
                first_seen: row.int("first_seen_at")?,
                check_run_id: row.opt_int("check_run_id")?,
                decision: row.opt_text("decision")?.map(Into::into),
                detail: row.opt_text("decision_detail")?.map(Into::into),
                decided_at: row.opt_int("decided_at")?,
                spot: row.opt_int("spot_check")?.map(|drawn| drawn != 0),
            })
        })
        .transpose()
}

/// The guard's view of a file that a forge lists.
fn named(file: ChangedFile) -> Changed {
    Changed {
        path: file.path,
        old_path: file.old_path,
        deleted: file.deleted,
    }
}

/// What a commit passed under.
struct Passed {
    tip: String,
    version: u64,
}

fn passed(app: &App, repo: &str, sha: &str) -> Result<Option<Passed>> {
    let rows = app.store.query(
        "SELECT tip, bundle_version FROM passes WHERE repo = $1 AND sha = $2",
        &vals![repo, sha],
    )?;
    rows.first()
        .map(|row| {
            Ok(Passed {
                tip: row.text("tip")?.into(),
                version: u64::try_from(row.int("bundle_version")?)?,
            })
        })
        .transpose()
}

/// A file, or why the forge's answer can't be used: too large, or not text. Asking again won't help
/// then. The outer error is for everything that may pass.
fn readable(
    file: crate::github::Result<Option<String>>,
) -> Result<std::result::Result<Option<String>, String>> {
    match file {
        Ok(text) => Ok(Ok(text)),
        Err(ForgeError::Other(why)) => Ok(Err(why)),
        Err(error) => Err(error.into()),
    }
}

/// Whether two versions of `.preci.yml` ask for the same. The `org` block doesn't matter: the one
/// on the default branch counts for every branch, at once.
fn same_checks(a: Option<&str>, b: Option<&str>) -> bool {
    let read = |text: Option<&str>| {
        let config = parse_config(text.unwrap_or("version: 1")).ok()?;
        Some(Config {
            org: None,
            ..config
        })
    };
    a == b || read(a).is_some_and(|a| read(b).is_some_and(|b| a == b))
}

fn close(app: &App, repo: &str, sha: &str) -> Result<()> {
    app.store.exec(
        "UPDATE heads SET closed_at = $1 WHERE repo = $2 AND sha = $3 AND closed_at IS NULL",
        &vals![app.clock.now(), repo, sha],
    )?;
    Ok(())
}

/// Posts the decision, unless the forge already shows it. That is asked, not assumed: a merge
/// depends on what the forge shows.
fn post(
    app: &App,
    forge: &dyn Forge,
    repo: &str,
    sha: &str,
    stage: Stage,
    decision: &Decision,
) -> Result<()> {
    let before = head(app, repo, sha)?.context("the commit's row is gone")?;
    let (state, title, text, next) = match decision {
        Decision::Waiting { why, .. } => (CheckState::InProgress, "Not verified yet", why, None),
        Decision::Success { summary } => (CheckState::Success, "Verified", summary, None),
        Decision::Failure { why, next } => (CheckState::Failure, "Not verified", why, Some(next)),
        Decision::ActionRequired { why, next } => (
            CheckState::ActionRequired,
            "Someone has to act",
            why,
            Some(next),
        ),
    };
    let next = next.filter(|next| !next.is_empty());
    let mut title = title.to_string();
    let mut text = text.clone();
    if stage == Stage::Report {
        title = format!("Report only: {}", title.to_lowercase());
        text.push_str("\nReport only: the org policy doesn't block anything yet.");
    }
    let detail = match next {
        Some(next) => format!("{text}\nNext, run: {next}"),
        None => text.clone(),
    };
    let mut summary = escape(&text);
    if let Some(next) = next {
        summary.push_str(&format!("\n\nNext, run `{next}`"));
    }
    if forge.kind() != Kind::Github {
        title = one_line(&title, &text, next.map(String::as_str));
    }
    let run = CheckRun {
        sha: sha.into(),
        state,
        title,
        summary,
        details_url: app.urls.public.clone(),
    };
    // 0 is what a forge without ids answered.
    let existing = before.check_run_id.filter(|id| *id != 0);
    let existing = existing.map(u64::try_from).transpose()?;
    if before.decision.as_deref() == Some(decision.word())
        && before.detail.as_deref() == Some(&detail)
        && forge.shows_check(existing, &run)?
    {
        return Ok(());
    }
    let id = forge.put_check(existing, &run)?;
    let id = i64::try_from(id)?;

    // Another evaluation may have posted since `before` was read, from newer or older facts.
    let now = app.clock.now();
    let kept = app.store.exec(
        "UPDATE heads SET check_run_id = $1, decision = $2, decision_detail = $3, \
         decided_at = CASE WHEN decision = $2 THEN decided_at ELSE $4 END \
         WHERE repo = $5 AND sha = $6 AND COALESCE(check_run_id, 0) = $7 \
         AND COALESCE(decision, '') = $8 AND COALESCE(decision_detail, '') = $9",
        &vals![
            id,
            decision.word(),
            &detail,
            now,
            repo,
            sha,
            before.check_run_id.unwrap_or(0),
            before.decision.unwrap_or_default(),
            before.detail.unwrap_or_default()
        ],
    )?;
    if kept == 0 {
        // GitHub counts the newest check run. Keep that one, and decide again from fresh facts.
        app.store.tx(&mut |tx| {
            tx.exec(
                "UPDATE heads SET decision = NULL, decision_detail = NULL, decided_at = NULL, \
                 check_run_id = CASE WHEN check_run_id > $1 THEN check_run_id ELSE $1 END \
                 WHERE repo = $2 AND sha = $3",
                &vals![id, repo, sha],
            )?;
            let job = Job::Evaluate {
                repo: repo.into(),
                sha: sha.into(),
            };
            app.jobs.push(tx, job, now)
        })?;
    }
    Ok(())
}

/// GitLab shows no more of a commit status than this.
const MAX_LINE: usize = 255;

/// GitLab and Bitbucket show one plain line, so what to do has to be in it.
fn one_line(title: &str, text: &str, next: Option<&str>) -> String {
    let next = next.map_or(String::new(), |next| format!(" Next, run: {next}"));
    let line = format!("{title}. {}", text.replace('\n', " "));
    let room = MAX_LINE.saturating_sub(next.chars().count());
    if line.chars().count() <= room {
        return line + &next;
    }
    let cut: String = line.chars().take(room.saturating_sub(1)).collect();
    format!("{}…{next}", cut.trim_end())
}

/// Text for a sentence of ours: errors written for the terminal quote names in backticks.
fn plain(text: &str) -> String {
    text.replace('`', "")
}

/// Names come from the repo, and GitHub reads the summary as Markdown.
fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' => escaped.push_str("\n\n"),
            // Keeps `@name` from notifying anyone.
            '@' => escaped.push_str("&#64;"),
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '\\' | '`' | '*' | '_' | '[' | ']' | '#' | '|' | '~' => {
                escaped.push('\\');
                escaped.push(c);
            }
            _ => escaped.push(c),
        }
    }
    escaped
}
