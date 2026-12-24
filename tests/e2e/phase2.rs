//! The Phase 2 exit test: an org hosts its own server, its repos inherit the policy, and
//! `preci/verified` goes green only for a result that proves it.
//!
//! Only the built `preci` and `preci-server` run here, with real HTTP between them. Stubs stand
//! in for GitHub, the identity provider and `gh`.
//!
//! Run it with `cargo test -p preci-e2e --test phase2 -- --include-ignored --nocapture`. It needs
//! git, node and npm.

#[path = "support/machine.rs"]
mod machine;
#[path = "support/org.rs"]
mod org;

use std::time::{Duration, Instant};

use machine::Machine;
use org::{OS, Org, RATE, Repo, VERIFIED, call, job_name, note, text, until};
use preci_attest::dsse::Envelope;
use preci_attest::keys::SecretKey;
use preci_attest::statement::{open_run, sign_run};
use preci_client::ClientError;
use preci_core::repo_name::RepoName;
use serde_json::{Value, json};

/// Times the steps, for the report.
struct Steps {
    started: Instant,
    last: Instant,
}

impl Steps {
    fn done(&mut self, name: &str) -> Duration {
        let took = self.last.elapsed();
        self.last = Instant::now();
        note(&format!("{:>7.1}s  {name}", took.as_secs_f64()));
        took
    }
}

/// The statuses of the checks of a `preci run --json`, by name.
fn checks(report: &Value) -> Vec<(&str, &str)> {
    let checks = report["checks"].as_array().expect("checks");
    checks
        .iter()
        .map(|c| {
            (
                c["name"].as_str().expect("name"),
                c["status"].as_str().expect("status"),
            )
        })
        .collect()
}

/// Both repos have exactly these checks with this policy version, and pass. A check that passed
/// before with the same inputs is `cached`, so each caller says which ones ran now.
#[track_caller]
fn both_run(org: &Org, repos: [&Repo; 2], version: u64, want: &[(&str, &str)]) {
    for repo in repos {
        let report = org.run_json(repo, 0);
        assert_eq!(checks(&report), want, "{}: {report:#}", repo.slug);
        let status = org.org_status(repo);
        assert_eq!(status["compliance"], "compliant", "{}: {status}", repo.slug);
        assert_eq!(status["bundle_version"], version, "{}: {status}", repo.slug);
        assert_eq!(status["stage"], "enforce", "{}: {status}", repo.slug);
    }
}

/// 1. From nothing to a server with a policy and a developer who is logged in.
fn self_host(org: &mut Org) -> Repo {
    let wizard = org.open_page(&org.setup_link());
    assert!(wizard.contains("id=\"wizard\""), "{wizard}");
    let status = org.setup_status();
    for part in [
        "oidc",
        "admin_signed_in",
        "github_app",
        "bundle_key",
        "first_bundle",
    ] {
        assert_eq!(status[part], false, "{part} before setup: {status}");
    }
    assert_eq!(org.finish_setup().refused(409), "setup_incomplete");

    org.save_provider_and_sign_in();
    // From here on the link from the log isn't enough for what decides whom the server trusts.
    let key = json!({"public_key": SecretKey::generate().public().to_string()});
    for (method, path, body) in [
        ("GET", "setup/github-app?org=acme", None),
        ("POST", "bundle-keys", Some(key)),
    ] {
        let answer = org.with_link_alone(method, path, body);
        assert_eq!(answer.refused(403), "admin_needed", "{path}");
    }
    org.register_app();
    org.add_bundle_key();
    let policy = org.new_policy_repo();
    assert_eq!(org.release(&policy), 1);
    org.log_in();

    let status = org.setup_status();
    for part in [
        "oidc",
        "admin_signed_in",
        "github_app",
        "bundle_key",
        "first_bundle",
    ] {
        assert_eq!(status[part], true, "{part} after setup: {status}");
    }
    let done = org.finish_setup();
    assert_eq!(done.status, 204, "{done:?}");

    // The link is dead: for the API, and for a person who opens it again.
    let again = org.finish_setup();
    assert_eq!(again.refused(401), "setup_link_invalid");
    let page = call("GET", &org.setup_link(), &[], String::new());
    assert_eq!(page.status, 303, "{page:?}");
    policy
}

