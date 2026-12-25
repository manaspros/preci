//! A repo that is laid out to be slow doesn't hold up a push.

mod common;

use std::time::{Duration, Instant};

use common::{CI, job};
use preci_discover::discover;
use preci_testkit::fixture;

const MOST: Duration = Duration::from_secs(2);

#[track_caller]
fn quick(files: &[(&str, &str)]) -> Vec<String> {
    let fx = fixture("empty");
    for (path, text) in files {
        fx.write(path, text);
    }
    let start = Instant::now();
    let found = discover(&fx.repo).unwrap_or_default();
    assert!(start.elapsed() < MOST, "{:?}", start.elapsed());
    let runs = found
        .iter()
        .filter(|c| c.def.r#where == preci_core::config::Where::Local);
    runs.map(|c| c.def.run.join(" ")).collect()
}

#[test]
fn a_workspace_with_many_stars() {
    let stars = format!("{}/nothing*", vec!["**"; 40].join("/"));
    let root = format!(r#"{{"workspaces":["{stars}"],"scripts":{{"test":"pnpm -r test"}}}}"#);
    let ci = job("", &["run: pnpm -r run test"]);
    let mut files = vec![("package.json".to_string(), root), (CI.to_string(), ci)];
    for a in 0..4 {
        for b in 0..4 {
            for c in 0..4 {
                files.push((format!("a{a}/b{b}/c{c}/x.txt"), String::new()));
            }
        }
    }
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (&**p, &**t)).collect();
    quick(&files);
}

#[test]
fn a_thousand_equal_steps() {
    let steps = vec!["run: npx eslint ."; 1000];
    let ci = job("", &steps);
    let runs = quick(&[(CI, &ci)]);
    assert!(!runs.is_empty());
}

#[test]
fn a_makefile_with_thousands_of_variables() {
    let mut text: String = (0..4000).map(|i| format!("V{i} = value{i}\n")).collect();
    for i in 0..390 {
        text.push_str(&format!(
            "t{i}: t{}\n\techo $(V{i}) $(V{})\n",
            i + 1,
            3999 - i
        ));
    }
    text.push_str("t390:\n\techo done\ntest: t0\n\tgo test ./...\n");
    quick(&[("Makefile", &text), ("go.mod", "module x\n")]);
}

#[test]
fn variables_that_grow() {
    let mut text = String::from("V0 = xxxxxxxxxx\n");
    for i in 1..60 {
        text.push_str(&format!("V{i} = $(V{0})$(V{0})\n", i - 1));
    }
    text.push_str("test:\n\techo $(V59)\n\tgo test ./...\n");
    assert_eq!(quick(&[("Makefile", &text)]), [""; 0]);
}

#[test]
fn a_huge_script() {
    let huge = format!("#!/bin/sh\n{}", "npx eslint .\n".repeat(1_000_000));
    assert_eq!(quick(&[("bin/ci", &huge)]), [""; 0]);
}

#[test]
fn brackets_in_brackets() {
    let deep = format!(
        "#!/bin/sh\n{}true{}\n",
        "(".repeat(50_000),
        ")".repeat(50_000)
    );
    assert_eq!(quick(&[("bin/ci", &deep)]), [""; 0]);
}

#[test]
fn a_long_chain_of_programs() {
    let chain = format!("#!/bin/sh\n{}eslint .\n", "env ".repeat(20_000));
    assert_eq!(quick(&[("bin/ci", &chain)]), [""; 0]);
}
