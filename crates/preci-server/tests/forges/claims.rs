//! What a submission says about build hosts, evals, excused tests and conditions, through the real
//! server on each forge.

use preci_attest::dsse::Envelope;
use preci_core::report::{EvalResult, EvalVerdict};
use preci_server::hosts;
use preci_server::identity::devices;
use preci_server::testutil::host_session;

use super::*;

const TEST: &str = "cart › adds";

fn policy(kind: Kind, repo: &str) -> BTreeMap<String, String> {
    let org = format!(
        r#"name: acme
stage: enforce
spot_check_percent: 0
allow: [[npm]]
model_proxy: {{ required: true }}
checks:
  test: {{ run: [npm, test], kind: test, replaces: [{ci}/test] }}
  heavy: {{ run: [npm, heavy], where: host, host: {{ labels: [big] }} }}
  answers: {{ run: [npm, answers], kind: eval, eval: {{ tool: cases, trials: 1, budget: {{ tokens: 1000 }} }} }}
  ml: {{ run: [npm, ml], when: "files.exists(f, f.startsWith('ml/'))" }}
hosted:
  - {{ id: {ci}/test, name: test, os: linux }}
"#,
        ci = ci_file(kind)
    );
    let quarantine = format!(
        "quarantine:\n  - {{ repo: {repo}, check: test, test: \"{TEST}\", until: 2027-02-10, reason: flaky }}\n"
    );
    let mut files = org_files(&org);
    files.insert("quarantine.yml".into(), quarantine);
    files
}

/// A world with a build host, and what the laptop sends when everything it says is true.
struct Claimed {
    w: World,
    files: BTreeMap<String, String>,
    host: Device,
    run: RunPredicate,
}

fn outcome(name: &str, status: Outcome) -> CheckOutcome {
    CheckOutcome {
        name: name.into(),
        status,
        required: true,
        duration_ms: 5,
        eval: None,
        quarantined: vec![],
        toolchain: None,
    }
}

impl Claimed {
    fn new(kind: Kind) -> Claimed {
        Claimed::on(world_with(kind, |repo| policy(kind, repo)))
    }

    fn on(w: World) -> Claimed {
        let files = policy(w.place.kind, &w.place.repo);
        Claimed::under(w, files, &["heavy"])
    }

    /// With one change to the org policy, and `on_host` run by the build host.
    fn changed(kind: Kind, from: &str, to: &str, on_host: &[&str]) -> Claimed {
        let changed = |repo: &str| {
            let mut files = policy(kind, repo);
            let org = files.get_mut("org.yml").unwrap();
            assert!(org.contains(from), "{org}");
            *org = org.replace(from, to);
            files
        };
        let w = world_with(kind, changed);
        let files = changed(&w.place.repo);
        Claimed::under(w, files, on_host)
    }

    fn under(w: World, files: BTreeMap<String, String>, on_host: &[&str]) -> Claimed {
        let (key, token) = host_session(&w.app);
        let rows = w.app.store.query(
            "SELECT id FROM devices WHERE public_key = $1",
            &vals![key.public().to_string()],
        );
        let id = rows.unwrap()[0].text("id").unwrap().to_string();
        let host = Device { key, id, token };
        let mut c = Claimed {
            run: Claimed::good_run(&w, &files, &w.device),
            w,
            files,
            host,
        };
        c.assign(&[&c.w.place.repo]);
        let caller = if on_host.contains(&"answers") {
            &c.host
        } else {
            &c.w.device
        };
        c.model_calls("run1", &caller.id, 300);
        c.run.host_runs = vec![c.on_host(on_host)];
        c
    }

    fn good_run(w: &World, files: &BTreeMap<String, String>, device: &Device) -> RunPredicate {
        let tree = git(&w.work, &["rev-parse", &format!("{}^{{tree}}", w.head)]);
        let mut run = passing_under(files, &w.place.repo, device, tree);
        let mut test = outcome("test", Outcome::Passed);
        test.quarantined = vec![TEST.into()];
        let mut answers = outcome("answers", Outcome::Passed);
        answers.eval = Some(EvalResult {
            verdict: EvalVerdict::Passed,
            why: String::new(),
            base_commit: Some(run.base_commit.clone()),
            pairs: 10,
            trials: 1,
            confidence: 95,
            head_bp: 9000,
            base_bp: Some(9000),
            interval_bp: Some((-100, 100)),
            worst: vec![],
            removed: 0,
            changed: 0,
            tokens: 300,
            micro_usd: None,
            proxy_runs: vec!["run1".into()],
        });
        let ml = outcome("ml", Outcome::Skipped);
        run.checks = vec![test, outcome("heavy", Outcome::Passed), answers, ml];
        run
    }

