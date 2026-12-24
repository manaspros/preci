//! The Phase 3 exit test: a worse prompt is caught against the base branch within its budget, and a
//! heavy check runs on the org's build host while the laptop stays free.
//!
//! Only the built `preci` and `preci-server` run here, with real HTTP between them. There are two
//! computers, each with its own home, login and `bin`: `laptop` and `host`. Stubs stand in for the
//! forges, the identity provider, `gh`, the model provider and the eval tool.
//!
//! Run it with `cargo test -p preci-e2e --test phase3 -- --include-ignored --nocapture`. It needs
//! git, node and npm. It needs a debug build: approving commands, polling fast and stopping the host
//! are test hooks.

#[path = "support/forges.rs"]
mod forges;
#[path = "support/hosts.rs"]
mod hosts;
#[path = "support/machine.rs"]
mod machine;
#[path = "support/operator.rs"]
mod operator;
// Phase 2 uses more of it.
#[allow(dead_code)]
#[path = "support/org.rs"]
mod org;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use forges::{ForgeRepo, Shown};
use hosts::{BuildHost, Gate, HEAVY, HOST_NAME, all_ended, end_all, install, processes, slashes};
use machine::Machine;
use org::{Org, Repo, VERIFIED, note, plain, text, until};
use preci_attest::dsse::Envelope;
use preci_attest::statement::{RunPredicate, open_run, sign_run};
use preci_client::host::unchecked;
use preci_core::repo_name::RepoName;
use preci_stubs::{StubCheckRun, StubLlm, eval_tool_path};
use serde_json::{Value, json};

/// The org's key for the model provider. Only the server may have it.
const PROVIDER_KEY: &str = "sk-org-5b1f0c7e9a2d4438";
const EVAL_TOOL: &str = "stub-eval";
const WEB: &str = "github.com/acme/web";

const GOOD_PROMPT: &str = "Think step by step.\nThen answer.\n";
const BAD_PROMPT: &str = "Answer at once.\nThen answer.\n";

const BUDGET: u64 = 20_000;
const SMALL_BUDGET: u64 = 5_000;
/// 20 cases, 3 trials.
const ONE_SIDE: usize = 60;
/// What the stub bills for each call.
const TOKENS: u64 = 100;

const GREEN: &str = "Passed on a developer's machine";

/// Times the steps, for the report.
struct Steps {
    started: Instant,
    last: Instant,
}

impl Steps {
    fn done(&mut self, name: &str, llm: &StubLlm) {
        let took = self.last.elapsed();
        self.last = Instant::now();
        note(&format!(
            "{:>7.1}s  {name} ({} model calls, {} tokens so far)",
            took.as_secs_f64(),
            llm.calls().len(),
            llm.total_tokens()
        ));
    }
}

/// The cases that went wrong. Each is judged on its own, so that one run shows all of them, and any
/// of them fails the test.
#[derive(Default)]
struct Wrong(Vec<&'static str>);

impl Wrong {
    fn case(&mut self, name: &'static str, case: impl FnOnce()) {
        // The panic itself is printed right away.
        if catch_unwind(AssertUnwindSafe(case)).is_err() {
            note(&format!("  WRONG  {name}"));
            self.0.push(name);
        }
    }
}

/// Everything the steps share.
struct World {
    org: Org,
    host: BuildHost,
    gate: Gate,
    llm: StubLlm,
    policy: Repo,
    web: Repo,
}

impl Drop for World {
    /// The folders of the computers can only go once nothing runs in them.
    fn drop(&mut self) {
        end_all(&self.host.machine);
        end_all(&self.org.machine);
    }
}

/// What the model provider was asked and billed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Spent {
    calls: usize,
    tokens: u64,
}

impl World {
    fn spent(&self) -> Spent {
        Spent {
            calls: self.llm.calls().len(),
            tokens: self.llm.total_tokens(),
        }
    }

    fn spent_since(&self, before: Spent) -> Spent {
        let now = self.spent();
        Spent {
            calls: now.calls - before.calls,
            tokens: now.tokens - before.tokens,
        }
    }