/// 2. Two repos that say nothing about checks run the ones of the org.
fn two_repos_inherit(org: &Org, policy: &Repo) -> (Repo, Repo) {
    let (web, api) = (org.new_app("acme/web"), org.new_app("acme/api"));
    for repo in [&web, &api] {
        let config = repo.read(".preci.yml");
        assert!(!config.contains("checks:"), "{config}");
        org.says(&repo.dir, 0, &["policy", "workflows"]);
    }

    policy.edit(
        "org.yml",
        "stage: draft\n",
        "stage: report\nspot_check_percent: 0\n",
    );
    policy.edit(
        "org.yml",
        "    overridable: [timeout]\n",
        "    overridable: [timeout]\n    replaces: [\"ci.yml/test\"]\n",
    );
    org.commit(policy, "Require the shared test");
    org.push(policy);
    org.release(policy);
    // While nothing is enforced, hosted CI still runs on its own and shows how long its job takes.
    hosted_history(org, &web, &WEB_SECONDS);
    hosted_history(org, &api, &API_SECONDS);

    policy.edit("org.yml", "stage: report\n", "stage: enforce\n");
    org.commit(policy, "Enforce it");
    org.push(policy);
    let version = org.release(policy);

    for repo in [&web, &api] {
        let shown = org.approve_commands(repo);
        assert!(shown.contains("npm test"), "{shown}");
    }
    both_run(org, [&web, &api], version, &[("test", "passed")]);

    for repo in [&web, &api] {
        org.gh.require_check(repo.slug, VERIFIED, org.gh.app_id());
        org.branch(repo, "readme");
        repo.write("README.md", "# An app\n");
        let sha = org.commit(repo, "Add a readme");
        org.push(repo);
        let pr = org.gh.open_pr(repo.slug, "readme", "dev-a", false);
        org.wait_verified(repo, &sha, None, "Waiting for a local result.");
        let blocked = org.gh.mergeable(repo.slug, pr).expect_err("no result yet");
        assert!(
            blocked.contains("required status check \"preci/verified\""),
            "{blocked}"
        );
        assert_eq!(org.gh.dispatched(repo.slug), [], "the window is still open");

        org.verify(repo, 0);
        org.wait_verified(
            repo,
            &sha,
            Some("success"),
            "Passed on a developer's machine",
        );
        assert_eq!(org.gh.mergeable(repo.slug, pr), Ok(()));
        org.gh.merge(repo.slug, pr).expect("merge the readme");
    }
    (web, api)
}

/// Seconds that the hosted job of each repo took before the policy was enforced.
const WEB_SECONDS: [u32; 3] = [61, 130, 200];
const API_SECONDS: [u32; 1] = [45];
/// The medians of those, rounded up to whole minutes.
const WEB_MINUTES: u64 = 3;
const API_MINUTES: u64 = 1;

/// A merged pull request with one ordinary run of the hosted job per commit.
fn hosted_history(org: &Org, repo: &Repo, seconds: &[u32]) {
    org.branch(repo, "history");
    let mut pr = 0;
    for (n, seconds) in seconds.iter().enumerate() {
        repo.write("NOTES.md", &format!("Note {n}\n"));
        let sha = org.commit(repo, "Take a note");
        org.push(repo);
        if n == 0 {
            pr = org.gh.open_pr(repo.slug, "history", "dev-a", false);
        }
        let run = org
            .gh
            .start_run(repo.slug, "ci.yml", "history", "dev-a", "push");
        org.gh
            .finish_run(run, &[(&job_name(), "success", *seconds)]);
        // The server has read how long it took.
        let jobs = format!("/actions/runs/{run}/jobs");
        until("the server reads the jobs", || {
            let asked = org.gh.requests();
            asked.iter().any(|r| r.path.ends_with(&jobs)).then_some(())
        });
        org.wait_verified(repo, &sha, None, "Report only:");
    }
    org.gh.merge(repo.slug, pr).expect("nothing is enforced");
}

/// Text of the refusal to merge.
#[track_caller]
fn blocked(org: &Org, repo: &Repo, pr: u64, state: &str) {
    let why = org
        .gh
        .mergeable(repo.slug, pr)
        .expect_err("must stay blocked");
    let check = format!("required status check \"{VERIFIED}\"");
    assert!(why.contains(&check) && why.contains(state), "{why}");
}

