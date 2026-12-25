//! The lint, the types and the unit tests that no other place gives this computer.
//!
//! A workflow often checks in a way that only GitHub can: with its own actions, a database, secrets.
//! The same repo mostly has a script for it. So whatever of the three is missing is looked for in the
//! repo's scripts, and then in the tools that it is set up for. Nothing is made up: a check that
//! can't start would block each push.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use preci_core::config::{CheckKind, Where};
use serde_norway::Value;

use crate::package::{self, subfolders};
use crate::verdict::{self, has, listed};
use crate::{
    DiscoverError, DiscoveredCheck, NotHere, Note, Source, Why, argv, defines_target, is_file,
    make_def, needs, read_optional, scripts,
};

/// More projects than this side by side are not looked at.
const MOST_PROJECTS: usize = 12;

const KINDS: [CheckKind; 3] = [CheckKind::Test, CheckKind::Lint, CheckKind::Typecheck];

/// A command that could be the check.
struct Candidate {
    kind: CheckKind,
    run: Vec<String>,
    /// The name of its script, if it has one.
    script: String,
    source: Source,
    origin: String,
}

/// Adds what is missing in `found`, and takes back tests that would find the user's own database.
pub(crate) fn fill(root: &Path, found: &mut Vec<DiscoveredCheck>) -> Result<(), DiscoverError> {
    let database = needs_a_database(root, found);
    for check in found.iter_mut() {
        let own = matches!(check.source, Source::Scripts | Source::Convention);
        let script = check.origin.rsplit(['#', '.']).next().unwrap_or("");
        if own && check.def.kind == CheckKind::Test && check.def.r#where == Where::Local {
            let reason = script_needs(&database, script);
            hold(check, reason);
        }
    }

    let mut missing: Vec<CheckKind> = KINDS.to_vec();
    for check in found.iter().filter(|c| c.def.r#where == Where::Local) {
        let dir = check.def.cwd.as_ref().map(|d| d.display().to_string());
        let text = check.def.run.join(" ");
        let commands = &package::read(root, dir.as_deref(), &text).commands;
        missing.retain(|kind| !commands.iter().any(|c| kinds(c).contains(kind)));
    }

    let mut used: HashSet<String> = found.iter().map(|c| c.name.clone()).collect();
    let at_root = candidates(root, "")?;
    let mut projects = vec![];
    for folder in subfolders(root, &[]) {
        // A file below the root that can't be read may be a test's own.
        let own = candidates(root, &folder).unwrap_or_default();
        if !own.is_empty() && projects.len() < MOST_PROJECTS {
            projects.push((folder, own));
        }
    }
    let mut filled: Vec<CheckKind> = vec![];
    for kind in &missing {
        let better = best(root, "", *kind, &at_root, &database, found, &mut used);
        let runs = |c: &DiscoveredCheck| c.def.r#where == Where::Local;
        if better.as_ref().is_some_and(runs) {
            filled.push(*kind);
        }
        found_too(found, better);
    }
    // A project below the root counts only for what the root has no command for that runs here.
    for (folder, own) in &projects {
        for kind in missing.iter().filter(|kind| !filled.contains(kind)) {
            let offered = at_root.iter().any(|c| c.kind == *kind);
            let better = best(root, folder, *kind, own, &database, found, &mut used);
            found_too(
                found,
                better.filter(|c| !offered || c.def.r#where == Where::Local),
            );
        }
    }
    Ok(())
}

/// Adds the check. When the same script was found before and held back, only one of the two stays.
fn found_too(found: &mut Vec<DiscoveredCheck>, check: Option<DiscoveredCheck>) {
    let Some(mut check) = check else { return };
    let same = found.iter_mut().find(|c| {
        c.source == Source::Scripts && c.def.r#where == Where::Remote && c.origin == check.origin
    });
    match same {
        Some(held) if check.def.r#where == Where::Local => {
            check.name.clone_from(&held.name);
            *held = check;
        }
        Some(_) => {}
        None => found.push(check),
    }
}