    fn assign(&self, repos: &[&str]) {
        self.assign_with(repos, &["big"]);
    }

    /// As `preci-server admin hosts assign` does.
    fn assign_with(&self, repos: &[&str], labels: &[&str]) {
        let owned =
            |names: &[&str]| -> Vec<String> { names.iter().map(ToString::to_string).collect() };
        let app = &self.w.app;
        let sql = "SELECT user_id FROM devices WHERE id = $1";
        let rows = app.store.query(sql, &vals![&self.host.id]).unwrap();
        let by = rows[0].int("user_id").unwrap();
        hosts::assign(app, by, &self.host.id, &owned(repos), &owned(labels)).unwrap();
    }

    /// The host runs `checks` for the head, asked by the laptop, over the server's own routes.
    fn on_host(&self, checks: &[&str]) -> Envelope {
        let (app, w) = (&self.w.app, &self.w);
        let ask = json!({"repo": w.place.repo, "commit": w.head, "checks": checks,
                         "labels": ["big"], "os": [], "queue_seconds": 600});
        let (status, answer) = post(app, &w.device, "/api/v1/host-jobs", &ask);
        assert_eq!(status, StatusCode::OK, "{answer}");
        let machine = json!({"os": "linux", "arch": "x86_64"});
        let (status, job) = post(app, &self.host, "/api/v1/host/claim", &machine);
        assert_eq!(status, StatusCode::OK, "{job}");
        let mut run = Claimed::good_run(w, &self.files, &self.host);
        run.nonce = job["nonce"].as_str().unwrap().into();
        run.checks
            .retain(|check| checks.contains(&check.name.as_str()));
        let envelope = sign_run(&w.place.repo, &w.head, &run, &self.host.key);
        let report = json!({"digest": "", "failures": [], "log_hint": ""});
        let body = json!({"envelope": envelope, "report": report});
        let path = format!("/api/v1/host-jobs/{}/result", job["id"]);
        let (status, answer) = post(app, &self.host, &path, &body);
        assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
        envelope
    }

    /// One trial with one model call, as the proxy writes them down.
    fn model_calls(&self, id: &str, device: &str, tokens: i64) {
        let store = &self.w.app.store;
        store
            .exec(
                "INSERT INTO llm_runs (id, token_hash, device_id, repo, sha, check_name, trial, \
                 created_at, expires_at) VALUES ($1, $1, $2, $3, $4, 'answers', 1, $5, $5)",
                &vals![id, device, &self.w.place.repo, &self.w.head, START],
            )
            .unwrap();
        store
            .exec(
                "INSERT INTO llm_receipts (id, run_id, provider, model, request_sha256, \
                 input_tokens, output_tokens, created_at) VALUES ($1, $1, 'openai', 'm', '', $2, 0, $3)",
                &vals![id, tokens, START],
            )
            .unwrap();
    }

    fn eval(&mut self) -> &mut EvalResult {
        self.run.checks[2].eval.as_mut().unwrap()
    }

    /// What the forge shows, and the server's own words.
    fn result(&self) -> (Posted, String) {
        self.w.submit(&self.run);
        let state = self.w.state();
        (state, self.w.detail())
    }
}

#[test]
fn true_claims_pass_on_every_forge() {
    for kind in KINDS {
        let c = Claimed::new(kind);
        let (state, text) = c.result();
        assert_eq!(state, Posted::Passed, "{kind:?}: {text}");
        for said in [
            "heavy ran on the build host",
            TEST,
            "2027-02-10",
            "Not needed for this change, by their approved condition: ml.",
        ] {
            assert!(text.contains(said), "{kind:?}: {said}: {text}");
        }
        assert!(c.w.place.dispatched().is_empty());
        // Looking again changes nothing.
        assert_eq!(c.w.state(), Posted::Passed);
    }
}