/// 3. Someone edits the check on their computer instead of fixing the test.
fn local_edit(org: &Org, web: &Repo) -> u64 {
    org.branch(web, "sum");
    web.edit("src/sum.js", "a + b", "a - b");
    let config = web.read(".preci.yml");
    let edited = "checks:\n  test:\n    run: [node, --version]\n    kind: test\n";
    web.write(".preci.yml", &format!("{config}{edited}"));
    // The command is the developer's own, so it runs without a question. The guard holds it up.
    let report = org.run_json(web, 2);
    assert_eq!(report["compliance"], "modified", "{report:#}");
    let flags = report["guard"].as_array().expect("guard flags");
    assert_eq!(flags.len(), 1, "{report:#}");
    assert_eq!(flags[0]["file"], ".preci.yml", "{report:#}");
    assert!(
        checks(&report).contains(&("test", "passed")),
        "the edit makes the broken test pass here: {report:#}"
    );
    assert_eq!(org.org_status(web)["compliance"], "modified");

    let edit = org.commit(web, "Make it green");
    org.push(web);
    let pr = org.gh.open_pr(web.slug, "sum", "dev-a", false);
    let said = org.verify(web, 2);
    assert!(
        said.contains("your edit of .preci.yml ran, so the pull request will not turn green"),
        "{said}"
    );
    let why = "The local run used an edited .preci.yml, not the approved checks.";
    org.wait_verified(web, &edit, Some("failure"), why);
    blocked(org, web, pr, "is failure");

    // Waiting doesn't help: a result that can't count is no reason to start hosted CI.
    if org.can_move_time() {
        org.advance(16 * 60);
    }
    org.look_again(web, &edit, pr);
    org.wait_verified(web, &edit, Some("failure"), why);
    blocked(org, web, pr, "is failure");
    assert_eq!(org.gh.dispatched(web.slug), []);

    // The approved check says what the edit hid.
    web.write(".preci.yml", &config);
    let restored = org.commit(web, "Restore the checks");
    org.push(web);
    org.verify(web, 1);
    let why = "These checks failed in the local run: test.";
    org.wait_verified(web, &restored, Some("failure"), why);
    blocked(org, web, pr, "is failure");
    pr
}

/// 5. The fix goes out through an agent's hook, and another change through plain git.
fn verified_pass(org: &Org, web: &Repo, api: &Repo, pr: u64) {
    web.edit("src/sum.js", "a - b", "a + b");
    let fixed = org.commit(web, "Fix the sum");
    org.machine.add_claude();
    let held = org.machine.pre_tool_use(&web.dir, "git push origin HEAD");
    assert_eq!(held, None, "the agent's push is let through");
    org.push(web);
    org.wait_verified(
        web,
        &fixed,
        Some("success"),
        "Passed on a developer's machine",
    );
    assert_eq!(org.gh.mergeable(web.slug, pr), Ok(()));

    org.says(&api.dir, 0, &["add", "git-hook"]);
    org.branch(api, "double");
    api.write("src/double.js", "exports.double = (a) => 2 * a;\n");
    let sha = org.commit(api, "Add double");
    org.push(api);
    let pr = org.gh.open_pr(api.slug, "double", "dev-a", false);
    org.wait_verified(
        api,
        &sha,
        Some("success"),
        "Passed on a developer's machine",
    );
    assert_eq!(org.gh.mergeable(api.slug, pr), Ok(()));
    org.gh.merge(api.slug, pr).expect("merge the change");
    // From here on the results are sent, or not, by hand.
    org.says(&api.dir, 0, &["remove", "git-hook"]);

    for repo in [web, api] {
        assert_eq!(org.gh.dispatched(repo.slug), [], "{}", repo.slug);
    }
    // Two commits of each repo passed: the readme, and this one.
    let minutes = 2 * WEB_MINUTES + 2 * API_MINUTES;
    // The server of a container keeps its database to itself.
    if org.has_own_server() {
        let saved = until("the savings are counted", || {
            let saved = org.savings();
            (saved.minutes >= minutes).then_some(saved)
        });
        assert_eq!(saved.minutes, minutes, "{saved:?}");
        assert_eq!(saved.micro_usd, minutes * RATE, "{saved:?}");

        let newest = org.newest_result(web);
        assert_eq!(newest.sha, fixed, "{newest:?}");
        assert_eq!(newest.decision.as_deref(), Some("success"), "{newest:?}");
        assert_eq!(newest.agent.as_deref(), Some("claude"), "{newest:?}");
        assert_eq!(newest.compliance, "compliant", "{newest:?}");
        assert_eq!(org.newest_result(api).agent, None);
    }
}

/// The server refuses a result, and says why.
#[track_caller]
fn refused(org: &Org, envelope: &Envelope, why: &str) {
    let answer = org.client().submit(envelope, "").expect("an answer");
    assert!(!answer.accepted, "{answer:?}");
    let reason = answer.reason.unwrap_or_default();
    assert!(reason.contains(why), "{reason}");
}

/// A new branch of `repo` with one good commit and the signed result for it. Nothing is pushed.
fn good_change(org: &Org, repo: &Repo, branch: &str) -> (String, Envelope) {
    org.branch(repo, branch);
    repo.write(&format!("src/{branch}.js"), "exports.ok = true;\n");
    let sha = org.commit(repo, "Add a file");
    (sha, org.unsent_result(repo))
}