/// The reason why hosted CI gives this very command a secret, a service or a setting that isn't here.
fn same_held(found: &[DiscoveredCheck], folder: &str, command: &str) -> Option<NotHere> {
    let plain = |words: &str| {
        let words = words.replace(" run test", " test");
        words.trim_end_matches(" --").to_string()
    };
    let held = found.iter().filter(|c| {
        let dir = c.def.cwd.as_ref().map(|d| d.display().to_string());
        dir.unwrap_or_default().trim_matches(['.', '/']) == folder
    });
    let mut held = held.filter_map(|c| match &c.note {
        Some(Note::NotHere(n)) => Some((c, n, n.setting.as_ref()?)),
        _ => None,
    });
    held.find_map(|(check, reason, setting)| {
        let text = check.def.run.join(" ");
        let commands = crate::shell::commands(&text).unwrap_or_default();
        let same = |c: &crate::shell::Command| plain(&c.words.join(" ")) == plain(command);
        let why = match reason.why.may_be_a_check() || reason.why == Why::OnlyOnGitHub {
            true => reason.why,
            false => Why::Services,
        };
        commands
            .iter()
            .any(same)
            .then(|| NotHere::new(why, setting.as_str()))
    })
}

/// The first command of this kind that can run here, or the first one to offer.
#[allow(clippy::too_many_arguments)]
fn best(
    root: &Path,
    folder: &str,
    kind: CheckKind,
    all: &[Candidate],
    database: &Option<String>,
    found: &[DiscoveredCheck],
    used: &mut HashSet<String>,
) -> Option<DiscoveredCheck> {
    let name = match kind {
        CheckKind::Test => "test",
        CheckKind::Lint => "lint",
        _ => "typecheck",
    };
    let mut offer = None;
    for candidate in all.iter().filter(|c| c.kind == kind) {
        let mut name = match folder {
            "" => name.to_string(),
            _ => format!("{folder}/{name}"),
        };
        while used.contains(&name) {
            name.push_str("-2");
        }
        let mut def = make_def(candidate.run.clone(), false, kind);
        def.cwd = (!folder.is_empty()).then(|| PathBuf::from(folder));
        let mut check = DiscoveredCheck {
            name,
            def,
            source: candidate.source,
            note: None,
            origin: candidate.origin.clone(),
        };
        let command = candidate.run.join(" ");
        let dir = Some(folder).filter(|f| !f.is_empty());
        let read = package::read(root, dir, &command);
        // What it needs says more than a part that preci doesn't know.
        let (inside, odd) = match read.held.clone() {
            Some(n) if n.why == Why::Unclear => (None, Some(n)),
            held => (held, None),
        };
        let mut held = inside.or_else(|| same_held(found, folder, &command));
        if kind == CheckKind::Test {
            held = held
                .or_else(|| script_needs(database, &candidate.script))
                .or_else(|| spring_database(root, folder, &command));
        }
        let held = held.or(odd);
        let runs = held.is_none();
        // Hosted CI has its own way to check this, so nobody has to wait for it.
        hold(
            &mut check,
            held.map(|n| NotHere {
                is_check: false,
                script: read.script.clone(),
                ..n
            }),
        );
        if runs {
            used.insert(check.name.clone());
            return Some(check);
        }
        offer.get_or_insert(check);
    }
    // It changes the files, but its tool can also only look.
    if let Some(check) = &mut offer
        && let Some(Note::NotHere(NotHere {
            why: Why::Rewrites,
            check: Some(form),
            ..
        })) = &check.note
        && kinds(form).contains(&kind)
        && package::held_back(root, Some(folder).filter(|f| !f.is_empty()), form).is_none()
    {
        let form = form.clone();
        check.def.run = vec![form];
        check.def.shell = true;
        check.def.r#where = Where::Local;
        check.note = None;
    }
    used.extend(offer.iter().map(|c| c.name.clone()));
    offer
}

fn hold(check: &mut DiscoveredCheck, reason: Option<NotHere>) {
    if let Some(reason) = reason {
        check.def.r#where = Where::Remote;
        check.note = Some(Note::NotHere(reason));
    }
}