/// Changes one claim, or what the server knows about it.
type Spoil = fn(&mut Claimed);

#[test]
fn a_false_claim_never_passes_on_any_forge() {
    let spoils: [(&str, Spoil); 13] = [
        ("has to run on a build host", |c| c.run.host_runs.clear()),
        ("isn't signed by an active build host", |c| {
            let mut run = Claimed::good_run(&c.w, &c.files, &c.w.device);
            run.checks = vec![outcome("heavy", Outcome::Passed)];
            let (repo, head) = (&c.w.place.repo, &c.w.head);
            c.run.host_runs = vec![sign_run(repo, head, &run, &c.w.device.key)];
        }),
        ("isn't signed by an active build host", |c| {
            let sql = "UPDATE devices SET revoked_at = 1 WHERE id = $1";
            c.w.app.store.exec(sql, &vals![&c.host.id]).unwrap();
        }),
        ("may not run this repo", |c| c.assign(&[])),
        ("labels", |c| {
            c.assign_with(&[&c.w.place.repo], &[]);
        }),
        ("wasn't measured completely", |c| {
            c.eval().verdict = EvalVerdict::Partial;
        }),
        ("no scores", |c| c.run.checks[2].eval = None),
        ("wasn't compared", |c| {
            c.eval().base_commit = Some("4".repeat(40))
        }),
        ("names none", |c| c.eval().proxy_runs.clear()),
        ("another computer", |c| {
            c.model_calls("run2", &c.host.id, 300);
            c.eval().proxy_runs = vec!["run2".into()];
        }),
        ("counted 300 tokens", |c| c.eval().tokens = 200),
        ("quarantine", |c| {
            c.run.checks[0].quarantined.push("cart › removes".into());
        }),
        ("ml", |c| c.run.checks[3].status = Outcome::Failed),
    ];
    for kind in KINDS {
        for (said, spoil) in spoils {
            let mut c = Claimed::new(kind);
            spoil(&mut c);
            let (state, text) = c.result();
            assert_eq!(state, Posted::Failed, "{kind:?}: {said}: {text}");
            assert!(text.contains(said), "{kind:?}: {said}: {text}");
        }
    }
}

#[test]
fn the_server_asks_the_condition_itself_on_every_forge() {
    for kind in KINDS {
        let mut w = world_with(kind, |repo| policy(kind, repo));
        w.commit(BRANCH, &[("ml/train.py", "x")]);
        let (state, text) = Claimed::on(w).result();
        assert_eq!(state, Posted::Failed, "{kind:?}: {text}");
        assert!(text.contains("ml (its condition"), "{kind:?}: {text}");
    }
}

/// Git on the laptop lists a moved file under both names.
#[test]
fn a_file_moved_away_counts_for_the_condition_on_every_forge() {
    for kind in KINDS {
        let mut w = world_with(kind, |repo| policy(kind, repo));
        let text = "one long line that stays the same\n".repeat(20);
        w.commit_below(&[("ml/train.py", &text)]);
        std::fs::create_dir_all(w.work.join("src")).unwrap();
        git(&w.work, &["mv", "ml/train.py", "src/train.py"]);
        w.commit(BRANCH, &[]);
        let base = git(&w.work, &["rev-parse", "main"]);
        let mut c = Claimed::on(w);
        c.run.base_commit.clone_from(&base);
        c.eval().base_commit = Some(base);
        let (state, text) = c.result();
        assert_eq!(state, Posted::Failed, "{kind:?}: {text}");
        assert!(text.contains("ml (its condition"), "{kind:?}: {text}");
    }
}