    /// What an agent does: it asks to push, and preci's hook runs the checks first.
    fn agent_pushes(&self) -> Option<String> {
        self.org
            .machine
            .pre_tool_use(&self.web.dir, "git push origin HEAD")
    }

    /// Pushes past every hook.
    fn push_anyway(&self) {
        let push = ["push", "-q", "--no-verify", "-u", "origin", "HEAD"];
        self.org.git(&self.web.dir, &push);
        self.org.gh.sync(self.web.slug);
    }

    fn open_pr(&self, branch: &str) -> u64 {
        self.org.gh.open_pr(self.web.slug, branch, "dev-a", false)
    }

    /// The eval in the newest result that the server keeps for the commit.
    #[track_caller]
    fn eval_of(&self, sha: &str) -> Value {
        operator::eval_of(&self.org, sha, "answers")
    }

    /// The commit gets one of these conclusions, for a reason that names `why`. Green instead of red
    /// ends the wait at once, and so does a red that comes while this waits for green.
    #[track_caller]
    fn settles(&self, sha: &str, want: &[&str], why: &str) {
        let before = self.org.verified(&self.web, sha);
        let started = Instant::now();
        loop {
            let now = self.org.verified(&self.web, sha);
            let how = now.as_ref().and_then(|check| check.conclusion.as_deref());
            let says = |check: &StubCheckRun| plain(&check.summary).contains(why);
            if how.is_some_and(|how| want.contains(&how)) && now.as_ref().is_some_and(says) {
                return;
            }
            let wrong = match how {
                Some("success") => !want.contains(&"success"),
                Some("failure") => !want.contains(&"failure") && now != before,
                _ => false,
            };
            assert!(
                !wrong && started.elapsed() < Duration::from_secs(120),
                "{sha} should be {want:?} because of {why:?}, and is {now:#?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The commit gets red, for a reason that names `what`, stays red and can't be merged.
    #[track_caller]
    fn is_red(&self, sha: &str, pr: u64, what: &str) {
        let red = ["failure", "action_required"];
        self.settles(sha, &red, what);
        // Judged again from now on, so nothing that is still on its way can turn it green.
        self.org.look_again(&self.web, sha, pr);
        self.settles(sha, &red, what);
        self.is_blocked(pr);
    }

    #[track_caller]
    fn is_blocked(&self, pr: u64) {
        let why = self.org.gh.mergeable(self.web.slug, pr);
        let why = why.expect_err("must stay blocked");
        assert!(why.contains(VERIFIED), "{why}");
    }

    #[track_caller]
    fn is_green(&self, sha: &str, pr: u64) {
        self.settles(sha, &["success"], GREEN);
        assert_eq!(self.org.gh.mergeable(self.web.slug, pr), Ok(()));
    }

    /// Changes the policy the way everybody has to: a reviewed pull request, then the release.
    fn change_policy(&self, branch: &str, from: &str, to: &str) {
        let (org, policy) = (&self.org, &self.policy);
        org.branch(policy, branch);
        policy.edit("org.yml", from, to);
        org.commit(policy, branch);
        org.push(policy);
        let pr = org.gh.open_pr(policy.slug, branch, "dev-a", false);
        org.gh.review(policy.slug, pr, "owner-a", "APPROVED");
        org.gh.merge(policy.slug, pr).expect("merge the policy");
        org.release(policy);
    }

    fn host_refs(&self, repo: &Repo) -> String {
        self.org
            .git(&repo.bare, &["for-each-ref", "refs/preci/host"])
    }
}

/// The checks of the org. `heavy` can only run where its program is.
fn org_yml(gate: &Gate) -> String {
    let path = |path: PathBuf| json!(slashes(&path)).to_string();
    format!(
        r#"name: acme
stage: enforce
mode: block
spot_check_percent: 0
allow:
  - [npm, test]
  - [npm, run]
  - [{EVAL_TOOL}]
  - [{HEAVY}]
model_proxy:
  required: true
checks:
  lint:
    run: [npm, run, style]
    kind: lint
  answers:
    kind: eval
    run: [{EVAL_TOOL}, --prompt, prompt.txt, --cases, "20"]
    eval:
      tool: cases
      trials: 3
      budget: {{ tokens: {BUDGET} }}
  heavy:
    run: [{HEAVY}, --touch-file, {}, --wait-for-file, {}, --wait-cap-ms, "600000"]
    where: host
    host: {{ labels: [big], queue_timeout: 30s }}
"#,
        path(gate.started()),
        path(gate.released()),
    )
}

/// Step 1: The org, its two computers, and a pull request that changes nothing that matters.
fn set_up() -> World {
    let (mut laptop, _) = Machine::install();
    install(&laptop, &eval_tool_path(), EVAL_TOOL);
    let llm = StubLlm::start();
    llm.require_key(PROVIDER_KEY);
    // A call that went around the org's proxy would get to the provider, with a wrong key.
    for (name, value) in [
        ("ANTHROPIC_BASE_URL", llm.url()),
        ("OPENAI_BASE_URL", llm.url()),
        ("OPENAI_API_BASE_URL", llm.url()),
        ("OPENAI_API_HOST", llm.url()),
        ("ANTHROPIC_API_KEY", "the-laptop-has-no-key".into()),
        ("OPENAI_API_KEY", "the-laptop-has-no-key".into()),
    ] {
        laptop.env.push((name, value.into()));
    }
    let mut org = Org::new(laptop);
    org.save_provider_and_sign_in();
    org.register_app();
    org.add_bundle_key();
    let account = ["model-key", "anthropic", "--address", &llm.url()];
    operator::admin_with(&org, &account, &[("--key-file", PROVIDER_KEY)]);

    let gate = Gate::open();
    let policy = org.new_policy_repo();
    policy.write("org.yml", &org_yml(&gate));
    // The example team has a `lint` of its own, and this org has no teams.
    std::fs::remove_file(policy.dir.join("teams/example.yml")).expect("no teams");
    org.commit(&policy, "The checks of the org");
    org.push(&policy);
    org.release(&policy);
    org.log_in();
    org.finish_setup().is(204);

    let web = org.new_app("acme/web");
    // No hosted job here: this phase is about what hosts and evals prove.
    let config = web.read(".preci.yml");
    let (org_only, _) = config.split_once("hosted:\n").expect("a hosted job");
    web.write(".preci.yml", org_only);
    web.write("prompt.txt", GOOD_PROMPT);
    org.commit(&web, "Add the prompt");
    org.push(&web);
    org.gh.require_check(web.slug, VERIFIED, org.gh.app_id());

    let names = [WEB, ForgeRepo::GITLAB, ForgeRepo::BITBUCKET];
    let mut host = BuildHost::enroll(&org, &names);
    host.can_fetch(&web, "https://github.com/acme/web.git");
    host.start();

    let shown = org.approve_commands(&web);
    for command in ["npm run style", EVAL_TOOL, HEAVY] {
        assert!(shown.contains(command), "{shown}");
    }
    org.machine.add_claude();
    World {
        org,
        host,
        gate,
        llm,
        policy,
        web,
    }
}

fn harmless_change(w: &World) {
    let (org, web) = (&w.org, &w.web);
    org.branch(web, "comment");
    let code = web.read("src/sum.js");
    web.write("src/sum.js", &format!("// Adds two numbers.\n{code}"));
    let sha = org.commit(web, "Say what it does");
    let before = w.spent();
    assert_eq!(w.agent_pushes(), None, "nothing got worse");
    assert_eq!(w.spent_since(before).calls, 2 * ONE_SIDE);
    org.push(web);
    let pr = w.open_pr("comment");
    w.is_green(&sha, pr);
    let eval = w.eval_of(&sha);
    assert_eq!(eval["verdict"], "passed", "{eval:#}");
    assert_eq!(eval["head_bp"], 10_000, "{eval:#}");
    // So that the next change is measured against a commit that nobody has measured yet.
    org.gh.merge(web.slug, pr).expect("merge the comment");

    // The provider heard the org's key each time, and neither computer has it.
    for machine in [&org.machine, &w.host.machine] {
        let found = files_with(machine.root.path(), PROVIDER_KEY);
        assert_eq!(found, Vec::<PathBuf>::new(), "the provider's key");
    }
}

/// The files under `dir` that contain `secret`. The programs themselves are left out.
fn files_with(dir: &Path, secret: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut folders = vec![dir.to_path_buf()];
    let mut read = 0;
    while let Some(folder) = folders.pop() {
        // A file can go away while this looks: background senders tidy up after themselves.
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                if path != dir.join("bin") {
                    folders.push(path);
                }
            } else if let Ok(bytes) = std::fs::read(&path) {
                read += 1;
                if bytes.windows(secret.len()).any(|w| w == secret.as_bytes()) {
                    found.push(path);
                }
            }
        }
    }
    assert!(read > 0, "nothing to look at in {}", dir.display());
    found
}

/// 2 and 3. A worse prompt is caught, and costs what it may.
fn regression(w: &World) -> u64 {
    let (org, web) = (&w.org, &w.web);
    org.branch(web, "prompt");
    web.write("prompt.txt", BAD_PROMPT);
    let sha = org.commit(web, "Shorten the prompt");
    let (before, receipts) = (w.spent(), operator::receipts(&w.org));

    let digest = w.agent_pushes().expect("the push is held up");
    note(&format!("--- the digest ---\n{digest}---"));
    assert!(digest.contains("REGRESSED"), "{digest}");
    assert!(digest.contains("100% → 60%"), "{digest}");
    let chars = digest.chars().count();
    assert!(chars <= 1600, "{chars} characters:\n{digest}");

    w.push_anyway();
    let pr = w.open_pr("prompt");
    w.settles(&sha, &["failure"], "answers");
    w.is_blocked(pr);
    let eval = w.eval_of(&sha);
    assert_eq!(eval["verdict"], "regressed", "{eval:#}");
    assert_eq!(
        (&eval["base_bp"], &eval["head_bp"]),
        (&json!(10_000), &json!(6_000)),
        "{eval:#}"
    );

    // Both sides were measured once, and the server counted what the provider billed.
    let spent = w.spent_since(before);
    assert!(spent.tokens <= BUDGET, "{spent:?}");
    assert_eq!(spent.calls, 2 * ONE_SIDE);
    assert_eq!(eval["tokens"], spent.tokens, "{eval:#}");
    let counted = operator::receipts(&w.org) - receipts;
    assert_eq!(counted, spent.tokens, "the server's receipts");

    // The next push pays only for its own side.
    web.write("NOTES.md", "The prompt is shorter now.\n");
    let sha = org.commit(web, "Take a note");
    let before = w.spent();
    let digest = w.agent_pushes().expect("it is no better");
    assert!(digest.contains("REGRESSED"), "{digest}");
    assert_eq!(
        w.spent_since(before),
        Spent {
            calls: ONE_SIDE,
            tokens: ONE_SIDE as u64 * TOKENS
        }
    );
    w.push_anyway();
    w.settles(&sha, &["failure"], "answers");
    w.is_blocked(pr);
    pr
}

/// Step 4: Without enough money there is no answer, and no answer is no pass. The change is a good one,
/// so nothing but the budget can make it red. The budget is that of one run: `preci verify` measures
/// the change again, and may spend as much as the `preci run` before it.
fn spent_budget(w: &World) {
    let (org, web) = (&w.org, &w.web);
    let line = |tokens: u64| format!("budget: {{ tokens: {tokens} }}");
    w.change_policy("less-money", &line(BUDGET), &line(SMALL_BUDGET));

    org.branch(web, "poor");
    web.write("NOTES.md", "Nothing about the prompt.\n");
    let sha = org.commit(web, "Take a note");
    let before = w.spent();
    let out = org.preci(&web.dir, &["run", "--agent"]);
    let digest = text(&out);
    assert_eq!(out.status.code(), Some(1), "{digest}");
    assert!(digest.contains("PARTIAL"), "{digest}");
    assert!(digest.contains("5000 tokens"), "{digest}");
    let spent = w.spent_since(before);
    assert!(
        spent.calls > 0 && spent.tokens <= SMALL_BUDGET,
        "{spent:?}\n{digest}"
    );

    org.push(web);
    let pr = w.open_pr("poor");
    let before = w.spent();
    org.verify(web, 1);
    let spent = w.spent_since(before);
    assert!(spent.calls > 0 && spent.tokens <= SMALL_BUDGET, "{spent:?}");
    w.settles(&sha, &["failure"], "answers");
    w.is_blocked(pr);
    let eval = w.eval_of(&sha);
    assert_eq!(eval["verdict"], "partial", "{eval:#}");

    w.change_policy("money-again", &line(SMALL_BUDGET), &line(BUDGET));
}

/// The laptop does nothing of the heavy check: no process, and no log of it.
#[track_caller]
fn laptop_is_free(w: &World) {
    let heavy = |machine: &Machine| {
        let mut all = processes(machine);
        all.retain(|(_, command)| {
            command.contains(&format!("bin/{HEAVY}")) || command.contains(&format!("bin\\{HEAVY}"))
        });
        all
    };
    assert_eq!(heavy(&w.org.machine), [], "heavy runs on the laptop");
    assert_ne!(heavy(&w.host.machine), [], "heavy doesn't run on the host");
    let mut folders = vec![w.web.dir.join(".git/preci/runs")];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                folders.push(entry.path());
            } else if name.contains("heavy") {
                let log = std::fs::read_to_string(entry.path()).unwrap_or_default();
                // The digest that the host sent for an earlier commit says where it ran.
                assert!(log.contains(HOST_NAME), "{}: {log}", entry.path().display());
            }
        }
    }
}

