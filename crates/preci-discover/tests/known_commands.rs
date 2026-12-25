//! preci runs a command unasked only when it knows every command in it, also in the scripts of the
//! repo, through every level. Nothing here is ever run.

mod common;

use common::{CI, here, job, package};
use preci_discover::{Note, Offer, Why, discover, offers, pick};
use preci_testkit::fixture;

/// Only GitHub can run this, so all that runs here comes from the scripts of the repo.
fn action() -> String {
    job("", &["uses: acme/test-everything@v1"])
}

type Files<'a> = &'a [(&'a str, &'a str)];

fn all(files: Files) -> Vec<preci_discover::DiscoveredCheck> {
    let fx = fixture("empty");
    fx.write(CI, &action());
    for (path, text) in files {
        fx.write(path, text);
    }
    discover(&fx.repo).unwrap()
}

/// What is wrong when a script does harm: it runs, it is offered, it can be picked by its name, or
/// nobody says why it stays out.
fn wrong(files: Files) -> Option<String> {
    let mut found = all(files);
    let runs =
        |c: &&preci_discover::DiscoveredCheck| c.def.r#where == preci_core::config::Where::Local;
    if let Some(check) = found.iter().find(runs) {
        return Some(format!("runs {:?}", check.def.run));
    }
    if let Some(offer) = offers(&found).first() {
        return Some(format!("offers {:?} ({:?})", offer.command, offer.why));
    }
    let reasons = found.iter().filter_map(|c| match &c.note {
        Some(Note::NotHere(n)) if c.source != preci_discover::Source::Workflow => Some(n.why),
        _ => None,
    });
    let reasons: Vec<Why> = reasons.collect();
    if reasons.is_empty() || reasons.iter().any(|w| w.may_be_a_check()) {
        return Some(format!("reasons {reasons:?}"));
    }
    let names: Vec<String> = found.iter().map(|c| c.name.clone()).collect();
    let picked = names.iter().find(|name| pick(&mut found, name));
    picked.map(|name| format!("`{name}` can be picked"))
}

#[track_caller]
fn all_stay_out(cases: &[(&str, Vec<(&str, String)>)]) {
    let bad = cases.iter().filter_map(|(what, files)| {
        let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
        Some(format!("{what}: {}", wrong(&files)?))
    });
    let bad: Vec<String> = bad.collect();
    assert!(bad.is_empty(), "{bad:#?}");
}

fn offered(files: Files) -> Vec<Offer> {
    offers(&all(files))
}

