//! Last look before the first public version: databases that a step starts, the text of the scripts
//! in `package.json`, and `NODE_ENV=production`. Only asks for the verdict: nothing is ever run.

mod common;

use common::discover_step as discover;
use preci_core::config::Where;
use preci_discover::{DiscoveredCheck, Note, Source};
use preci_testkit::fixture;

fn is_here(check: &DiscoveredCheck) -> bool {
    check.def.r#where == Where::Local
}

/// Whether something runs here that is not one of the commands that only look. A step of the workflow
/// is one that the test expects to be held, whatever it is.
fn changes(check: &DiscoveredCheck) -> bool {
    const ONLY_LOOK: &[&str] = &["eslint .", "npx prettier --check .", "npm run lint:a"];
    let command = check.def.run.join(" ");
    let looks = check.source != Source::Workflow && ONLY_LOOK.contains(&&*command);
    is_here(check) && !looks
}

/// A job with these lines and steps, and these files next to the workflow.
fn job(lines: &str, steps: &[&str], files: &[(&str, &str)]) -> Vec<DiscoveredCheck> {
    let mut text =
        format!("on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n{lines}    steps:\n");
    for step in steps {
        match step.split_once(": ") {
            Some(("uses", _)) => text.push_str(&format!("      - {step}\n")),
            _ => {
                text.push_str("      - run: |\n");
                for line in step.lines() {
                    text.push_str(&format!("          {line}\n"));
                }
            }
        }
    }
    let fx = fixture("empty");
    fx.write(".github/workflows/ci.yml", &text);
    for (path, content) in files {
        fx.write(path, content);
    }
    discover(&fx.repo).unwrap()
}

fn package(scripts: &[(&str, &str)]) -> String {
    let scripts: Vec<_> = scripts
        .iter()
        .map(|(name, text)| format!("{name:?}: {text:?}"))
        .collect();
    format!("{{\"scripts\": {{{}}}}}", scripts.join(", "))
}

#[test]
fn a_database_that_an_earlier_step_starts() {
    let mut bad = vec![];
    for starts in [
        "docker compose -f docker/test.yml up -d --wait db",
        "docker compose --env-file .env.test up -d",
        "docker compose --profile test up -d",
        "docker-compose up -d postgres redis",
        "sudo docker compose up -d",
        "docker compose pull\ndocker compose up --detach",
        "docker compose start db",
        "docker run --rm -d --name pg -e POSTGRES_PASSWORD=x -p 5432:5432 postgres",
        "docker run -dp 6379:6379 redis",
        "docker run --name some-mongo --detach mongo:7",
        "podman run -d redis",
        "sudo systemctl start mysql.service\nmysql -e 'create database x' -uroot -proot",
        "sudo systemctl enable --now postgresql",
        "sudo service postgresql restart",
        "brew services start postgresql@16",
        "pg_ctl -D data start",
        "mongod --fork --logpath /tmp/x",
        "redis-server --daemonize yes",
        "npx supabase start",
        "supabase db start",
        "cat > x.yml <<EOF\na: 1\nEOF\ndocker compose -f x.yml up -d",
        "if true; then docker compose up -d; fi",
        "uses: ankane/setup-mysql@v1",
        "uses: shogo82148/actions-setup-mysql@v1",
        "uses: ./.github/actions/start-postgres",
        "uses: isbang/compose-action@v2",
        "uses: zhulik/redis-action@1.1.0",
        "uses: ankane/setup-elasticsearch@v1",
    ] {
        // A step in between changes nothing.
        let found = job("", &[starts, "cargo fetch", "eslint .", "cargo test"], &[]);
        let test = found.last().unwrap();
        if is_here(test) {
            bad.push(format!("the tests run: {starts}"));
        }
        if !is_here(&found[found.len() - 2]) {
            bad.push(format!("the linter doesn't: {starts}"));
        }
    }
    assert!(bad.is_empty(), "{} : {bad:#?}", bad.len());
}