/// A script whose name says `unit` needs no database, whatever the others need.
fn script_needs(database: &Option<String>, script: &str) -> Option<NotHere> {
    let line = database.as_ref().filter(|_| !has(script, "unit"))?;
    Some(NotHere {
        is_check: true,
        ..NotHere::new(Why::Services, line.as_str())
    })
}

/// What says that the tests of this repo use a database: hosted CI starts one for them or gives them
/// secrets, or a compose file has one and no workflow shows that the tests do without.
fn needs_a_database(root: &Path, found: &[DiscoveredCheck]) -> Option<String> {
    let is_test = |c: &DiscoveredCheck| {
        let text = c.def.run.join(" ");
        kinds(&text).contains(&CheckKind::Test)
    };
    // Nobody can say what `./ci/run-suite.sh` or an action does, so in a job with a database or a
    // secret it may be the tests.
    let may_be = |c: &DiscoveredCheck| match &c.note {
        Some(Note::NotHere(n)) => {
            n.is_check && n.setting.is_some() && kinds(&c.def.run.join(" ")).is_empty()
        }
        _ => false,
    };
    let setting = found.iter().find_map(|c| match &c.note {
        Some(Note::NotHere(n)) if is_test(c) || may_be(c) => n.setting.clone(),
        _ => None,
    });
    if setting.is_some() {
        return setting;
    }
    let held = found.iter().filter(|c| is_test(c));
    let there = held.filter_map(|c| match &c.note {
        Some(Note::NotHere(n)) => Some(n),
        _ => None,
    });
    let mut there = there.filter(|n| match n.why {
        Why::Services | Why::RealUsers => true,
        Why::OnlyOnGitHub => n.line.contains("secrets."),
        _ => false,
    });
    if let Some(reason) = there.next() {
        return Some(reason.line.clone());
    }
    let shown = found
        .iter()
        .any(|c| c.source == Source::Workflow && c.def.r#where == Where::Local && is_test(c));
    if shown {
        return None;
    }
    let files = std::fs::read_dir(root).ok()?.filter_map(Result::ok);
    let files = files.filter_map(|e| e.file_name().into_string().ok());
    let mut files: Vec<String> = files
        .filter(|f| {
            (f.starts_with("compose") || f.starts_with("docker-compose"))
                && (f.ends_with(".yml") || f.ends_with(".yaml"))
        })
        .collect();
    files.sort();
    files.into_iter().find(|file| {
        let text = read_optional(root, file).ok().flatten();
        let doc = text.and_then(|t| serde_norway::from_str::<Value>(&t).ok());
        let services = doc.and_then(|d| d.get("services").cloned());
        let services = services.as_ref().and_then(Value::as_mapping);
        services.into_iter().flatten().any(|(name, service)| {
            let image = service.get("image").and_then(Value::as_str).unwrap_or("");
            verdict::names_a_store(name.as_str().unwrap_or("")) || verdict::names_a_store(image)
        })
    })
}

/// The settings with which the tests of a Spring app look for a database on a server.
fn spring_database(root: &Path, folder: &str, command: &str) -> Option<NotHere> {
    if !command.contains("gradlew") && !command.contains("mvn") {
        return None;
    }
    let at = |file: &str| in_folder(folder, file);
    for place in ["src/test/resources", "src/main/resources"] {
        for file in [
            "application.properties",
            "application.yml",
            "application.yaml",
        ] {
            let file = at(&format!("{place}/{file}"));
            let text = read_optional(root, &file)
                .ok()
                .flatten()
                .unwrap_or_default();
            let mut jdbc = text.lines().filter(|l| l.contains("jdbc:")).peekable();
            if jdbc.peek().is_none() {
                continue;
            }
            return jdbc
                .find(|l| {
                    !["jdbc:h2", "jdbc:hsqldb", "jdbc:sqlite"]
                        .iter()
                        .any(|m| l.contains(m))
                })
                .map(|_| NotHere {
                    is_check: true,
                    ..NotHere::new(Why::Services, file.as_str())
                });
        }
    }
    None
}

/// What a command checks, as far as its words tell.
pub(crate) fn kinds(command: &str) -> Vec<CheckKind> {
    const TESTS: &str = "\
        test tests testing spec rspec jest vitest mocha ava tap pytest phpunit pest nextest ctest \
        tox nox unittest unit coverage gotestsum";
    // Those for prose, scripts and workflows are no lint of the project's own code.
    const LINTS: &str = "\
        eslint biome oxlint standard xo tslint ruff flake8 pylint golangci staticcheck clippy \
        rubocop standardrb phpstan phpcs pint psalm ktlint detekt checkstyle swiftlint credo \
        lint linter linting vet analyze";
    const TYPES: &str = "\
        tsc mypy pyright basedpyright typecheck types sorbet";
    let Some(commands) = crate::shell::commands(command) else {
        return vec![];
    };
    let mut out = vec![];
    for command in &commands {
        let words: Vec<&str> = command.words.iter().map(String::as_str).collect();
        if verdict::surely_no_check(&words.join(" ")) {
            continue;
        }
        let words = verdict::without_keywords(&words);
        // `test -f x` is no test, and a file can be called like one.
        let no_tool = "test [ [[ jq yq curl wget cat docker docker-compose podman";
        if words.first().is_some_and(|w| listed(no_tool, w))
            || matches!(words, [_, "--help" | "--version"])
        {
            continue;
        }
        let packed = |w: &str| {
            [".exe", ".zip", ".gz", ".whl"]
                .iter()
                .any(|e| w.ends_with(e))
        };
        let said = crate::without_names(words).into_iter();
        let said = said.filter(|w| !w.starts_with('-') && !packed(w));
        let said: Vec<&str> = said.take(5).collect();
        let all = said.join(" ");
        let jvm = ["gradlew", "gradle", "mvn", "mvnw"]
            .iter()
            .any(|t| words.first().is_some_and(|w| verdict::tool_name(w) == *t))
            && has(&all, "check build verify package install");
        // `tox -e lint`, but not `tox -e py312`.
        let tox = words.iter().position(|w| listed("tox nox", w));
        let rest = tox.map_or(&[][..], |i| &words[i..]);
        let at = rest.iter().position(|w| listed("-e -s --session", w));
        if let Some(name) = at.and_then(|i| rest.get(i + 1)) {
            let kind = match () {
                _ if has(name, TYPES) || has(name, "typing") => Some(CheckKind::Typecheck),
                _ if has(name, LINTS) || has(name, "style format") => Some(CheckKind::Lint),
                _ if has(name, "docs doc build") => None,
                _ => Some(CheckKind::Test),
            };
            out.extend(kind);
            continue;
        }
        if (has(&all, TESTS) || jvm) && !said.iter().any(|w| needs::names_the_app(w)) {
            out.push(CheckKind::Test);
        }
        if has(&all, LINTS) || all.contains("pre-commit") {
            out.push(CheckKind::Lint);
        }
        if has(&all, TYPES) || all.contains("type-check") || all.contains("svelte-check") {
            out.push(CheckKind::Typecheck);
        }
    }
    out
}

fn in_folder(folder: &str, file: &str) -> String {
    match folder {
        "" => file.to_string(),
        _ => format!("{folder}/{file}"),
    }
}

/// Every command in `folder` that could be one of the three, best first.
fn candidates(root: &Path, folder: &str) -> Result<Vec<Candidate>, DiscoverError> {
    let mut out = Found {
        root,
        folder,
        all: vec![],
    };
    out.package_json()?;
    for file in ["deno.json", "deno.jsonc"] {
        out.deno(file)?;
    }
    out.recipes()?;
    out.others()?;
    out.python()?;
    Ok(out.all)
}

struct Found<'a> {
    root: &'a Path,
    folder: &'a str,
    all: Vec<Candidate>,
}