/// Step 5: The heavy check runs on the host, and the laptop is free meanwhile.
fn heavy_check(w: &World, wrong: &mut Wrong) {
    let (org, web) = (&w.org, &w.web);
    org.branch(web, "heavy");
    web.write("src/heavy.js", "exports.ok = true;\n");
    let sha = org.commit(web, "Add a heavy part");
    let (laptop, dir) = (&org.machine, &web.dir);
    std::thread::scope(|scope| {
        let held = w.gate.hold();
        let agent = scope.spawn(move || laptop.pre_tool_use(dir, "git push origin HEAD"));
        until("the heavy check starts", || {
            assert!(!agent.is_finished(), "the push didn't wait for the host");
            w.gate.started().exists().then_some(())
        });
        laptop_is_free(w);
        let lint = org.says(dir, 0, &["run", "--only", "lint"]);
        assert!(!lint.contains("heavy"), "{lint}");
        let refs = w.host_refs(web);
        assert!(
            refs.contains(&sha),
            "how the commit got to the host: {refs}"
        );
        assert!(
            !agent.is_finished(),
            "the heavy check was held all the time"
        );
        assert!(!w.gate.released().exists());
        drop(held);
        let said = agent.join().expect("the agent's push");
        assert_eq!(said, None, "the push is let through");
    });
    org.push(web);
    let pr = w.open_pr("heavy");
    w.is_green(&sha, pr);
    assert_eq!(w.host_refs(web), "", "left on the remote");
    wrong.case("the summary names the host", || {
        let check = org.verified(web, &sha).expect("a check");
        assert!(plain(&check.summary).contains(HOST_NAME), "{check:#?}");
    });
}