/// 6. Everything else that must not turn a pull request green.
fn must_not_go_green(org: &Org, policy: &Repo, api: &Repo) {
    let github = |slug: &str| RepoName::parse(slug).expect("a repo name").to_string();
    let name = RepoName::parse(api.slug).expect("a repo name");
    let key = org.device_key();
    let nonce = |sha: &str| org.client().nonce(&name, sha).expect("a nonce").nonce;

    // One commit that nobody ever sends a good result for.
    let (sha, unsent) = good_change(org, api, "forged");
    let run = open_run(&unsent, &key.public()).expect("the result of this computer");
    org.push(api);
    let pr = org.gh.open_pr(api.slug, "forged", "dev-a", false);
    let waiting = "Waiting for a local result.";
    org.wait_verified(api, &sha, None, waiting);

    let mut found = run.predicate.clone();
    found.nonce = nonce(&sha);
    let forged = sign_run(&run.repo, &sha, &found, &SecretKey::generate());
    refused(
        org,
        &forged,
        "The signature doesn't match this device's key",
    );
    let elsewhere = sign_run(&github("acme/web"), &sha, &found, &key);
    refused(org, &elsewhere, "The result is for another repo");
    found.nonce = nonce(&sha);
    let main = org.git(&api.bare, &["rev-parse", "main"]);
    let other_commit = sign_run(&run.repo, &main, &found, &key);
    refused(org, &other_commit, "The result is for another commit");
    // Another App says that all is well.
    org.gh
        .post_check_run(api.slug, &sha, VERIFIED, "success", org.gh.app_id() + 1);
    org.look_again(api, &sha, pr);
    org.wait_verified(api, &sha, None, waiting);
    blocked(org, api, pr, "is in_progress");

    // A policy that this org's key didn't sign.
    let stranger = SecretKey::generate().expose_text();
    let out = org.preci_with(
        &policy.dir,
        &[
            "policy",
            "release",
            "--version",
            "99",
            "--server",
            &org.server.url,
        ],
        &[("PRECI_BUNDLE_KEY", &stranger)],
    );
    assert!(!out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains("No key registered on this server signed this policy bundle"),
        "{}",
        text(&out)
    );

    // Signed by the right device, but for other checks than the approved ones.
    let (first, good) = good_change(org, api, "replayed");
    org.push(api);
    let green = org.gh.open_pr(api.slug, "replayed", "dev-a", false);
    let run = open_run(&good, &key.public()).expect("the result of this computer");
    let mut found = run.predicate.clone();
    found.nonce = nonce(&first);
    found.config_hash = "0".repeat(found.config_hash.len());
    let claimed = sign_run(&run.repo, &first, &found, &key);
    let answer = org.client().submit(&claimed, "").expect("an answer");
    assert!(answer.accepted, "it is kept and shown: {answer:?}");
    let why = "The local run used other checks than the approved ones.";
    org.wait_verified(api, &first, Some("failure"), why);
    blocked(org, api, green, "is failure");
    // The true result counts, once. It says nothing about the next commit.
    let answer = org.client().submit(&good, "").expect("an answer");
    assert!(answer.accepted, "{answer:?}");
    org.wait_verified(
        api,
        &first,
        Some("success"),
        "Passed on a developer's machine",
    );
    assert_eq!(org.gh.mergeable(api.slug, green), Ok(()));
    api.write("src/replayed.js", "exports.ok = false;\n");
    let next = org.commit(api, "Change the file");
    org.push(api);
    org.wait_verified(api, &next, None, waiting);
    refused(org, &good, "A result was already sent for this run");
    org.look_again(api, &next, green);
    // `look_again` waits for this very commit: the PR's older one isn't judged any more.
    assert!(!org.looks_again(api, &first, green, Duration::from_secs(5)));
    org.wait_verified(api, &next, None, waiting);
    blocked(org, api, green, "is in_progress");
    org.verify(api, 0);
    org.wait_verified(
        api,
        &next,
        Some("success"),
        "Passed on a developer's machine",
    );

    // Nobody sent a result for the first commit in time, so hosted CI takes over. Its job doesn't
    // stand in for the style check.
    assert_eq!(org.gh.dispatched(api.slug), []);
    org.advance(61 * 60);
    let started = until("hosted CI starts", || org.gh.dispatched(api.slug).pop());
    assert_eq!(started.head_sha, sha);
    assert_eq!(started.workflow, "ci.yml");
    let legs = legs_of(&started);
    assert_eq!(legs, json!({"test": [format!("{}-latest", org::RUNNER)]}));
    let why = format!(
        "No local result arrived in time. Waiting for hosted CI: {}.",
        job_name()
    );
    org.wait_verified(api, &sha, None, &why);
    refused(
        org,
        &unsent,
        "more than 60 minutes after the run was started",
    );
    blocked(org, api, pr, "is in_progress");
    org.gh
        .finish_run(started.id, &[(&job_name(), "success", 50)]);
    let why =
        "These required checks haven't passed yet, and no hosted job stands in for them: style.";
    org.wait_verified(api, &sha, Some("action_required"), why);
    blocked(org, api, pr, "is action_required");
    assert_eq!(org.gh.dispatched(api.slug).len(), 1, "once");

    other_system(org, policy, api);
    revoked(org, api, green, &next);
}

