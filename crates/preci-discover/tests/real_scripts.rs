//! A script is judged by what it runs, whatever it is called.

mod common;

use common::{CI, found, held, here, job};

fn package(scripts: &[(&str, &str)]) -> String {
    let scripts: serde_json::Map<_, _> = scripts
        .iter()
        .map(|(name, run)| ((*name).to_string(), serde_json::Value::from(*run)))
        .collect();
    serde_json::json!({ "scripts": scripts }).to_string()
}

/// The reason for `npm test` with this script. `here` when it runs.
fn npm_test(script: &str) -> String {
    let package = package(&[("test", script)]);
    let ci = job("", &["run: npm test"]);
    let files = [(CI, &*ci), ("package.json", &*package)];
    match here(&files).is_empty() {
        true => held(&files)[0].split(": ").last().unwrap().to_string(),
        false => "here".into(),
    }
}

#[test]
fn tests_that_need_a_browser_or_an_app_are_only_offered() {
    for script in [
        "playwright test",
        "npx playwright test --project=chromium",
        "cypress run",
        "start-server-and-test dev 3000 'cypress run'",
        "wdio run wdio.conf.js",
        "detox test",
        "vitest run --browser",
        "testcafe chrome tests",
        "vitest run -c vitest.config.e2e.ts",
        "nightwatch",
    ] {
        assert_eq!(npm_test(script), "EndToEnd", "{script}");
    }
    for script in [
        "vitest run",
        "vitest run --exclude tests/e2e",
        "jest --ci",
        "node --test",
        "mocha",
    ] {
        assert_eq!(npm_test(script), "here", "{script}");
    }
    // A file counts by its name, if it is there.
    let ci = job("", &["run: npm test"]);
    let package = package(&[("test", "tsx run-tests.ts")]);
    let files = [(CI, &*ci), ("package.json", &*package)];
    assert_eq!(here(&files), [""; 0]);
    let there = [&files[..], &[("run-tests.ts", "import './a.test';\n")]].concat();
    assert_eq!(here(&there), [""; 0]);
    assert_eq!(held(&there), ["j/npm-test: Unclear", "test: Unclear"]);
    let ci = job(
        "",
        &[
            "run: npx playwright test",
            "run: npm run test:e2e",
            "run: npm run e2e -- --reporter=list",
            "run: yarn cypress run",
            "run: pnpm playwright test",
            "run: bin/rails db:test:prepare test test:system",
        ],
    );
    assert_eq!(here(&[(CI, &ci)]), [""; 0]);
}

#[test]
fn tests_that_change_a_database_are_only_offered() {
    for script in [
        "docker compose up -d && jest",
        "docker-compose -f test.yml up -d db && vitest run",
        "prisma migrate reset --force && jest",
        "prisma db push && jest",
        "prisma db seed && jest",
        "npx drizzle-kit push && vitest run",
        "typeorm migration:run && jest",
        "knex migrate:latest && mocha",
        "sequelize db:migrate && mocha",
        "supabase db reset && vitest run",
        "dotenv -e .env.production -- jest",
    ] {
        let why = npm_test(script);
        assert!(
            ["Services", "RealUsers", "Data"].contains(&&*why),
            "{script}: {why}"
        );
    }
    assert_eq!(npm_test("prisma generate && jest"), "Unclear");
    // The same as a step of its own: what runs in the image isn't read.
    assert_eq!(npm_test("docker run --rm acme/tests"), "Unclear");
}

/// It would never end.
#[test]
fn a_script_that_waits_for_changes_is_no_check() {
    for script in [
        "vitest --watch",
        "jest --watchAll",
        "tsc -w",
        "next dev",
        "nodemon x.js",
    ] {
        assert_eq!(npm_test(script), "Unclear", "{script}");
    }
}

#[test]
fn a_ci_script_is_an_entry_point_only_if_all_of_it_can_run_here() {
    let good = package(&[
        ("ci", "npm run lint && npm test"),
        ("lint", "eslint ."),
        ("test", "jest"),
    ]);
    assert_eq!(here(&[("package.json", &good)]), ["ci: npm run ci"]);

    let e2e = package(&[
        ("ci", "npm run build && npm run test:e2e"),
        ("test:e2e", "playwright test"),
        ("build", "next build"),
        ("lint", "eslint ."),
    ]);
    assert_eq!(here(&[("package.json", &e2e)]), ["lint: npm run lint"]);
}