/// The true result of this computer for one commit, and what is needed to sign another one. Each
/// false claim is about a commit of its own, so that no other claim can have made it red or green.
struct Claim<'a> {
    org: &'a Org,
    name: RepoName,
    sha: String,
    truth: Envelope,
}

impl<'a> Claim<'a> {
    /// Commits a harmless file on a new branch and verifies it, without sending the result.
    fn new(org: &'a Org, repo: &Repo, name: &str, branch: &str) -> Claim<'a> {
        org.branch(repo, branch);
        repo.write(&format!("src/{branch}.js"), "exports.ok = true;\n");
        let sha = org.commit(repo, "Add a file");
        let truth = org.unsent_result(repo);
        Claim {
            org,
            name: RepoName::parse(name).expect("a repo name"),
            sha,
            truth,
        }
    }

    fn found(&self) -> RunPredicate {
        let run = open_run(&self.truth, &self.org.device_key().public());
        run.expect("the result of this computer").predicate
    }

    /// Sends a result that this computer signed with its real key, but that says something else.
    #[track_caller]
    fn send_edited(&self, edit: impl FnOnce(&mut RunPredicate)) {
        let mut found = self.found();
        let true_one = found.clone();
        edit(&mut found);
        assert_ne!(found, true_one, "nothing was edited");
        found.nonce = (self.org.client().nonce(&self.name, &self.sha))
            .expect("a nonce")
            .nonce;
        let key = self.org.device_key();
        self.send(&sign_run(&self.name.to_string(), &self.sha, &found, &key));
    }

    #[track_caller]
    fn send(&self, envelope: &Envelope) {
        let answer = self.org.client().submit(envelope, "").expect("an answer");
        assert!(answer.accepted, "it is kept and judged: {answer:?}");
    }
}

fn outcome<'a>(
    found: &'a mut RunPredicate,
    name: &str,
) -> &'a mut preci_attest::statement::CheckOutcome {
    let mut checks = found.checks.iter_mut();
    checks.find(|c| c.name == name).expect("the check")
}