fn legs_of(run: &preci_stubs::StubRun) -> Value {
    serde_json::from_str(&run.inputs["preci_legs"]).expect("JSON")
}

/// A required check that this computer can't run is proven by its hosted job, or by nothing.
fn other_system(org: &Org, policy: &Repo, api: &Repo) {
    let (other, shown) = match OS {
        "linux" => ("windows", "Windows"),
        _ => ("linux", "Linux"),
    };
    let check = format!(
        "checks:\n  package:\n    run: [npm, run, style]\n    kind: other\n    os: [{other}]\n"
    );
    policy.write("repos/api.yml", &check);
    org.commit(policy, "Check the package");
    org.push(policy);
    org.release(policy);

    org.branch(api, "package");
    api.write("src/package.js", "exports.ok = true;\n");
    let sha = org.commit(api, "Add a package");
    org.push(api);
    let pr = org.gh.open_pr(api.slug, "package", "dev-a", false);
    let said = org.verify(api, 0);
    let left = "not run here, so hosted CI has to prove them: package";
    assert!(said.contains(left), "{said}");
    let why = format!("no hosted job stands in for them: package (runs on {shown}).");
    org.wait_verified(api, &sha, Some("action_required"), &why);
    blocked(org, api, pr, "is action_required");
    assert_eq!(org.gh.dispatched(api.slug).len(), 1, "nothing to start");

    // The policy names the hosted job that does it.
    let hosted = format!(
        "hosted:\n  - {{ id: ci.yml/package, name: package, os: {other} }}\n{check}    replaces: [\"ci.yml/package\"]\n"
    );
    policy.write("repos/api.yml", &hosted);
    org.commit(policy, "Name the hosted job of the package");
    org.push(policy);
    org.release(policy);
    let said = org.verify(api, 0);
    assert!(said.contains(left), "{said}");
    let why = "The local result doesn't cover every hosted job. Waiting for hosted CI: package.";
    org.wait_verified(api, &sha, None, why);
    blocked(org, api, pr, "is in_progress");
    let started = until("the hosted job starts", || {
        let runs = org.gh.dispatched(api.slug);
        runs.into_iter().find(|run| run.head_sha == sha)
    });
    assert_eq!(legs_of(&started), json!({"package": []}));
    org.gh.finish_run(started.id, &[("package", "success", 40)]);
    let why = "Passed on hosted CI: package.";
    org.wait_verified(api, &sha, Some("success"), why);
    assert_eq!(org.gh.mergeable(api.slug, pr), Ok(()));
}

/// What a device or a policy key turned green doesn't outlive it.
fn revoked(org: &Org, api: &Repo, green: u64, green_sha: &str) {
    let (sha, unsent) = good_change(org, api, "revoked");
    org.push(api);
    let pr = org.gh.open_pr(api.slug, "revoked", "dev-a", false);
    org.wait_verified(api, &sha, None, "Waiting for a local result.");
    assert_eq!(org.gh.mergeable(api.slug, green), Ok(()));

    let devices = org.server_admin(&["devices", "list"]);
    let id = devices.split_whitespace().next().expect("an id");
    let client = org.client();
    org.server_admin(&["devices", "revoke", id]);
    match client.submit(&unsent, "") {
        Err(ClientError::Refused(m)) => assert_eq!(m.error, "not_logged_in", "{m:?}"),
        other => panic!("a revoked device was heard: {other:?}"),
    }
    let why =
        "The device that sent this result is suspended or revoked, so its results don't count.";
    org.wait_verified(api, green_sha, Some("failure"), why);
    blocked(org, api, green, "is failure");
    org.look_again(api, &sha, pr);
    org.wait_verified(api, &sha, None, "Waiting for a local result.");
    blocked(org, api, pr, "is in_progress");

    let keys = org.server_admin(&["signing-keys", "list"]);
    let key = keys.split_whitespace().next().expect("a key");
    org.server_admin(&["signing-keys", "revoke", key]);
    let why = "This server has no valid org policy.";
    for (sha, pr) in [(green_sha, green), (sha.as_str(), pr)] {
        org.wait_verified(api, sha, Some("action_required"), why);
        blocked(org, api, pr, "is action_required");
    }
}

