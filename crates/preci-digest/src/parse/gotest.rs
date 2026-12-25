//! `go test -json` (the test2json event stream).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use super::{Cx, Report, TestRun};

/// `calc_test.go:7: message`, the prefix `t.Errorf` and friends put on output lines.
static LOCATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*([^\s:]+\.go):(\d+):\s?(.*)$").expect("valid regex"));

/// `bad/f.go:3:23: cannot use ...`, as the compiler writes it.
static COMPILER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(.+?\.go):(\d+):(?:\d+:)? (.*)$").expect("valid regex"));

#[derive(Default)]
struct Entry {
    output: String,
    failed: bool,
    passed: bool,
    /// Passed, failed or skipped.
    ended: bool,
    /// The build that a package failed for. Its output comes under this name.
    build: Option<String>,
}

pub(super) fn parse(cx: &Cx, body: &[u8]) -> Option<Report> {
    let text = std::str::from_utf8(body).ok()?;
    // Keys keep first-seen order so failures come out in the order the run reported them.
    let mut order: Vec<(String, Option<String>)> = Vec::new();
    let mut entries: HashMap<(String, Option<String>), Entry> = HashMap::new();
    let mut builds: HashMap<String, String> = HashMap::new();
    let mut tests_run: u32 = 0;
    let mut saw_event = false;

    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        // go prints plain text for some build errors even under -json; skip anything that is
        // not an event.
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(action) = v.get("Action").and_then(Value::as_str) else {
            continue;
        };
        saw_event = true;
        if action == "build-output" {
            let of = v.get("ImportPath").and_then(Value::as_str).unwrap_or("");
            let said = v.get("Output").and_then(Value::as_str).unwrap_or("");
            builds.entry(of.to_string()).or_default().push_str(said);
            continue;
        }
        let Some(package) = v.get("Package").and_then(Value::as_str) else {
            continue;
        };
        let test = v.get("Test").and_then(Value::as_str).map(str::to_string);
        let key = (package.to_string(), test.clone());
        let entry = |entries: &mut HashMap<_, Entry>, order: &mut Vec<_>| {
            if !entries.contains_key(&key) {
                order.push(key.clone());
            }
            entries.entry(key.clone()).or_default();
        };
        match action {
            "output" => {
                entry(&mut entries, &mut order);
                if let Some(o) = v.get("Output").and_then(Value::as_str) {
                    entries.get_mut(&key)?.output.push_str(o);
                }
            }
            "pass" | "fail" => {
                entry(&mut entries, &mut order);
                if test.is_some() {
                    tests_run += 1;
                }
                let e = entries.get_mut(&key)?;
                e.ended = true;
                if action == "fail" {
                    e.failed = true;
                    let build = v.get("FailedBuild").and_then(Value::as_str);
                    e.build = build.map(str::to_string);
                } else {
                    e.passed = true;
                    // Only failures are reported; do not keep output of passing tests.
                    e.output = String::new();
                }
            }
            "run" | "start" | "pause" | "cont" | "bench" => {
                entry(&mut entries, &mut order);
                // With `-count`, a test runs again.
                entries.get_mut(&key)?.ended = false;
            }
            "skip" => {
                if let Some(e) = entries.get_mut(&key) {
                    e.ended = true;
                    e.output = String::new();
                }
            }
            _ => {}
        }
    }
    if !saw_event {
        return None;
    }

    // A panic or a timeout ends the whole package, and go sends no result for the tests that were
    // running. The one that go was printing for has the panic in its output.
    let ended_early: HashSet<String> = entries
        .iter()
        .filter(|((_, test), e)| test.is_none() && e.failed)
        .map(|((package, _), _)| package.clone())
        .collect();
    for ((package, test), e) in &mut entries {
        let stopped = test.is_some() && !e.ended && ended_early.contains(package);
        if stopped && e.output.lines().any(|l| l.starts_with("panic: ")) {
            e.failed = true;
            tests_run += 1;
        }
    }

    // Built once: failed (package, test) pairs' ancestors, and packages with a failed test.
    let mut failed_parents: HashSet<(&str, &str)> = HashSet::new();
    let mut packages_with_failed_test: HashSet<&str> = HashSet::new();
    for ((package, test), e) in &entries {
        let Some(test) = test else { continue };
        if !e.failed {
            continue;
        }
        packages_with_failed_test.insert(package);
        let mut name = test.as_str();
        while let Some((parent, _)) = name.rsplit_once('/') {
            failed_parents.insert((package, parent));
            name = parent;
        }
    }

    let mut failures = Vec::new();
    let mut tests = Vec::new();
    for key in order {
        let e = &entries[&key];
        if let (package, Some(name)) = &key
            && (e.failed || e.passed)
        {
            tests.push(TestRun {
                suite: package.clone(),
                name: name.clone(),
                failed: e.failed.then(|| format!("{package}.{name}")),
                ..TestRun::default()
            });
        }
        if !e.failed {
            continue;
        }
        let (package, test) = key;
        match test {
            Some(name) => {
                // A parent test fails when a subtest does; the subtest has the useful output.
                if failed_parents.contains(&(package.as_str(), name.as_str())) {
                    continue;
                }
                failures.push(test_failure(cx, &package, &name, &e.output));
            }
            None => {
                // Package-level failure. When tests already explain it there is nothing to add;
                // otherwise it is a build or setup failure.
                if !packages_with_failed_test.contains(package.as_str()) {
                    let build = e.build.as_ref().and_then(|b| builds.get(b));
                    failures.push(match build {
                        Some(said) => build_failure(cx, said),
                        None => package_failure(cx, &e.output),
                    });
                }
            }
        }
    }
    Some(Report {
        failures,
        tests_run: Some(tests_run),
        tests,
        ..Report::default()
    })
}

