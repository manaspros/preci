//! The `paths` of a workflow say whether its checks run. They don't say which files a check reads, so
//! no saved pass may depend on those files only.

use std::process::Output;

use preci_testkit::{FixtureRepo, fixture, preci_command, sandboxed};
use serde_json::Value;

const WORKFLOW: &str = "on:\n  push:\n    paths: ['web/**']\njobs:\n  web:\n    runs-on: ubuntu-latest\n    steps:\n      - run: node --test web/shared.test.js\n";

fn text(out: &Output) -> String {
    let (stdout, stderr) = (&out.stdout, &out.stderr);
    String::from_utf8_lossy(stdout).into_owned() + &String::from_utf8_lossy(stderr)
}

fn git(fx: &FixtureRepo, args: &[&str]) {
    let who = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    let mut git = sandboxed("git");
    let out = git.arg("-C").arg(fx.dir.path()).args(who).args(args);
    let out = out.output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", text(&out));
}

fn change(fx: &FixtureRepo, file: &str, content: &str) {
    fx.write(file, content);
    git(fx, &["add", "-A"]);
    git(fx, &["commit", "-q", "-m", "change"]);
}

fn run(fx: &FixtureRepo) -> (Option<i32>, Value) {
    let mut preci = preci_command();
    let out = preci.args(["run", "--json"]).current_dir(fx.dir.path());
    let out = out.output().unwrap();
    let report = serde_json::from_slice(&out.stdout);
    let report = report.unwrap_or_else(|e| panic!("{e}: {}", text(&out)));
    (out.status.code(), report)
}

#[test]
fn a_file_outside_the_filter_still_makes_a_saved_pass_old() {
    let fx = fixture("empty");
    fx.write(".github/workflows/web.yml", WORKFLOW);
    let test = "const text = require('fs').readFileSync('shared.txt', 'utf8');\nif (!text.includes('good')) throw new Error(text);\n";
    fx.write("web/shared.test.js", test);
    change(&fx, "shared.txt", "good\n");
    git(&fx, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(&fx, &["checkout", "-q", "-b", "feature"]);

    // The filter works: nothing in `web` changed.
    change(&fx, "docs.md", "text\n");
    let (_, report) = run(&fx);
    let status = &report["checks"][0]["status"];
    assert!(status["skipped"].is_string(), "{report}");

    change(&fx, "web/page.txt", "page\n");
    let (code, report) = run(&fx);
    assert_eq!(code, Some(0), "{report}");
    assert_eq!(report["checks"][0]["status"], "passed", "{report}");
    let (_, report) = run(&fx);
    assert_eq!(report["checks"][0]["status"], "cached", "{report}");

    change(&fx, "shared.txt", "bad\n");
    let (code, report) = run(&fx);
    assert_eq!(report["checks"][0]["status"], "failed", "{report}");
    assert_eq!(code, Some(1), "{report}");
}
