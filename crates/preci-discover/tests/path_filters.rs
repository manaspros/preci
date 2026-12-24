//! `on.*.paths` of a workflow becomes the `paths` of its checks, but only when that skips no check
//! that GitHub would run.

use preci_discover::discover;
use preci_testkit::fixture;

/// The `paths` that a check gets in a workflow with these triggers.
fn paths(on: &str) -> Vec<String> {
    let fx = fixture("empty");
    fx.write(
        ".github/workflows/web.yml",
        &format!(
            "on:\n{on}\njobs:\n  web:\n    runs-on: ubuntu-latest\n    steps:\n      - run: npm test\n      - run: npm run lint\n"
        ),
    );
    let checks = discover(&fx.repo).unwrap();
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[0].def.paths, checks[1].def.paths);
    checks[0].def.paths.clone()
}

#[test]
fn a_simple_list_is_taken_over() {
    let list = ["web/**", "package.json", "**.css"];
    for on in [
        "  push:\n    paths: ['web/**', package.json, '**.css']",
        "  pull_request:\n    branches: [main]\n    paths:\n      - web/**\n      - package.json\n      - '**.css'",
        // The same in both, in any order.
        "  push:\n    branches: [main]\n    paths: ['web/**', package.json, '**.css']\n  pull_request:\n    paths: ['**.css', package.json, 'web/**']",
        // Nobody starts these with a push.
        "  push:\n    paths: ['web/**', package.json, '**.css']\n  workflow_dispatch:\n  schedule:\n    - cron: '0 3 * * *'",
    ] {
        assert_eq!(paths(on), list, "{on}");
    }
    assert_eq!(paths("  push:\n    paths: web/**"), ["web/**"]);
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
        assert!(paths(on).is_empty(), "{on}: {:?}", paths(on));
    }
}

/// GitHub's `*` stops at a `/` and the one here doesn't, so this one runs a check more often.
#[test]
fn what_github_matches_is_matched_here_too() {
    use preci_core::git::Changed;
    let fx = fixture("empty");
    fx.write(
        ".github/workflows/web.yml",
        "on:\n  push:\n    paths: ['*.js', '**.css', 'docs/*', 'web/**', '**/README.md', 'a/**/b.txt']\njobs:\n  web:\n    steps:\n      - run: npm test\n",
    );
    let def = &discover(&fx.repo).unwrap()[0].def;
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
        let changed = Changed {
            files: [file.to_string()].into(),
            ..Changed::default()
        };
        assert!(preci_runner::cache::affected(def, &changed), "{file}");
    }
}