const TEST_SCRIPTS: &[&str] = &[
    "test",
    "test:unit",
    "test-unit",
    "unit",
    "unit-test",
    "tests",
    "test:run",
    "test:ci",
    "test:js",
    "test:once",
    "test:all",
];
const LINT_SCRIPTS: &[&str] = &[
    "lint",
    "lint:check",
    "check:lint",
    "lint:js",
    "lint:ts",
    "lint:code",
    "lint:eslint",
    "eslint",
    "lint:all",
    "lint:ci",
];
const TYPE_SCRIPTS: &[&str] = &[
    "typecheck",
    "type-check",
    "check-types",
    "check:types",
    "types:check",
    "types",
    "tsc",
    "check:ts",
    "ts:check",
    "typecheck:all",
    "lint:types",
];

impl Found<'_> {
    fn read(&self, file: &str) -> Result<Option<String>, DiscoverError> {
        read_optional(self.root, &in_folder(self.folder, file))
    }

    fn has(&self, file: &str) -> bool {
        is_file(self.root, &in_folder(self.folder, file))
    }

    fn has_folder(&self, name: &str) -> bool {
        self.root.join(in_folder(self.folder, name)).is_dir()
    }

    fn add(&mut self, kind: CheckKind, run: &[&str], script: &str, origin: &str) {
        self.all.push(Candidate {
            kind,
            run: argv(run),
            script: script.to_string(),
            source: match script {
                "" => Source::Convention,
                _ => Source::Scripts,
            },
            origin: in_folder(self.folder, origin),
        });
    }

    /// Adds the scripts among `names` whose name or text says what they check.
    fn named(
        &mut self,
        names: &[(String, String)],
        origin: &str,
        run: impl Fn(&str) -> Vec<String>,
    ) {
        let lists = [
            (CheckKind::Test, TEST_SCRIPTS),
            (CheckKind::Lint, LINT_SCRIPTS),
            (CheckKind::Typecheck, TYPE_SCRIPTS),
        ];
        for (kind, list) in lists {
            for script in list {
                if names.iter().any(|(name, _)| name == script) {
                    let run = run(script);
                    let run: Vec<&str> = run.iter().map(String::as_str).collect();
                    self.add(kind, &run, script, &format!("{origin}{script}"));
                }
            }
            // Its name says nothing, but what it runs does.
            for script in ["check", "verify", "validate", "quality"] {
                let text = names.iter().find(|(name, _)| name == script);
                if text.is_some_and(|(_, text)| kinds(text).contains(&kind)) {
                    let run = run(script);
                    let run: Vec<&str> = run.iter().map(String::as_str).collect();
                    self.add(kind, &run, script, &format!("{origin}{script}"));
                }
            }
        }
    }

    fn package_json(&mut self) -> Result<(), DiscoverError> {
        let Some(text) = self.read("package.json")? else {
            return Ok(());
        };
        let file = in_folder(self.folder, "package.json");
        let mut scripts = scripts::package_scripts(&text, &file)?;
        scripts.retain(|(_, command)| {
            !scripts::is_placeholder(command) && !verdict::says_only(command)
        });
        let manager = crate::package_manager_in(self.root, self.folder);
        self.named(&scripts, "package.json#scripts.", |script| match script {
            "test" => argv(&[manager, "test"]),
            _ => argv(&[manager, "run", script]),
        });
        // The root of a workspace without scripts of its own.
        if self.folder.is_empty() {
            for (kind, script) in [
                (CheckKind::Test, "test"),
                (CheckKind::Lint, "lint"),
                (CheckKind::Typecheck, "typecheck"),
            ] {
                if self.all.iter().any(|c| c.kind == kind)
                    || !package::a_package_has(self.root, script)
                {
                    continue;
                }
                let run: &[&str] = match manager {
                    "pnpm" => &["pnpm", "-r", "--if-present", "run", script],
                    "npm" => &["npm", "run", script, "--workspaces", "--if-present"],
                    _ => continue,
                };
                self.add(kind, run, script, "package.json#workspaces");
            }
        }
        Ok(())
    }

    fn deno(&mut self, file: &str) -> Result<(), DiscoverError> {
        let doc = self.read(file)?;
        let doc = doc.and_then(|t| serde_norway::from_str::<Value>(&t).ok());
        let tasks = doc.and_then(|d| d.get("tasks").and_then(Value::as_mapping).cloned());
        let tasks = tasks.into_iter().flatten().filter_map(|(name, task)| {
            Some((name.as_str()?.to_string(), task.as_str()?.to_string()))
        });
        let tasks: Vec<_> = tasks.collect();
        self.named(&tasks, &format!("{file}#tasks."), |t| {
            argv(&["deno", "task", t])
        });
        Ok(())
    }

    /// `make`, `just`, `task` and `composer`.
    fn recipes(&mut self) -> Result<(), DiscoverError> {
        let all = TEST_SCRIPTS.iter().chain(LINT_SCRIPTS).chain(TYPE_SCRIPTS);
        let all: Vec<&str> = all.copied().collect();
        for (tool, files) in [
            ("make", &["GNUmakefile", "makefile", "Makefile"]),
            ("just", &["justfile", "Justfile", ".justfile"]),
        ] {
            for file in files {
                // Windows finds the same file by each of its names.
                let Some(text) = self.read(file)?.filter(|_| !self.origin_of(tool)) else {
                    continue;
                };
                let targets = all.iter().filter(|t| defines_target(&text, t));
                let targets: Vec<_> = targets.map(|t| (t.to_string(), String::new())).collect();
                self.named(&targets, &format!("{file}#"), |t| argv(&[tool, t]));
            }
        }
        for (tool, file, key) in [
            ("task", "Taskfile.yml", "tasks"),
            ("task", "Taskfile.yaml", "tasks"),
            ("composer", "composer.json", "scripts"),
        ] {
            let doc = self.read(file)?;
            let doc = doc.and_then(|t| serde_norway::from_str::<Value>(&t).ok());
            let names = doc.and_then(|d| d.get(key).and_then(Value::as_mapping).cloned());
            let names = names.into_iter().flatten();
            let names = names.filter_map(|(n, _)| Some((n.as_str()?.to_string(), String::new())));
            let names: Vec<_> = names.collect();
            self.named(&names, &format!("{file}#"), |t| match tool {
                "composer" => argv(&["composer", "run", t]),
                _ => argv(&[tool, t]),
            });
        }
        Ok(())
    }

    fn origin_of(&self, tool: &str) -> bool {
        self.all
            .iter()
            .any(|c| c.run.first().is_some_and(|p| p == tool))
    }

    fn python(&mut self) -> Result<(), DiscoverError> {
        let project = self.read("pyproject.toml")?.unwrap_or_default();
        // The projects of a workspace share the file at its root.
        let locked =
            |file: &str| self.has(file) || (!project.is_empty() && is_file(self.root, file));
        let runner: &[&str] = match () {
            _ if locked("uv.lock") => &["uv", "run"],
            _ if self.has("poetry.lock") => &["poetry", "run"],
            _ if self.has("pdm.lock") => &["pdm", "run"],
            _ if self.has("Pipfile.lock") => &["pipenv", "run"],
            _ => &[],
        };
        let mut pytest = self.has("pytest.ini").then_some("pytest.ini");
        for file in [
            "pyproject.toml",
            "setup.cfg",
            "tox.ini",
            "requirements.txt",
            "requirements-dev.txt",
        ] {
            let says = self
                .read(file)?
                .is_some_and(|t| t.to_lowercase().contains("pytest"));
            pytest = pytest.or(says.then_some(file));
        }
        if let Some(file) = pytest {
            self.add(CheckKind::Test, &[runner, &["pytest"]].concat(), "", file);
        }
        // Only where the project says which version it wants.
        if runner.is_empty() {
            return Ok(());
        }
        let names = |tool: &str| {
            let quoted = [
                format!("\"{tool}"),
                format!("'{tool}"),
                format!("\n{tool} ="),
            ];
            quoted.iter().any(|q| project.contains(q.as_str()))
        };
        let file = "pyproject.toml";
        let ruff =
            project.contains("[tool.ruff") || self.has("ruff.toml") || self.has(".ruff.toml");
        if names("ruff") {
            self.add(
                CheckKind::Lint,
                &[runner, &["ruff", "check"]].concat(),
                "",
                file,
            );
        } else if ruff && runner[0] == "uv" {
            self.add(CheckKind::Lint, &["uvx", "ruff", "check"], "", file);
        }
        if names("mypy") && project.contains("[tool.mypy]") && project.contains("\nfiles") {
            self.add(
                CheckKind::Typecheck,
                &[runner, &["mypy"]].concat(),
                "",
                file,
            );
        }
        Ok(())
    }

    fn others(&mut self) -> Result<(), DiscoverError> {
        if self.has("Cargo.toml") {
            self.add(CheckKind::Test, &["cargo", "test"], "", "Cargo.toml");
        }
        if self.has("go.mod") {
            self.add(CheckKind::Test, &["go", "test", "./..."], "", "go.mod");
            let configs = [".golangci.yml", ".golangci.yaml", ".golangci.toml"];
            if let Some(file) = configs.into_iter().find(|f| self.has(f)) {
                self.add(CheckKind::Lint, &["golangci-lint", "run"], "", file);
            }
        }
        if self.has_folder("src/test") {
            for (file, run) in [
                ("gradlew", ["./gradlew", "test"]),
                ("mvnw", ["./mvnw", "test"]),
                ("pom.xml", ["mvn", "test"]),
            ] {
                if self.has(file) {
                    self.add(CheckKind::Test, &run, "", file);
                    break;
                }
            }
        }
        let gems = self.read("Gemfile.lock")?.unwrap_or_default();
        let gem = |name: &str| gems.contains(&format!("    {name} ("));
        if self.has(".rubocop.yml") && gem("rubocop") {
            self.add(
                CheckKind::Lint,
                &["bundle", "exec", "rubocop"],
                "",
                ".rubocop.yml",
            );
        }
        if self.has(".rspec") && gem("rspec-core") {
            self.add(CheckKind::Test, &["bundle", "exec", "rspec"], "", ".rspec");
        } else if self.has("bin/rails") && self.has_folder("test") {
            self.add(CheckKind::Test, &["bin/rails", "test"], "", "bin/rails");
        }
        let packages = self.read("composer.lock")?.unwrap_or_default();
        for (package, file, program, kind) in [
            (
                "phpunit/phpunit",
                "phpunit.xml",
                "vendor/bin/phpunit",
                CheckKind::Test,
            ),
            (
                "phpunit/phpunit",
                "phpunit.xml.dist",
                "vendor/bin/phpunit",
                CheckKind::Test,
            ),
        ] {
            if packages.contains(&format!("\"{package}\"")) && self.has(file) {
                self.add(kind, &[program], "", file);
            }
        }
        if self.has("mix.exs") && self.has_folder("test") {
            self.add(CheckKind::Test, &["mix", "test"], "", "mix.exs");
        }
        let pubspec = self.read("pubspec.yaml")?.unwrap_or_default();
        if pubspec.contains("sdk: flutter") {
            self.add(CheckKind::Lint, &["flutter", "analyze"], "", "pubspec.yaml");
            if self.has_folder("test") {
                self.add(CheckKind::Test, &["flutter", "test"], "", "pubspec.yaml");
            }
        }
        if let Some(solution) = self.dotnet_tests() {
            self.add(CheckKind::Test, &["dotnet", "test"], "", &solution);
        }
        Ok(())
    }

    /// The solution, or the only project, of a repo that has a test project.
    fn dotnet_tests(&self) -> Option<String> {
        let top = self.root.join(self.folder);
        let files = |dir: &Path| -> Vec<String> {
            let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
            entries
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        };
        let mut names = files(&top);
        names.sort();
        let ends = |name: &String, ends: &[&str]| ends.iter().any(|end| name.ends_with(end));
        let solution = names.iter().find(|n| ends(n, &[".sln", ".slnx"]))?.clone();
        let mut folders = vec![top.clone()];
        for name in &names {
            let dir = top.join(name);
            if dir.is_dir() && !name.starts_with('.') && !listed("node_modules bin obj", name) {
                folders.extend(
                    files(&dir)
                        .iter()
                        .map(|n| dir.join(n))
                        .filter(|d| d.is_dir()),
                );
                folders.push(dir);
            }
        }
        let tests = |dir: &Path| {
            files(dir)
                .iter()
                .filter(|n| n.ends_with(".csproj"))
                .any(|n| {
                    std::fs::read_to_string(dir.join(n))
                        .is_ok_and(|t| t.contains("Microsoft.NET.Test.Sdk"))
                })
        };
        folders.iter().any(|d| tests(d)).then_some(solution)
    }
}
