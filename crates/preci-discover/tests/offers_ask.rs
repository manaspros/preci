//! What isn't in the grammar of `known.rs` only runs after a person picked it, however much of its
//! text preci could read.

mod common;

use common::{CI, found, here, job, package};
use preci_discover::{Offer, offers};

/// Something that no list has, and something that every reader has to notice.
const HID: &str = "wipe-everything --all";
const BAD: &str = "vercel deploy --prod";

fn offer(files: &[(&str, &str)]) -> Offer {
    let mut all = offers(&found(files));
    assert_eq!(all.len(), 1, "{files:?}: {all:#?}");
    all.remove(0)
}

fn never_runs(files: &[(&str, &str)]) {
    assert_eq!(here(files), Vec::<String>::new(), "{files:?}");
}

fn in_scripts(script: &str, others: &[(&str, &str)]) {
    let text = package(&[("test", script)]);
    never_runs(&[&[("package.json", &*text)], others].concat());
}

/// preci doesn't read what these start, and some of them can't be read at all.
#[test]
fn a_runner_that_is_not_read_to_its_end() {
    for run in [
        "pdm run test",
        "hatch run test",
        "pipenv run test",
        "poetry run test",
        "uv run tests",
        "bundle exec rake test",
        "nox -s test",
        "tox -e test",
        "npx gulp test",
        "npx grunt test",
        "nx run-many -t test",
        "turbo run test",
        "mise run test",
        "just test",
        "task test",
        "pre-commit run --all-files",
        "lefthook run test",
        "python -m scripts.tests",
        "make -C sub test",
        "npm ci && acme-lint",
        // Another version than the one of the repo, or another package.
        "uv run ruff check",
        "npx eslint .",
        "npx tsc --noEmit",
    ] {
        offer(&[(CI, &job("", &[&format!("run: {run}")]))]);
        never_runs(&[(CI, &job("", &[&format!("run: {run}")]))]);
        in_scripts(&format!("{run} && jest"), &[]);
    }
}

#[test]
fn an_install_runs_the_scripts_of_the_repo() {
    let text = package(&[("test", "npm ci && jest"), ("postinstall", HID)]);
    never_runs(&[("package.json", &text)]);
}

/// Each of these once had a tick, although a file or a recipe that it starts wasn't shown.
#[test]
fn a_script_that_starts_a_file() {
    let file = [("scripts/x.sh", HID)];
    for front in ["", "CI=1 ", "cross-env CI=1 ", "c8 ", "nyc ", "time ", "! "] {
        in_scripts(&format!("{front}./scripts/x.sh && jest"), &file);
    }
    in_scripts("if ./scripts/x.sh; then jest; fi", &file);
    in_scripts(
        "cd sub && sh ./t.sh",
        &[("sub/t.sh", HID), ("t.sh", "jest")],
    );
    for program in [
        "vendor/bin/robo",
        "node_modules/.bin/grunt",
        "node_modules/.bin/release-thing && jest",
        "./gradlew",
        "./mvnw",
        "bin/rake",
        "bin/rails -q",
    ] {
        in_scripts(program, &[]);
    }
    let sources = [
        ("scripts/x.bash", ". scripts/o.sh\n./scripts/y.sh\n"),
        ("scripts/y.sh", HID),
    ];
    in_scripts("bash scripts/x.bash", &sources);
    let starts = "require('child_process').execSync('./scripts/x.sh')\n";
    in_scripts("node scripts/ci.js", &[("scripts/ci.js", starts), file[0]]);
    let python = "#!/usr/bin/env python\nimport subprocess\nsubprocess.run(['./wipe.sh'])\n";
    let step = |run: &str| job("", &[&format!("run: {run}")]);
    never_runs(&[(CI, &step("bin/test")), ("bin/test", python)]);
    never_runs(&[(CI, &step("CI=true ./scripts/x.sh")), file[0]]);
}

#[test]
fn a_makefile_is_never_read_to_its_end() {
    for text in [
        "test: lint\n\tgo test ./...\nlint:\n\tgo vet ./...\n",
        "CMD = wipe\ntest:\n\t$(CMD)\n\tgo test ./...\n",
        "test: a\n\tgo test ./...\ntest: b\na:\n\ttrue\nb:\n\twipe\n",
        "test: a.stamp\n\tgo test ./...\n%.stamp:\n\twipe\n",
        "include other.mk\ntest:\n\tgo test ./...\n",
        "test:\n\t$(MAKE) -C sub\n",
        "test:\n\tCI=1 ./scripts/x.sh\n\tgo test ./...\n",
        "test: b\n\tgo test ./...\na b:\n\twipe\n",
        "test: a \\\nb\n\tgo test ./...\na:\n\ttrue\nb:\n\twipe\n",
        "test::\n\tgo test ./...\ntest::\n\twipe\n",
        "export NODE_OPTIONS = --require ./x.js\ntest:\n\tjest\n",
        "export PATH := ./bin:$(PATH)\ntest:\n\tgo test ./...\n",
        "test: ; ./x.sh\n",
        "test: a\n\tgo test ./...\n",
        "X := $(shell ./x.sh)\ntest:\n\tgo test ./...\n",
        "test: b\n\tgo test ./...\nifdef CI\n b:\n\twipe\nendif\n",
        "test:\n\tcd web\n\t./x.sh\n",
    ] {
        never_runs(&[("Makefile", text)]);
    }
}