#[test]
fn hosted_ci_waits_for_the_build_host_on_every_forge() {
    for kind in KINDS {
        let mut c = Claimed::new(kind);
        // Nothing local covers the hosted job, and no build host was free.
        c.run.platform.os = Os::Windows;
        let from_host = std::mem::take(&mut c.run.host_runs);
        c.run.checks[1].status = Outcome::Skipped;
        let (state, text) = c.result();
        assert_eq!(state, Posted::Failed, "{kind:?}: {text}");
        assert!(
            text.contains("heavy (runs on a build host with big)"),
            "{text}"
        );
        assert!(c.w.place.dispatched().is_empty(), "{kind:?}");

        c.run.host_runs = from_host;
        assert_eq!(c.result().0, Posted::Running, "{kind:?}");
        assert_eq!(c.w.place.dispatched().len(), 1, "{kind:?}");
    }
}

/// A result that turned a commit green doesn't outlive the trust in its host.
#[test]
fn a_change_to_the_host_is_looked_at_again() {
    let c = Claimed::new(Kind::Github);
    assert_eq!(c.result().0, Posted::Passed);
    let head = Job::Evaluate {
        repo: c.w.place.repo.clone(),
        sha: c.w.head.clone(),
    };
    assert!(!waiting(&c.w.app).contains(&head));
    c.assign(&[]);
    assert!(waiting(&c.w.app).contains(&head));
    assert_eq!(c.w.state(), Posted::Failed);
    c.assign(&[&c.w.place.repo]);
    assert_eq!(c.w.state(), Posted::Passed);

    // The host belongs to somebody else than the laptop.
    c.w.app.jobs.run_due(&c.w.app).unwrap();
    assert!(!waiting(&c.w.app).contains(&head));
    devices::revoke(&c.w.app, &c.host.id).unwrap();
    assert!(waiting(&c.w.app).contains(&head));
    assert_eq!(c.w.state(), Posted::Failed);
}

/// The model calls of an eval belong to the machine that ran it.
#[test]
fn an_eval_on_a_build_host_counts_the_hosts_calls_on_every_forge() {
    for kind in KINDS {
        let mut c = Claimed::changed(
            kind,
            "kind: eval,",
            "kind: eval, where: host, host: { labels: [big] },",
            &["heavy", "answers"],
        );
        // Only the host's own result names the calls.
        c.run.checks[2].eval = None;
        let (state, text) = c.result();
        assert_eq!(state, Posted::Passed, "{kind:?}: {text}");
        assert!(text.contains("answers ran on the build host"), "{text}");

        let sql = "UPDATE llm_runs SET device_id = $1 WHERE id = 'run1'";
        c.w.app.store.exec(sql, &vals![&c.w.device.id]).unwrap();
        assert_eq!(c.w.state(), Posted::Failed, "{kind:?}");
        let text = c.w.detail();
        assert!(text.contains("another computer"), "{kind:?}: {text}");
    }
}

/// The laptop vouches for what it ran itself. A build host's wrong result isn't its lie.
#[test]
fn a_spot_check_of_a_hosts_result_suspends_nobody_on_any_forge() {
    for kind in KINDS {
        for by_host in [false, true] {
            let heavy = "heavy: { run: [npm, heavy],";
            let claims_job = format!("{heavy} replaces: [{}/test],", ci_file(kind));
            let to = if by_host { claims_job.as_str() } else { heavy };
            let c = Claimed::changed(kind, heavy, to, &["heavy"]);
            let sql = "UPDATE heads SET spot_check = $1 WHERE repo = $2 AND sha = $3";
            // Makes the row of the commit, which is then picked.
            c.w.state();
            let picked = vals![true, &c.w.place.repo, &c.w.head];
            c.w.app.store.exec(sql, &picked).unwrap();
            let (state, text) = c.result();
            assert_eq!(state, Posted::Running, "{kind:?} {by_host}: {text}");
            let runs = c.w.place.dispatched();
            assert_eq!(runs.len(), 1, "{kind:?} {by_host}");
            c.w.place.finish(runs[0], "failure");
            assert_eq!(c.w.state(), Posted::Failed, "{kind:?} {by_host}");
            let sql = "SELECT id FROM devices WHERE suspended_at IS NOT NULL";
            let rows = c.w.app.store.query(sql, &[]).unwrap();
            let suspended: Vec<&str> = rows.iter().map(|row| row.text("id").unwrap()).collect();
            let expected: &[&str] = if by_host { &[] } else { &[&c.w.device.id] };
            assert_eq!(suspended, expected, "{kind:?} {by_host}");
        }
    }
}