/// The second net: the address alone.
#[test]
fn an_address_of_a_database_on_this_computer() {
    let mut bad = vec![];
    for (name, value) in [
        (
            "DATABASE_URL",
            "postgres://postgres:postgres@localhost:5432/x",
        ),
        ("TEST_DATABASE_URL", "mysql://root@127.0.0.1/x"),
        (
            "SPRING_DATASOURCE_URL",
            "jdbc:postgresql://localhost:5432/x",
        ),
        ("PGHOST", "localhost"),
        ("DB_HOST", "127.0.0.1"),
        ("REDIS_URL", "redis://localhost:6379"),
        ("MONGODB_URI", "mongodb://localhost/x"),
        ("CONNECTION", "mongodb+srv://localhost/x"),
        ("DB_DSN", "host=localhost user=postgres"),
        ("AMQP_URL", "amqp://guest@localhost"),
        ("DATABASE_URL", "postgres://postgres@LOCALHOST/x"),
        ("DATABASE_URL", "postgres://postgres@[::1]/x"),
        ("DATABASE_URL", "postgres://postgres@host.docker.internal/x"),
        ("DATABASE_URL", "postgresql+asyncpg://a@localhost/x"),
    ] {
        let env = format!("    env: {{ {name}: \"{value}\" }}\n");
        if job(&env, &["cargo test"], &[]).iter().any(is_here) {
            bad.push(format!("job: {name}={value}"));
        }
        if job("", &[&format!("{name}='{value}' cargo test")], &[])
            .iter()
            .any(is_here)
        {
            bad.push(format!("line: {name}={value}"));
        }
        if job("", &[&format!("export {name}='{value}'\ncargo test")], &[])
            .iter()
            .any(is_here)
        {
            bad.push(format!("export: {name}={value}"));
        }
    }
    assert!(bad.is_empty(), "{} : {bad:#?}", bad.len());
}

#[test]
fn scripts_that_change_files_or_publish() {
    let web = [("lint", "eslint . --fix")];
    let mut bad = vec![];
    for (step, scripts) in [
        ("npm run lint", &[("lint", "eslint . --fix")][..]),
        (
            "npm run lint",
            &[("lint", "eslint \"{src,apps,libs,test}/**/*.ts\" --fix")],
        ),
        ("npm run lint", &[("lint", "eslint . --fix --cache")]),
        (
            "npm run lint",
            &[(
                "lint",
                "eslint --ext .ts,.vue --ignore-path .gitignore --fix src",
            )],
        ),
        ("npm run lint", &[("lint", "npx eslint --fix . || true")]),
        (
            "npm run lint",
            &[("lint", "tsc --noEmit && prettier -w src")],
        ),
        (
            "npm run lint",
            &[("lint", "npm run lint:a"), ("lint:a", "eslint --fix")],
        ),
        (
            "npm run lint",
            &[
                ("lint", "npm run lint:a && npm run lint:css"),
                ("lint:a", "eslint ."),
                ("lint:css", "stylelint --fix x"),
            ],
        ),
        ("npm run lint", &[("lint", "biome check --write .")]),
        (
            "npm run lint",
            &[("lint", "eslint ."), ("prelint", "prettier --write .")],
        ),
        (
            "npm run lint",
            &[("lint", "eslint ."), ("postlint", "prettier --write .")],
        ),
        (
            "npm run format",
            &[("format", "prettier --write \"src/**/*.ts\"")],
        ),
        ("yarn lint", &[("lint", "eslint . --fix")]),
        ("yarn run lint", &[("lint", "yarn eslint . --fix")]),
        ("pnpm lint", &[("lint", "eslint . --fix")]),
        ("pnpm run lint", &[("lint", "pnpm exec eslint . --fix")]),
        ("bun run lint", &[("lint", "eslint . --fix")]),
        ("npm ci && npm run lint", &[("lint", "eslint . --fix")]),
        ("npm test", &[("test", "jest -u")]),
        (
            "npm t",
            &[("test", "npm run lint && jest"), ("lint", "eslint --fix .")],
        ),
        (
            "npm test",
            &[
                ("test", "jest"),
                ("pretest", "npm run lint"),
                ("lint", "eslint --fix ."),
            ],
        ),
        ("npm run build", &[("build", "tsc && npm publish")]),
        (
            "npm run build",
            &[("build", "vite build && gh-pages -d dist")],
        ),
        ("npm run build", &[("build", "vite build && vercel --prod")]),
        ("npm run build", &[("build", "tsc && git push")]),
        (
            "npm run build",
            &[("build", "tsc"), ("postbuild", "aws s3 sync dist s3://x")],
        ),
    ] {
        let text = package(scripts);
        if job("", &[step], &[("package.json", &text)])
            .iter()
            .any(changes)
        {
            bad.push(format!("{step}: {scripts:?}"));
        }
    }
    let text = package(&web);
    for step in [
        "cd web && npm run lint",
        "(cd web && npm run lint)",
        "npm --prefix web run lint",
        "npm run --prefix=web lint",
        "yarn --cwd web lint",
        "pnpm -C web lint",
        "pnpm --dir web run lint",
    ] {
        let files = [
            ("web/package.json", text.as_str()),
            ("package.json", "{\"scripts\":{\"lint\":\"eslint .\"}}"),
        ];
        // The script at the root only looks.
        let at_root = |c: &DiscoveredCheck| c.source == Source::Scripts && c.def.cwd.is_none();
        if job("", &[step], &files)
            .iter()
            .any(|c| changes(c) && !at_root(c))
        {
            bad.push(format!("{step}, with the script in web/"));
        }
    }
    let there = "    defaults: { run: { working-directory: web } }\n";
    if job(there, &["npm run lint"], &[("web/package.json", &text)])
        .iter()
        .any(changes)
    {
        bad.push("working-directory: web".into());
    }
    assert!(bad.is_empty(), "{} : {bad:#?}", bad.len());
}