fn proxy_runs(found: &mut RunPredicate) -> &mut Vec<String> {
    let eval = outcome(found, "answers").eval.as_mut();
    &mut eval.expect("an eval").proxy_runs
}

/// Step 6: Everything that must not turn a pull request green.
fn host_dies(w: &mut World) {
    w.org.branch(&w.web, "unplugged");
    w.web.write("src/unplugged.js", "exports.ok = true;\n");
    let sha = w.org.commit(&w.web, "Add a file");
    w.org.push(&w.web);
    let pr = w.open_pr("unplugged");
    let before = w.spent();
    let (gate, host) = (&w.gate, &mut w.host);
    let (laptop, dir) = (&w.org.machine, &w.web.dir);
    let out = std::thread::scope(|scope| {
        let held = gate.hold();
        let verify = scope.spawn(move || {
            let mut verify = laptop.command(&laptop.preci);
            verify.arg("verify").current_dir(dir);
            verify.stdin(std::process::Stdio::null());
            verify.output().expect("run preci verify")
        });
        until("the heavy check starts", || {
            assert!(!verify.is_finished(), "it didn't wait for the host");
            gate.started().exists().then_some(())
        });
        host.kill();
        // The gate stays shut: nobody is there to go through it. The lease of a host is a minute,
        // and then the check waits for another host as long as the policy says.
        let started = Instant::now();
        while !verify.is_finished() {
            let limit = Duration::from_secs(300);
            assert!(started.elapsed() < limit, "the laptop waits for ever");
            std::thread::sleep(Duration::from_millis(100));
        }
        drop(held);
        verify.join().expect("preci verify")
    });
    let said = text(&out);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(said.contains("heavy"), "{said}");
    assert_eq!(w.spent_since(before).calls, 0, "no eval after a lost host");
    w.is_red(&sha, pr, "heavy");
    assert_eq!(w.host_refs(&w.web), "", "left on the remote");
}