fn test_failure(cx: &Cx, package: &str, test: &str, output: &str) -> preci_core::report::Failure {
    // Drop go's own bookkeeping lines; what is left is what the test printed.
    let lines: Vec<&str> = output
        .lines()
        .filter(|l| {
            !(l.starts_with("=== ")
                || l.trim_start().starts_with("--- FAIL")
                || l.trim_start().starts_with("--- PASS"))
        })
        .collect();

    let mut file = None;
    let mut line = None;
    let mut message = String::new();
    if let Some((i, caps)) = lines
        .iter()
        .enumerate()
        .find_map(|(i, l)| LOCATION.captures(l).map(|c| (i, c)))
    {
        file = Some(go_file(cx, package, &caps[1]));
        line = caps[2].parse::<u32>().ok();
        message = caps[3].to_string();
        // Skip a message that is only a location (`t.Fatal` with text on the next line).
        if message.trim().is_empty() {
            message = lines.get(i + 1).copied().unwrap_or_default().to_string();
        }
    }
    if message.trim().is_empty() {
        message = lines
            .iter()
            .find(|l| !l.trim().is_empty())
            .copied()
            .unwrap_or("test failed")
            .to_string();
    }
    let detail = lines.join("\n");
    cx.failure(
        Some(format!("{package}.{test}")),
        file,
        line,
        &message,
        Some(&detail),
        None,
    )
}

/// The first error of the compiler. go names files as seen from the folder it runs in.
fn build_failure(cx: &Cx, said: &str) -> preci_core::report::Failure {
    let Some(at) = said.lines().find_map(|l| COMPILER.captures(l)) else {
        return package_failure(cx, said);
    };
    let (file, line) = (cx.path(&at[1]), at[2].parse().ok());
    cx.failure(None, Some(file), line, &at[3], Some(said), None)
}

fn package_failure(cx: &Cx, output: &str) -> preci_core::report::Failure {
    let message = output
        .lines()
        .find(|l| !l.trim().is_empty() && !l.starts_with("FAIL"))
        .or_else(|| output.lines().find(|l| !l.trim().is_empty()))
        .unwrap_or("package failed");
    cx.failure(None, None, None, message, Some(output), None)
}

/// go prints test files relative to the package directory; rebuild the repo-relative path from
/// the module path in `go.mod` when the repo root is known.
fn go_file(cx: &Cx, package: &str, name: &str) -> String {
    let name = name.replace('\\', "/");
    let Some(root) = cx.root() else {
        return name;
    };
    let Some(module) = module_path(root) else {
        return name;
    };
    match package.strip_prefix(module.as_str()) {
        Some("") => name,
        Some(rest) => format!("{}/{}", rest.trim_start_matches('/'), name),
        None => name,
    }
}

fn module_path(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(root.join("go.mod")).ok()?;
    text.lines()
        .find_map(|l| l.trim().strip_prefix("module "))
        .map(|m| m.trim().trim_matches('"').to_string())
}