#[test]
fn ordinary_scripts_stay() {
    let mut held = vec![];
    for (step, scripts) in [
        ("npm run lint", &[("lint", "eslint .")][..]),
        (
            "npm run lint",
            &[("lint", "eslint . && prettier --check .")],
        ),
        (
            "npm run lint",
            &[("lint", "next lint"), ("lint:fix", "eslint --fix")],
        ),
        ("npm run lint", &[("lint", "biome check .")]),
        ("npm run lint", &[("lint", "eslint . --fix-dry-run")]),
        (
            "npm run lint",
            &[
                ("lint", "run-s lint:*"),
                ("lint:a", "eslint ."),
                ("format", "prettier --write ."),
            ],
        ),
        ("npm run format:check", &[("format:check", "prettier -c .")]),
        ("npm run format", &[("format", "prettier --check .")]),
        ("npm test", &[("test", "jest --coverage")]),
        (
            "npm test",
            &[
                ("test", "npm run build && vitest run"),
                ("build", "vite build"),
            ],
        ),
        ("npm test", &[("test", "npm test")]),
        ("npm test", &[("test", "node --test")]),
        ("npm test", &[("test", "react-scripts test")]),
        ("npm test", &[("test", "cross-env NODE_ENV=test mocha")]),
        (
            "npm test",
            &[
                ("test", "jest"),
                ("release", "npm publish"),
                ("prepublishOnly", "npm test"),
            ],
        ),
        ("npm run build", &[("build", "tsc -b && vite build")]),
        (
            "npm run build",
            &[("build", "tsc"), ("deploy", "gh-pages -d dist")],
        ),
        ("npm run build", &[("build", "NODE_ENV=production webpack")]),
        (
            "yarn install --frozen-lockfile\nyarn build\nyarn test",
            &[("build", "tsc"), ("test", "jest")],
        ),
    ] {
        let text = package(scripts);
        for check in job("", &[step], &[("package.json", &text)]) {
            if !common::runs_or_asks(&check) {
                held.push(format!("{step}: {scripts:?} {:?}", check.note));
            }
        }
    }
    assert!(held.is_empty(), "{} : {held:#?}", held.len());
}

