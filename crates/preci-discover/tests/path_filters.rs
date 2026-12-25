//! `on.*.paths` of a workflow becomes the `when` of its checks, but only when that skips no check
//! that GitHub would run. It never says which files a saved pass depends on.

use preci_discover::discover;
use preci_testkit::fixture;

/// The condition that a check gets in a workflow with these triggers.
fn when(on: &str) -> Option<String> {
    let fx = fixture("empty");
    fx.write(
        ".github/workflows/web.yml",
        &format!(
            "on:\n{on}\njobs:\n  web:\n    runs-on: ubuntu-latest\n    steps:\n      - run: npm test\n      - run: npm run lint\n"
        ),
    );
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[0].def.when, checks[1].def.when);
    for check in &checks {
        assert!(check.def.paths.is_empty(), "{:?}", check.def.paths);
    }
    checks[0].def.when.clone()
}

#[test]
fn a_simple_list_is_taken_over() {
    let list = "files.exists(f, f.matches('^(web/.*|package[.]json|.*[.]css)$'))";
    for on in [
        "  push:\n    paths: ['web/**', package.json, '**.css']",
        "  pull_request:\n    branches: [main]\n    paths:\n      - web/**\n      - package.json\n      - '**.css'",
        // The same in both, in any order.
        "  push:\n    branches: [main]\n    paths: ['web/**', package.json, '**.css']\n  pull_request:\n    paths: ['**.css', package.json, 'web/**']",
        // Nobody starts these with a push.
        "  push:\n    paths: ['web/**', package.json, '**.css']\n  workflow_dispatch:\n  schedule:\n    - cron: '0 3 * * *'",
    ] {
        let mut parts: Vec<String> = Vec::new();
        for text in [when(on).unwrap(), list.to_string()] {
            // In any order.
            let inside = text.split_once("^(").unwrap().1.split_once(")$").unwrap().0;
            let mut sorted: Vec<&str> = inside.split('|').collect();
            sorted.sort_unstable();
            parts.push(text.replace(inside, &sorted.join("|")));
        }
        assert_eq!(parts[0], parts[1], "{on}");
    }
    assert_eq!(
        when("  push:\n    paths: web/**").as_deref(),
        Some("files.exists(f, f.matches('^(web/.*)$'))")
    );
}

#[test]
fn a_filter_that_could_skip_too_much_is_left_out() {
    for on in [
        "  push:",
        "  push:\n    paths-ignore: ['docs/**']",
        // One of the two has no filter, or another one.
        "  push:\n    paths: ['web/**']\n  pull_request:",
        "  push:\n    paths: ['web/**']\n  pull_request:\n    paths: ['web/**', 'api/**']",
        "  push:\n    paths: ['web/**']\n  pull_request:\n    paths-ignore: ['docs/**']",
        // GitHub also starts it in the merge queue, whatever changed.
        "  pull_request:\n    paths: ['web/**']\n  merge_group:",
        // Exceptions, and signs that mean something else to GitHub than here.
        "  push:\n    paths: ['web/**', '!web/docs/**']",
        "  push:\n    paths: ['web/**', '*.jsx?']",
        "  push:\n    paths: ['web/**', 'v[12]/**']",
        "  push:\n    paths: ['web/**', 'a+/**']",
        "  push:\n    paths: ['web/**', '{a,b}/**']",
        "  push:\n    paths: ['web/**', 'a\\b']",
        "  push:\n    paths: ['web/**', '${{ github.ref }}']",
        "  push:\n    paths: []",
        "  push:\n    paths: ['web/**', 7]",
    ] {
        assert_eq!(when(on), None, "{on}");
    }
}

/// GitHub's `*` stops at a `/` and the one here doesn't, so this one runs a check more often.
#[test]
fn what_github_matches_is_matched_here_too() {
    use preci_when::{Change, When};
    let fx = fixture("empty");
    fx.write(
        ".github/workflows/web.yml",
        "on:\n  push:\n    paths: ['*.js', '**.css', 'docs/*', 'web/**', '**/README.md', 'a/**/b.txt']\njobs:\n  web:\n    steps:\n      - run: npm test\n",
    );
    let when = discover(&fx.repo).unwrap()[0].def.when.clone().unwrap();
    let when = When::parse(&when).unwrap();
    let runs = |file: &str| {
        when.holds(&Change {
            repo: String::new(),
            branch: String::new(),
            files: Some(vec![file.to_string()]),
        })
    };
    for file in [
        "app.js",
        "x.css",
        "deep/er/x.css",
        "docs/a.md",
        "web/a/b/c.ts",
        "web/.hidden",
        "README.md",
        "x/README.md",
        "a/b.txt",
        "a/x/y/b.txt",
    ] {
        assert!(runs(file), "{file}");
    }
    for file in ["app.jsx", "app_js", "docs.md", "xweb/a", "a/b.txt.md"] {
        assert!(!runs(file), "{file}");
    }
}