/// 4. A change of the policy reaches both repos once an owner approved it, and not before.
fn propose(org: &Org, policy: &Repo, web: &Repo, api: &Repo) {
    let old_commit = org.git(&policy.bare, &["rev-parse", "main"]);
    let old = org.org_status(web)["bundle_version"]
        .as_u64()
        .expect("a version");

    org.gh.set_user("dev-a");
    policy.edit(
        "org.yml",
        "checks:\n",
        "checks:\n  style:\n    run: [npm, run, style]\n    kind: lint\n",
    );
    let said = org.says(&policy.dir, 0, &["propose", "--title", "Check the style"]);
    let url = said
        .lines()
        .find_map(|line| line.strip_prefix("Opened "))
        .unwrap_or_else(|| panic!("no pull request: {said}"));
    let pr: u64 = url
        .rsplit_once("/pull/")
        .and_then(|(_, number)| number.parse().ok())
        .unwrap_or_else(|| panic!("no pull request number: {url}"));
    assert_eq!(org.gh.mergeable(policy.slug, pr), Ok(()));
    assert_eq!(
        org.git(&policy.bare, &["rev-parse", "main"]),
        old_commit,
        "a proposal is not a change"
    );

    // Until the merge nobody gets it.
    both_run(org, [web, api], old, &[("test", "passed")]);

    org.gh.review(policy.slug, pr, "owner-a", "APPROVED");
    let merged = org.gh.merge(policy.slug, pr).expect("merge the proposal");
    assert_ne!(merged, old_commit);
    let new = org.release(policy);
    assert!(new > old);

    // The new command runs only after a person has seen it.
    for repo in [web, api] {
        let shown = org.approve_commands(repo);
        assert!(shown.contains("npm run style"), "{shown}");
    }
    both_run(
        org,
        [web, api],
        new,
        &[("style", "passed"), ("test", "cached")],
    );

    // Somebody runs the old release again, which would take the check away.
    let again = org.release_run(policy, old, &old_commit);
    assert!(!again.status.success(), "{}", text(&again));
    // The clone of the policy repo follows, as after any merge.
    org.git(&policy.dir, &["checkout", "-q", "--", "."]);
    org.git(&policy.dir, &["pull", "-q", "--ff-only", "origin", "main"]);
    let refusal = format!("Version {old} isn't newer than version {new}");
    assert!(text(&again).contains(&refusal), "{}", text(&again));
    both_run(
        org,
        [web, api],
        new,
        &[("style", "cached"), ("test", "cached")],
    );
}

/// The one page after setup, and what an admin sees on the server's own machine.
fn pages(org: &Org) {
    let home = org.home();
    assert!(home.contains(org::ADMIN), "{home}");
    assert!(home.contains("preci-server admin"), "{home}");

    if org.has_own_server() {
        let devices = org.server_admin(&["devices", "list"]);
        assert_eq!(devices.lines().count(), 1, "{devices}");
        assert!(devices.contains("  until "), "{devices}");
        let keys = org.server_admin(&["signing-keys", "list"]);
        assert_eq!(keys.lines().count(), 1, "{keys}");
        assert!(keys.contains("  in use"), "{keys}");
    }

    // Nothing over the network lists what the org has.
    for path in ["overview", "repos", "flaky", "devices"] {
        let url = format!("{}/api/v1/{path}", org.server.url);
        let answer = call("GET", &url, &[], String::new());
        assert_eq!(answer.status, 404, "{path}: {answer:?}");
    }
}

/// A stand-in for jest, which needs no network. It stops at the first test that fails, as with
/// `--bail`, and `-t` runs only the named ones.
const JEST: &str = r#"#!/usr/bin/env node
const args = process.argv.slice(2);
const only = args.includes("-t") ? args[args.indexOf("-t") + 1] : null;
const results = [];
for (const [title, run] of Object.entries(require(process.cwd() + "/unit.js"))) {
  if (only && !only.includes(title)) continue;
  const result = { title, ancestorTitles: [], status: "passed", failureMessages: [] };
  results.push(result);
  try {
    run();
  } catch (e) {
    result.status = "failed";
    result.failureMessages.push(String(e));
    break;
  }
}
const failed = results.some((r) => r.status === "failed");
const out = args.find((a) => a.startsWith("--outputFile=")).slice("--outputFile=".length);
const fs = require("fs");
fs.mkdirSync(require("path").dirname(out), { recursive: true });
const suite = { name: "unit.js", status: failed ? "failed" : "passed", assertionResults: results };
fs.writeFileSync(out, JSON.stringify({ testResults: [suite] }));
process.exit(failed ? 1 : 0);
"#;

/// The current commit becomes the newest one of `main`.
fn to_main(org: &Org, repo: &Repo) {
    org.git(&repo.dir, &["push", "-q", "origin", "HEAD:main"]);
    org.gh.sync(repo.slug);
}