/// They run nowhere unasked, and are offered.
#[track_caller]
fn all_are_offered(cases: &[(&str, Vec<(&str, String)>)]) {
    let mut bad = vec![];
    for (what, files) in cases {
        let mut files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
        if offered(&files).is_empty() {
            bad.push(format!("{what}: not offered"));
        }
        let ci = action();
        files.push((CI, &ci));
        if !here(&files).is_empty() {
            bad.push(format!("{what}: runs {:?}", here(&files)));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

fn scripts<'a>(scripts: &[(&str, &str)]) -> Vec<(&'a str, String)> {
    vec![("package.json", package(scripts))]
}

#[test]
fn a_script_that_does_harm_is_neither_run_nor_offered() {
    let test = |text: &'static str| (text, scripts(&[("test", text)]));
    all_stay_out(&[
        test("yarn prisma migrate reset --force && jest"),
        test("pnpm --filter api exec prisma migrate reset --force && jest"),
        test("dotenv -e .env.test -- prisma migrate reset --force && jest"),
        test("bash -c 'prisma migrate reset --force' && jest"),
        test("sh -ec \"prisma migrate reset --force\" && jest"),
        test("uv run --group g manage.py flush --noinput && jest"),
        test("cross-env CI=1 npx prisma migrate reset --force && jest"),
        test("jest && terraform apply -auto-approve"),
        test("jest && npx convex deploy"),
        test("jest && curl -X POST https://hooks.example.com/x"),
        test("jest && rm -rf ~/.myapp"),
        test("NODE_ENV=production jest"),
        // Targets of nx aren't read, so their names count.
        test("bundle e rails db:schema:load && jest"),
        test("nx run api:database:reset && jest"),
        test("nx reset:env:e2e api && jest"),
        test("nx run api:database:init:prod && jest"),
        // The settings of the person.
        test("sed -i 's|A=.*|A=1|' .env && jest"),
        test("cp .env.example .env && jest"),
        test("echo A=1 > apps/web/.env.local && jest"),
        test("echo A=1 | tee -a .env && jest"),
        (
            "pretest: pnpm prisma db push --force-reset",
            scripts(&[
                ("pretest", "pnpm prisma db push --force-reset"),
                ("test", "jest"),
            ]),
        ),
        (
            "posttest: node scripts/deploy.js",
            scripts(&[("test", "jest"), ("posttest", "node scripts/deploy.js")]),
        ),
        (
            "pretest: rm -rf ~/.myapp",
            scripts(&[("pretest", "rm -rf ~/.myapp"), ("test", "jest")]),
        ),
        (
            "prelint: npm install -g eslint",
            scripts(&[("prelint", "npm install -g eslint"), ("lint", "eslint .")]),
        ),
        (
            "Makefile lint: sudo apt-get install",
            vec![(
                "Makefile",
                "lint:\n\tsudo apt-get install -y shellcheck\n\tshellcheck a.sh\n".into(),
            )],
        ),
        (
            "a script behind a script",
            scripts(&[
                ("test", "npm run a"),
                ("a", "npm run b"),
                ("b", "vercel deploy"),
            ]),
        ),
    ]);
}

#[test]
fn a_script_that_preci_does_not_know_is_offered() {
    let test = |text: &'static str| (text, scripts(&[("test", text)]));
    all_are_offered(&[
        (
            "pnpm db:migrate && vitest run",
            scripts(&[
                ("test", "pnpm db:migrate && vitest run"),
                ("db:migrate", "tsx scripts/migrate.ts"),
            ]),
        ),
        test("acme-prepare && jest"),
        test("jest --acme-mode"),
        test("jest $EXTRA"),
        test("npm run nothing-of-this-name && jest"),
        test("node scripts/prepare.js && jest"),
        // An option of the script doesn't say what the script does.
        test("tsx scripts/generate.ts --check && jest"),
        test("node scripts/generate.js -c x && jest"),
    ]);
}

#[test]
fn what_cannot_be_read_does_not_run() {
    let make = |what: &'static str, text: &str| (what, vec![("Makefile", text.to_string())]);
    let mise = |what: &'static str, text: &str| (what, vec![("mise.toml", text.to_string())]);
    let case = "case $X in a) vercel deploy --prod;; esac; jest";
    let cases = [
        (case, scripts(&[("test", case)])),
        make(
            "case in a recipe",
            "test:\n\tcase $$X in a) vercel deploy --prod;; esac; go test ./...\n",
        ),
        make(
            "a variable in a variable",
            "ROOT = .\nCOMPOSE = docker compose -f $(ROOT)/c.yml\ntest:\n\t$(COMPOSE) up -d\n\tgo test ./...\n",
        ),
        make(
            "a recipe behind `;`",
            "test: ; docker compose up -d && go test ./...\n",
        ),
        (
            "include db.mk",
            vec![
                (
                    "Makefile",
                    "include db.mk\ntest: db-reset\n\tgo test ./...\n".into(),
                ),
                ("db.mk", "db-reset:\n\tdropdb app\n".into()),
            ],
        ),
        make(
            "a target that nobody defines",
            "test: prepare-it\n\tgo test ./...\n",
        ),
        (
            "Taskfile {{.DC}} up -d",
            vec![(
                "Taskfile.yml",
                "version: '3'\nvars:\n  DC: docker compose -f c.yml\ntasks:\n  test:\n    cmds:\n      - '{{.DC}} up -d'\n      - go test ./...\n".into(),
            )],
        ),
        (
            "run-s with arguments",
            scripts(&[
                ("test", "run-s \"db:reset -- --force\" \"part -- --ci\""),
                ("db:reset", "node scripts/x.js"),
                ("part", "jest"),
            ]),
        ),
        (
            "concurrently pnpm:",
            scripts(&[
                ("test", "concurrently \"pnpm:db:reset\" \"pnpm:part\""),
                ("db:reset", "node scripts/x.js"),
                ("part", "jest"),
            ]),
        ),
        mise(
            "mise: several lines",
            "[tasks.ci]\nrun = \"\"\"\ndocker compose up -d\ngo test ./...\n\"\"\"\n",
        ),
        mise(
            "mise: an array over lines",
            "[tasks.ci]\nrun = [\n  \"docker compose up -d\",\n  \"go test ./...\",\n]\n",
        ),
        mise(
            "mise: single quotes",
            "[tasks.ci]\nrun = 'docker compose up -d'\n",
        ),
    ];
    let mut bad = vec![];
    for (what, files) in &cases {
        let ci = action();
        let mut files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
        files.push((CI, &ci));
        let runs = here(&files);
        if !runs.is_empty() {
            bad.push(format!("{what}: {runs:?}"));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// Text in another encoding says nothing to preci, and the shell runs it all the same.
#[test]
fn a_file_that_is_not_utf8_does_not_run() {
    let mut bad = vec![];
    for (file, text) in [
        (
            "package.json",
            &b"{\"scripts\":{\"test\":\"jest\"},\"author\":\"J\xf6rg\"}"[..],
        ),
        ("Makefile", b"# J\xf6rg\ntest:\n\tdocker compose up -d\n"),
        ("bin/ci", b"#!/bin/sh\n# J\xf6rg\nvercel deploy --prod\n"),
        (
            "scripts/test.sh",
            b"#!/bin/sh\n# J\xf6rg\nvercel deploy --prod\n",
        ),
        (
            "web/package.json",
            b"{\"scripts\":{\"test\":\"vercel deploy\"},\"author\":\"J\xf6rg\"}",
        ),
    ] {
        let fx = fixture("empty");
        let step = match file {
            "Makefile" => "run: make test",
            "scripts/test.sh" => "run: ./scripts/test.sh",
            "web/package.json" => "run: npm test --prefix web",
            _ => "run: npm test",
        };
        fx.write(CI, &job("", &[step]));
        fx.write(file, "");
        std::fs::write(fx.repo.root.join(file), text).unwrap();
        // An error that names the file is fine, too.
        let found = discover(&fx.repo).unwrap_or_default();
        let runs = |c: &&preci_discover::DiscoveredCheck| {
            c.def.r#where == preci_core::config::Where::Local
        };
        bad.extend(
            found
                .iter()
                .filter(runs)
                .map(|c| format!("{file}: {:?}", c.def.run)),
        );
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

#[test]
fn the_worst_reason_of_a_script_counts() {
    let long =
        "docker compose up -d && jest && vercel deploy --prod && prisma migrate reset --force";
    assert_eq!(
        wrong(&[("package.json", &package(&[("test", long)]))]),
        None
    );
}

/// The same rule where no workflow is there, and where the workflow names the script.
#[test]
fn the_rule_holds_for_every_source() {
    let bad = package(&[("test", "jest && acme-sync"), ("lint", "eslint .")]);
    let runs = here(&[("package.json", &bad)]);
    assert_eq!(runs, ["lint: npm run lint"]);
    let ci = job("", &["run: yarn test", "run: yarn lint"]);
    let runs = here(&[(CI, &ci), ("package.json", &bad), ("yarn.lock", "")]);
    assert_eq!(runs, ["j/yarn-lint: yarn lint"]);
    let entry = package(&[("ci", "npm test"), ("test", "jest && acme-sync")]);
    assert_eq!(here(&[("package.json", &entry)]), [""; 0]);
    let hooks = "pre-push:\n  commands:\n    a:\n      run: vercel deploy --prod\n";
    assert_eq!(here(&[("lefthook.yml", hooks)]), [""; 0]);
}

/// The tasks that another task waits for run with it.
#[test]
fn the_tasks_that_turbo_runs_first_are_read() {
    let files = [
        (
            "package.json",
            r#"{"workspaces":["packages/*"],"scripts":{"test":"turbo run test"}}"#,
        ),
        (
            "turbo.json",
            r#"{"tasks":{"test":{"dependsOn":["db:prepare"]}}}"#,
        ),
        (
            "packages/a/package.json",
            r#"{"name":"a","scripts":{"test":"jest","db:prepare":"prisma migrate reset --force"}}"#,
        ),
    ];
    assert_eq!(wrong(&files), None);
}

#[test]
fn what_is_known_through_every_level_still_runs() {
    let runs = |files: Files| {
        let ci = action();
        let mut files = files.to_vec();
        files.push((CI, &ci));
        here(&files)
    };
    for text in ["jest --coverage", "npm run unit && tsc --noEmit"] {
        let text = package(&[("test", text), ("unit", "mocha")]);
        assert_eq!(
            runs(&[("package.json", &text)]),
            ["test: npm test"],
            "{text}"
        );
    }
    // Nothing in them does harm, but more than the grammar has. A person is asked.
    for text in [
        "cross-env CI=1 NODE_ENV=test jest --coverage",
        "run-s unit",
        "concurrently \"npm:unit\" \"tsc --noEmit\"",
        "sh -c 'jest'",
        "dotenv -e .env.test -- jest",
        "prisma generate && vitest run",
    ] {
        let text = package(&[("test", text), ("other", "mocha")]);
        assert_eq!(runs(&[("package.json", &text)]), [""; 0], "{text}");
        let said = wrong(&[("package.json", &text)]);
        assert_eq!(
            said.as_deref(),
            Some("offers \"npm test\" (Unclear)"),
            "{text}"
        );
    }
    let make = "GO ?= go\nPKGS := ./...\n.PHONY: test\ntest: vet ## Tests\n\t@$(GO) test -race $(PKGS)\nvet:\n\t$(GO) vet $(PKGS)\n";
    let files = [("Makefile", make), ("go.mod", "module x\n")];
    // What is usual for the language runs, and not the recipe.
    assert_eq!(runs(&files), ["test: go test ./..."]);
}

/// A comment isn't run, also not in a script that preci can't read.
#[test]
fn a_comment_does_no_harm() {
    let text = "#!/bin/sh\n# Release it; then npm publish\ncase $1 in a) eslint .;; esac\n";
    let scripts = package(&[("lint", "sh scripts/lint.sh")]);
    let files = [("package.json", &*scripts), ("scripts/lint.sh", text)];
    let found = all(&files);
    let offers = offers(&found);
    assert_eq!(offers.len(), 1, "{found:?}");
    let shown = offers[0].script.join("\n");
    assert!(
        shown.contains("eslint .") && !shown.contains("Release it"),
        "{shown}"
    );
}