/// What the true result of the same commit needs after a false claim.
enum Truth {
    /// The host's result in the claim didn't count, so the true result can still use it.
    AsItWas,
    /// The claim used up the host's result, which counts for one submission only.
    MeasuredAgain,
}

/// Results that were signed with the right key, but claim what nobody proved.
fn false_claims(w: &World, wrong: &mut Wrong) {
    let (org, web) = (&w.org, &w.web);
    let mut claim = |name, branch: &str, what: &str, truth, edit: &dyn Fn(&mut RunPredicate)| {
        wrong.case(name, || {
            let claim = Claim::new(org, web, WEB, branch);
            org.push(web);
            let pr = w.open_pr(branch);
            org.wait_verified(web, &claim.sha, None, "Waiting for a local result.");
            claim.send_edited(edit);
            w.is_red(&claim.sha, pr, what);
            // The same commit with the true result: only the edit made it red.
            claim.send(&claim.truth);
            if let Truth::MeasuredAgain = truth {
                w.is_red(&claim.sha, pr, "already used by another one");
                org.verify(web, 0);
            }
            w.is_green(&claim.sha, pr);
        });
    };
    // The laptop says itself what the host should have said.
    claim(
        "the laptop signs for the host",
        "signed",
        "The signature on a build host's result isn't valid",
        Truth::AsItWas,
        &|found| {
            let [host] = found.host_runs.as_slice() else {
                panic!("{} results of hosts", found.host_runs.len());
            };
            let (commit, by_host) = unchecked(host).expect("a statement");
            found.host_runs = vec![sign_run(WEB, &commit, &by_host, &org.device_key())];
        },
    );
    // The calls were made, but for another commit.
    let mut earlier = Claim::new(org, web, WEB, "earlier").found();
    let earlier = std::mem::take(proxy_runs(&mut earlier));
    assert!(!earlier.is_empty(), "the eval names its receipts");
    claim(
        "the receipts of another commit",
        "receipts",
        "a run that the result names was for another commit",
        Truth::MeasuredAgain,
        &|found| {
            assert_eq!(proxy_runs(found).len(), earlier.len());
            proxy_runs(found).clone_from(&earlier);
        },
    );
    // Nobody put this test on the org's list.
    claim(
        "a quarantine that isn't in the policy",
        "quarantine",
        "lint",
        Truth::MeasuredAgain,
        &|found| {
            outcome(found, "lint").quarantined = vec!["style › no spaces".into()];
        },
    );
}