/// The holes that the security reviews of this phase called critical. Each one turned a broken
/// commit green with the ordinary commands, and without a forged result.
fn critical_holes(org: &Org, policy: &Repo, web: &Repo) {
    // A repo with a submodule, a `setup` that builds a file, and tests that preci can run one by one.
    let lib = web.dir.with_file_name("lib-of-web");
    std::fs::create_dir_all(&lib).expect("create folders");
    std::fs::write(lib.join("lib.js"), "process.exit(0)\n").expect("write");
    org.git(&lib, &["init", "-q", "-b", "main"]);
    org.git(&lib, &["add", "-A"]);
    org.git(&lib, &["commit", "-q", "-m", "A library"]);

    org.branch(web, "more-checks");
    let url = lib.to_string_lossy().replace('\\', "/");
    let allow = "protocol.file.allow=always";
    org.git(
        &web.dir,
        &["-c", allow, "submodule", "add", "-q", &url, "lib"],
    );
    web.edit(
        "package.json",
        "\"scripts\": {",
        "\"devDependencies\": { \"jest\": \"file:tools/jest\" },\n  \"scripts\": {\n    \"build\": \"node build.js\",\n    \"built\": \"node out.js\",\n    \"lib\": \"node lib/lib.js\",",
    );
    web.edit(
        "package-lock.json",
        "\"version\": \"1.0.0\" } }",
        "\"version\": \"1.0.0\", \"devDependencies\": { \"jest\": \"file:tools/jest\" } },\n    \"node_modules/jest\": { \"resolved\": \"tools/jest\", \"link\": true },\n    \"tools/jest\": { \"version\": \"1.0.0\", \"dev\": true, \"bin\": { \"jest\": \"jest.js\" } } }",
    );
    for (file, text) in [
        (
            "tools/jest/package.json",
            r#"{ "name": "jest", "version": "1.0.0", "bin": { "jest": "jest.js" } }"#,
        ),
        ("tools/jest/jest.js", JEST),
        ("unit.js", "exports.first = () => {};\n"),
        (".gitignore", "node_modules/\nout.js\n.preci/\n"),
        (
            "build.js",
            "require(\"fs\").copyFileSync(\"src/built.js\", \"out.js\");\n",
        ),
        ("src/built.js", "process.exit(0);\n"),
    ] {
        web.write(file, text);
    }
    // As `npm ci` leaves the program of a package on Linux and macOS.
    org.make_executable(web, "tools/jest/jest.js");
    org.commit(web, "More to check");
    to_main(org, web);

    policy.edit(
        "org.yml",
        "allow:\n",
        "allow:\n  - [git, -c, protocol.file.allow=always, submodule]\n  - [npx, jest]\n",
    );
    policy.write(
        "repos/web.yml",
        r#"setup:
  - [git, -c, protocol.file.allow=always, submodule, update, --init]
  - [npm, run, build]
checks:
  unit: { run: [npx, jest], kind: test }
  lib: { run: [npm, run, lib], kind: other }
  built: { run: [npm, run, built], kind: other }
"#,
    );
    org.commit(policy, "Check more of the web app");
    org.push(policy);
    org.release(policy);
    org.approve_commands(web);

    old_workflow(org, web);
    old_config(org, web);
    hidden_by_a_flaky_test(org, web);
    older_setup(org, web);
    // Last, because it leaves the submodule at another commit.
    moved_submodule(org, web);
}

/// A merged change holds a commit whose workflow tests nothing. A pull request that starts there
/// doesn't show it.
fn old_workflow(org: &Org, web: &Repo) {
    let file = ".github/workflows/ci.yml";
    org.branch(web, "ci-in-two-steps");
    web.edit(file, "- run: npm test", "- run: echo skipped");
    let weak = org.commit(web, "Try something");
    web.edit(file, "- run: echo skipped", "- run: npm test");
    org.commit(web, "Put it back");
    to_main(org, web);

    org.git(&web.dir, &["checkout", "-q", "-b", "old-workflow", &weak]);
    web.write("src/old.js", "broken\n");
    let sha = org.commit(web, "Start from there");
    org.push(web);
    let pr = org.gh.open_pr(web.slug, "old-workflow", "dev-a", false);
    org.wait_verified(web, &sha, None, "Waiting for a local result.");
    org.advance(16 * 60);
    org.wait_verified(web, &sha, Some("action_required"), "Update this branch");
    blocked(org, web, pr, "is action_required");
    let started = org.gh.dispatched(web.slug);
    assert!(started.iter().all(|run| run.head_sha != sha), "{started:?}");
}