#[test]
fn bin_ci_is_read() {
    let good = "#!/usr/bin/env bash\nset -e\nbundle exec rubocop\nbundle exec rspec\n";
    assert_eq!(here(&[("bin/ci", good)]), [""; 0]);
    assert_eq!(held(&[("bin/ci", good)]), ["ci: Unclear"]);
    for bad in [
        "#!/bin/sh\nnpm test && gh signoff\n",
        "#!/bin/sh\nnpm test\nnpm publish\n",
        "#!/bin/sh\ndocker compose up -d\nnpm test\n",
        "#!/bin/sh\nbin/rails db:reset\nbin/rails test\n",
        "#!/bin/sh\nnpx playwright test\n",
        "#!/bin/sh\ngit push origin HEAD\n",
    ] {
        assert_eq!(here(&[("bin/ci", bad)]), [""; 0], "{bad}");
    }
}

/// The `bin/ci` of Rails 8.1 takes its steps from `config/ci.rb`.
#[test]
fn the_steps_of_a_rails_ci_file() {
    let runner = "#!/usr/bin/env ruby\nrequire_relative \"../config/boot\"\nrequire \"active_support/continuous_integration\"\nCI = ActiveSupport::ContinuousIntegration\nrequire_relative \"../config/ci.rb\"\n";
    let steps = "\
CI.run do
  step \"Setup\", \"bin/setup --skip-server\"
  step \"Style: Ruby\", \"bin/rubocop\"
  step \"Security: Brakeman\", \"bin/brakeman --quiet --no-pager\"
  step \"Tests: Rails\", \"bin/rails test\"
  step \"Tests: System\", \"bin/rails test:system\"
  if Demo.paid?
    step \"Tests: Paid\", \"#{ENV_OF_TESTS} bin/rails test\"
  end
  step \"Tests: Models\", \"#{ENV_OF_TESTS} bin/rails test test/models\"
  step \"Tests: Jobs\", \"#{jobs_env} bin/rails test test/jobs\"
  if success?
    step \"Signoff\", \"gh signoff\"
  end
end
";
    let steps = format!("ENV_OF_TESTS = \"PAID=false\"\n{steps}");
    let steps = &steps[..];
    let files = [("bin/ci", runner), ("config/ci.rb", steps)];
    // It says to GitHub that all is well, so nobody is asked about it.
    assert_eq!(here(&files), [""; 0]);
    assert_eq!(held(&files), ["ci: Publishes"]);
    // Without that, a person is asked, and sees the steps.
    let steps = steps.replace("gh signoff", "bin/rails zeitwerk:check");
    let files = [("bin/ci", runner), ("config/ci.rb", &*steps)];
    assert_eq!(here(&files), [""; 0]);
    assert_eq!(held(&files), ["ci: Unclear"]);
    let all = found(&files);
    let offers = preci_discover::offers(&all);
    assert_eq!(offers.len(), 1, "{offers:?}");
    assert!(
        offers[0].script.iter().any(|t| t.contains("bin/rubocop")),
        "{offers:?}"
    );
}

#[test]
fn make_and_just_recipes_are_read() {
    // A person is asked about each of them.
    let make = "ci: lint test\nlint:\n\teslint .\ntest:\n\tdocker compose up -d\n\tgo test ./...\n";
    assert_eq!(here(&[("Makefile", make)]), [""; 0]);
    let make = "ci: lint test\nlint:\n\teslint .\ntest:\n\tgo test ./...\n";
    assert_eq!(here(&[("Makefile", make)]), [""; 0]);
    let fmt = "lint: fmt\n\tgolangci-lint run\nfmt:\n\tgofmt -w .\n";
    assert_eq!(here(&[("Makefile", fmt)]), [""; 0]);
    let just = "ci: lint\n    cargo publish\nlint:\n    cargo clippy\n";
    assert_eq!(here(&[("justfile", just)]), [""; 0]);
}

/// `turbo run test` runs the scripts of the packages.
#[test]
fn the_scripts_of_a_workspace_are_read() {
    let root = r#"{"workspaces":["packages/*"],"scripts":{"test":"turbo run test","lint":"turbo lint","fmt":"pnpm -r run fmt"}}"#;
    let files = |test: &'static str| {
        [
            ("package.json", root),
            ("packages/a/package.json", test),
            (
                "packages/b/package.json",
                r#"{"scripts":{"lint":"eslint ."}}"#,
            ),
        ]
    };
    let good = files(r#"{"scripts":{"test":"vitest run"}}"#);
    assert_eq!(here(&good), [""; 0]);
    let e2e = files(r#"{"scripts":{"test":"playwright test"}}"#);
    assert_eq!(here(&e2e), [""; 0]);
    let fix = files(r#"{"scripts":{"test":"vitest run","lint":"eslint . --fix"}}"#);
    assert_eq!(here(&fix), [""; 0]);
}