/// Somebody makes the heavy check easy. The host doesn't care.
fn edited_command(w: &World) {
    let (org, web) = (&w.org, &w.web);
    org.branch(web, "easy");
    let config = web.read(".preci.yml");
    let mine = org.machine.root.path().join("the-edited-command-ran");
    let edited = format!(
        "checks:\n  heavy:\n    run: [{HEAVY}, --touch-file, {}]\n    where: host\n    host: {{ labels: [big] }}\n",
        json!(slashes(&mine))
    );
    web.write(".preci.yml", &format!("{config}{edited}"));
    let sha = org.commit(web, "Make it easy");
    org.push(web);
    let pr = w.open_pr("easy");

    let _ = std::fs::remove_file(w.gate.started());
    org.verify(web, 2);
    assert!(
        w.gate.started().exists(),
        "the host ran the approved command"
    );
    assert!(!mine.exists(), "the host ran a command from the commit");
    w.is_red(&sha, pr, ".preci.yml");
}

/// On GitLab and Bitbucket a claim needs the same proof.
fn on_another_forge(w: &World, forge: &ForgeRepo, wrong: &mut Wrong) {
    let (org, repo) = (&w.org, &forge.repo);
    let mut claim = |name, branch: &str, what: &str, truth, edit: &dyn Fn(&mut RunPredicate)| {
        wrong.case(name, || {
            let claim = Claim::new(org, repo, forge.name, branch);
            let pr = forge.push_and_open(org, branch);
            claim.send_edited(edit);
            forge.wait_shown(&claim.sha, Shown::Red, what);
            if let Some(answer) = forge.mergeable(pr) {
                answer.expect_err("must stay blocked");
            }
            claim.send(&claim.truth);
            if let Truth::MeasuredAgain = truth {
                forge.wait_shown(&claim.sha, Shown::Red, "already used by another one");
                org.says(&repo.dir, 0, &["verify"]);
            }
            forge.wait_shown(&claim.sha, Shown::Green, "");
        });
    };
    let [host, receipts] = match forge.name {
        ForgeRepo::GITLAB => ["no host result, on GitLab", "no receipts, on GitLab"],
        _ => ["no host result, on Bitbucket", "no receipts, on Bitbucket"],
    };
    claim(host, "no-host", "heavy", Truth::AsItWas, &|found| {
        found.host_runs.clear();
    });

    claim(
        receipts,
        "no-receipts",
        "answers",
        Truth::MeasuredAgain,
        &|found| proxy_runs(found).clear(),
    );
    assert_eq!(w.host_refs(repo), "", "left on the remote");
    assert_eq!(forge.unknown_requests(), Vec::<String>::new());
}