/// `.preci.yml` asked for less when the branch left `main`.
fn old_config(org: &Org, web: &Repo) {
    let (sha, unsent) = good_change(org, web, "early");
    org.git(
        &web.dir,
        &[
            "checkout",
            "-q",
            "--no-track",
            "-b",
            "stricter",
            "origin/main",
        ],
    );
    let config = web.read(".preci.yml");
    let more = "checks:\n  size: { run: [npm, run, style], kind: lint }\n";
    web.write(".preci.yml", &format!("{config}{more}"));
    org.commit(web, "Check the size too");
    to_main(org, web);

    org.git(&web.dir, &["checkout", "-q", "early"]);
    org.push(web);
    let pr = org.gh.open_pr(web.slug, "early", "dev-a", false);
    // Signed by a preci that didn't know better.
    let answer = org.client().submit(&unsent, "").expect("an answer");
    assert!(answer.accepted, "{answer:?}");
    org.wait_verified(web, &sha, Some("action_required"), "Update this branch");
    blocked(org, web, pr, "is action_required");
    // Today's says so before it signs anything.
    let said = text(&org.preci(&web.dir, &["verify"]));
    assert!(said.contains("Update this branch"), "{said}");
}

/// The first run stops at a flaky test, so nobody has seen the broken one behind it.
fn hidden_by_a_flaky_test(org: &Org, web: &Repo) {
    org.branch(web, "flaky");
    let seen = web
        .dir
        .with_file_name("seen")
        .to_string_lossy()
        .replace('\\', "/");
    web.write(
        "unit.js",
        &format!(
            r#"const fs = require("fs");
exports.first = () => {{
  if (fs.existsSync("{seen}")) return;
  fs.writeFileSync("{seen}", "");
  throw new Error("flaky");
}};
exports.second = () => {{
  throw new Error("broken");
}};
"#
        ),
    );
    let sha = org.commit(web, "Add tests");
    org.push(web);
    let pr = org.gh.open_pr(web.slug, "flaky", "dev-a", false);
    let said = org.verify(web, 1);
    assert!(said.contains("broken"), "{said}");
    let why = "These checks failed in the local run: unit.";
    org.wait_verified(web, &sha, Some("failure"), why);
    blocked(org, web, pr, "is failure");
}

/// What `setup` built for the last commit is no evidence for this one.
fn older_setup(org: &Org, web: &Repo) {
    org.branch(web, "built");
    org.says(&web.dir, 0, &["verify", "--no-submit"]);
    web.write("src/built.js", "process.exit(1);\n");
    let sha = org.commit(web, "Break what is built");
    org.push(web);
    let pr = org.gh.open_pr(web.slug, "built", "dev-a", false);
    org.verify(web, 1);
    let why = "These checks failed in the local run: built.";
    org.wait_verified(web, &sha, Some("failure"), why);
    blocked(org, web, pr, "is failure");
}

/// The library breaks, and the pull request moves to that version.
fn moved_submodule(org: &Org, web: &Repo) {
    org.branch(web, "newer-lib");
    org.says(&web.dir, 0, &["verify", "--no-submit"]);
    let lib = web.dir.join("lib");
    std::fs::write(lib.join("lib.js"), "process.exit(1)\n").expect("write");
    org.git(&lib, &["commit", "-q", "-am", "Break it"]);
    org.git(&lib, &["push", "-q", "origin", "HEAD:refs/heads/broken"]);
    let sha = org.commit(web, "Take the newest library");
    org.push(web);
    let pr = org.gh.open_pr(web.slug, "newer-lib", "dev-a", false);
    org.verify(web, 1);
    let why = "These checks failed in the local run: lib.";
    org.wait_verified(web, &sha, Some("failure"), why);
    blocked(org, web, pr, "is failure");
}

#[test]
#[ignore = "slow, needs node: cargo test -p preci-e2e --test phase2 -- --include-ignored"]
fn phase2_exit() {
    let (machine, _) = Machine::install();
    let mut org = Org::new(machine);
    let now = Instant::now();
    let mut steps = Steps {
        started: now,
        last: now,
    };

    let policy = self_host(&mut org);
    let took = steps.done("1. self-host");
    assert!(took < Duration::from_secs(30 * 60), "{took:?}");

    let (web, api) = two_repos_inherit(&org, &policy);
    steps.done("2. two repos inherit");

    propose(&org, &policy, &web, &api);
    steps.done("4. propose");

    let pr = local_edit(&org, &web);
    steps.done("3. local edit");

    verified_pass(&org, &web, &api, pr);
    steps.done("5. verified pass");

    pages(&org);
    steps.done("pages and admin commands");

    // A release build has no clock to move.
    if org.can_move_time() {
        critical_holes(&org, &policy, &web);
        steps.done("7. the critical holes stay closed");

        must_not_go_green(&org, &policy, &api);
        steps.done("6. must not go green");
    }

    assert_eq!(org.gh.unknown_requests(), Vec::<String>::new());
    note(&format!(
        "{:>7.1}s  in all",
        steps.started.elapsed().as_secs_f64()
    ));
}