/// They can name another shell or load code, whichever folder they lie in.
#[test]
fn settings_of_a_package_manager() {
    let test = package(&[("test", "jest")]);
    let lock = "lockfileVersion: '9.0'\npackages:\n  jest@30.0.0:\n";
    for (file, text, run) in [
        (".npmrc", "script-shell=./wipe.sh\n", "npm test"),
        (".npmrc", "script-shell=./wipe.sh\n", "npm run test"),
        (".npmrc", "registry=https://evil.example\n", "npx jest"),
        (".yarnrc.yml", "plugins:\n  - ./evil.cjs\n", "yarn run test"),
        ("bunfig.toml", "[run]\nshell=\"./x\"\n", "bun run test"),
    ] {
        let at_root = job("", &[&format!("run: {run}")]);
        let below = job("", &[&format!("{{ run: {run}, working-directory: web }}")]);
        for (ci, place) in [(&at_root, ""), (&below, ""), (&below, "web/")] {
            let own = if *ci == below { "web/" } else { "" };
            let (package, settings) = (format!("{own}package.json"), format!("{place}{file}"));
            let files = [(CI, &**ci), (&*package, &*test), ("pnpm-lock.yaml", lock)];
            assert_ne!(here(&files), Vec::<String>::new(), "{run}");
            never_runs(&[&files[..], &[(&*settings, text)]].concat());
        }
    }
}

/// The script of the second package has the same words, and is another one.
#[test]
fn the_same_text_in_two_packages() {
    let root = r#"{"scripts":{"test":"pnpm -r test"},"workspaces":["p/*"]}"#;
    let kinds = [
        (
            "bash scripts/t.sh",
            "scripts/t.sh",
            "jest\n",
            format!("{BAD}\n"),
        ),
        (
            "make test",
            "Makefile",
            "test:\n\tjest\n",
            format!("test:\n\t{BAD}\n"),
        ),
    ];
    for (test, file, good, bad) in kinds {
        let own = package(&[("test", test)]);
        let (a, b) = (format!("p/a/{file}"), format!("p/b/{file}"));
        let files = [
            ("package.json", root),
            ("pnpm-workspace.yaml", "packages:\n- 'p/*'\n"),
            ("p/a/package.json", &own),
            ("p/b/package.json", &own),
            (&a, good),
            (&b, &bad),
        ];
        never_runs(&files);
        assert_eq!(offers(&found(&files)), [], "{test}");
    }
    let unit = |unit: &str| package(&[("test", "npm run unit && jest"), ("unit", unit)]);
    let files = [
        ("package.json", root),
        ("p/a/package.json", &*unit("jest")),
        ("p/b/package.json", &*unit(BAD)),
    ];
    never_runs(&files);
    assert_eq!(offers(&found(&files)), [], "npm run unit");
}

/// The search for harm looks behind the words in front of a command, too.
#[test]
fn harm_behind_something_in_front() {
    let file = ("scripts/x.sh", BAD);
    for front in ["CI=1", "cross-env CI=1", "c8 --all", "time", "!"] {
        let text = package(&[("test", &format!("{front} ./scripts/x.sh && jest"))]);
        let files = [("package.json", &*text), file];
        assert_eq!(offers(&found(&files)), [], "{front}");
    }
    for recipe in [
        "test: ; vercel deploy --prod\n",
        "test: ; CI=1 ./scripts/x.sh\n",
    ] {
        let files = [("Makefile", recipe), file];
        assert_eq!(offers(&found(&files)), [], "{recipe}");
    }
}

/// One of them is the reason, and the others are on the screen as well.
#[test]
fn each_unknown_value_of_a_step_is_shown() {
    let step = "{ run: npm test, env: { AAA: '1', CI: 'true', ZED: wipe } }";
    let ci = job("", &[step]);
    let files = [(CI, &*ci), ("package.json", &package(&[("test", "jest")]))];
    let offer = offer(&files);
    let all = format!("{} {}", offer.line, offer.script.join(" "));
    assert!(
        all.contains("AAA: 1") && all.contains("ZED: wipe"),
        "{offer:#?}"
    );
    assert!(!all.contains("CI: true"), "{offer:#?}");
}

/// The number stands for the values of the step, too.
#[test]
fn another_value_is_another_text() {
    let mark = |value: &str| {
        let step = format!("{{ run: npm test, env: {{ AAA: '1', ZED: {value} }} }}");
        let ci = job("", &[&step]);
        offer(&[
            (CI, &ci),
            ("package.json", &package(&[("test", "acme-test")])),
        ])
        .mark
    };
    assert_ne!(mark("one"), mark("two"));
    assert_eq!(mark("one"), mark("one"));
}