#[test]
#[ignore = "slow, needs node: cargo test -p preci-e2e --test phase3 -- --include-ignored"]
fn phase3_exit() {
    let now = Instant::now();
    let mut steps = Steps {
        started: now,
        last: now,
    };
    let mut w = set_up();
    steps.done("set up", &w.llm);
    harmless_change(&w);
    steps.done("1. a harmless change is green", &w.llm);

    regression(&w);
    steps.done("2, 3. a regression is caught within the budget", &w.llm);
    spent_budget(&w);
    steps.done("4. a spent budget is no pass", &w.llm);
    let mut wrong = Wrong::default();
    heavy_check(&w, &mut wrong);
    steps.done("5. the heavy check runs on the host", &w.llm);

    wrong.case("the host dies", || host_dies(&mut w));
    if !w.host.runs() {
        w.host.start();
    }
    steps.done("6. the host dies", &w.llm);
    false_claims(&w, &mut wrong);
    steps.done("6. false claims", &w.llm);
    wrong.case("an edited command", || edited_command(&w));
    steps.done("6. an edited command", &w.llm);
    let files = [
        (".preci.yml", w.web.read(".preci.yml")),
        ("package.json", w.web.read("package.json")),
        ("package-lock.json", w.web.read("package-lock.json")),
        ("prompt.txt", GOOD_PROMPT.to_string()),
        ("src/sum.js", w.web.read("src/sum.js")),
    ];
    let config = files[0].1.split("checks:\n").next().expect("the org");
    let mut files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
    files[0].1 = config;
    let gitlab = ForgeRepo::gitlab(&w.org, &files);
    let bitbucket = ForgeRepo::bitbucket(&w.org, &files);
    // These change settings that a computer has only once, so one after the other.
    for forge in [&gitlab, &bitbucket] {
        w.host.can_fetch(&forge.repo, &forge.address());
        w.org.approve_commands(&forge.repo);
    }
    // Each has a repo, a clone and a stub of its own, so they don't wait for each other.
    let judge = |forge| {
        let mut wrong = Wrong::default();
        on_another_forge(&w, forge, &mut wrong);
        wrong.0
    };
    std::thread::scope(|scope| {
        let other = scope.spawn(|| judge(&gitlab));
        wrong.0.extend(judge(&bitbucket));
        wrong.0.extend(other.join().expect("GitLab's cases"));
    });
    steps.done("6. claims on GitLab and Bitbucket", &w.llm);

    assert_eq!(w.org.gh.unknown_requests(), Vec::<String>::new());
    // Every call came through the org's proxy, to an address that the provider has.
    let bearer = format!("Bearer {PROVIDER_KEY}");
    for call in w.llm.calls() {
        assert_eq!(
            (
                call.path.as_str(),
                call.status,
                call.header("authorization")
            ),
            ("/v1/messages", 200, Some(bearer.as_str())),
            "{call:?}"
        );
    }
    w.host.stop();
    all_ended(&w.host.machine);
    all_ended(&w.org.machine);
    note(&format!(
        "{:>7.1}s  in all",
        steps.started.elapsed().as_secs_f64()
    ));
    assert_eq!(wrong.0, Vec::<&str>::new(), "these cases went wrong");
}