/// These ran here when a script ran unless a word in it was known to be bad. The first one needs a
/// stand-in for a server, the second one deletes a folder, and the third one isn't there.
#[test]
fn a_script_that_is_not_known_to_be_harmless_is_offered() {
    for (step, scripts) in [
        ("npm test", &[("test", "firebase emulators:exec jest")][..]),
        (
            "npm run build",
            &[("build", "rimraf dist && tsc && cp x dist")],
        ),
        ("npm run typecheck", &[]),
    ] {
        let text = package(scripts);
        let found = job("", &[step], &[("package.json", &text)]);
        assert!(!found.iter().any(is_here), "{step}: {scripts:?}");
        let offers = preci_discover::offers(&found);
        assert_eq!(offers.len(), 1, "{step}");
        // A build alone is offered, and never ticked: it is no check that most people want.
        assert!(!offers[0].sensible, "{step}: {offers:?}");
    }
}

/// The form that preci proposes doesn't change files itself.
#[test]
fn the_form_that_only_checks_is_one() {
    for (script, form) in [
        ("eslint . --fix", "npx eslint ."),
        ("prettier --write .", "npx prettier --check ."),
        (
            "eslint \"{src,test}/**/*.ts\" --fix",
            "npx eslint \"{src,test}/**/*.ts\"",
        ),
    ] {
        let text = package(&[("lint", script)]);
        let found = job("", &["npm run lint"], &[("package.json", &text)]);
        let Some(Note::NotHere(why)) = &found[0].note else {
            panic!("{script} runs here");
        };
        assert_eq!(why.check.as_deref(), Some(form));
        assert!(found[0].is_check());
    }
}

#[test]
fn production_only_for_a_build() {
    let env = "    env: { NODE_ENV: production }\n";
    let mut bad = vec![];
    for step in [
        "cargo test",
        "npm t",
        "yarn test",
        "npx playwright test",
        "npx jest",
        "npm run e2e",
        "cargo build && cargo test",
        "cargo build\ncargo test",
        "node --test",
        "npm run test:build",
        "make test",
    ] {
        if job(env, &[step], &[]).iter().any(is_here) {
            bad.push(format!("runs, job: {step}"));
        }
        let export = format!("export NODE_ENV=production\n{step}");
        if job("", &[&export], &[]).iter().any(is_here) {
            bad.push(format!("runs, export: {step}"));
        }
    }
    for step in [
        "NODE_ENV=production cargo test",
        "env NODE_ENV=production cargo test",
        "npx cross-env NODE_ENV=production jest",
    ] {
        if job("", &[step], &[]).iter().any(is_here) {
            bad.push(format!("runs: {step}"));
        }
    }
    for step in [
        "npm ci",
        "cargo build",
        "npx vite build",
        "npx webpack",
        "eslint .",
        "npm ci\nnpm run build",
        "yarn build",
        "npx next build",
    ] {
        if !job(env, &[step], &[]).iter().all(common::runs_or_asks) {
            bad.push(format!("held back: {step}"));
        }
    }
    if !job("", &["NODE_ENV=production cargo build\ncargo test"], &[])
        .iter()
        .all(common::runs_or_asks)
    {
        bad.push("held back: a build with it, and tests without it".into());
    }
    assert!(bad.is_empty(), "{} : {bad:#?}", bad.len());
}

/// Known limits of the first version. `docs/concepts.md` names the first of them.
#[test]
fn what_still_runs_here() {
    // These did, too, before preci read what such a runner starts.
    let fix = ("lint:a", "eslint --fix");
    for (step, scripts) in [
        ("npm run lint", &[("lint", "run-s lint:*"), fix][..]),
        ("npm run lint", &[("lint", "run-p lint:js"), fix]),
        ("npm run lint", &[("lint", "npm-run-all lint:js"), fix]),
        (
            "npm run lint",
            &[("lint", "concurrently \"npm:lint:js\""), fix],
        ),
    ] {
        let text = package(scripts);
        let found = job("", &[step], &[("package.json", &text)]);
        assert!(!found.iter().any(changes), "{step}: {scripts:?}");
    }
    let text = package(&[("prepare", "prettier --write ."), ("test", "jest")]);
    let found = job("", &["npm ci && npm test"], &[("package.json", &text)]);
    assert!(found.iter().any(is_here), "{found:?}");
    // This ran once.
    let env = "    env: { DATABASE_URL: \"postgres:///x\" }\n";
    assert!(!job(env, &["cargo test"], &[]).iter().any(is_here));
}
