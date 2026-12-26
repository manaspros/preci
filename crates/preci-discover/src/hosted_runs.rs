//! Whether hosted CI runs a check, and whether a check is likely heavy on a person's computer.
//!
//! A wrong "hosted CI runs it" leaves a check that nobody runs. So the answer is yes only when the
//! workflow is read and everything about the way to the command is known: the events, the job, all
//! that it `needs`, and the step. Whatever else is there is a no.

use std::collections::BTreeSet;
use std::path::Path;

use preci_core::config::CheckDef;
use serde_norway::{Mapping, Value};

use crate::{read_optional, shows, workflows};

/// How deep a script of `package.json` can call another one.
const MOST_SCRIPTS: usize = 4;

/// First words of a line after which nobody can say what runs, or whether a failure counts.
const FLOW: &str = "cd pushd popd exit return if then else elif fi for while until case esac do \
    done set shopt eval exec source . alias function trap break continue";

/// A command as it is compared: single spaces, and `npm test` for `npm run test`.
fn plain(command: &str) -> String {
    let words: Vec<&str> = command.split_whitespace().collect();
    words.join(" ").replace(" run test", " test")
}

fn folder(dir: &str) -> &str {
    dir.trim_start_matches("./").trim_matches(['.', '/'])
}

/// The commands of a script, if each of its lines is a plain command whose failure fails the whole.
fn commands(script: &str) -> Option<Vec<&str>> {
    let lines: Vec<&str> = script
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let parts: Vec<&str> = line.split("&&").map(str::trim).collect();
        // The shell goes on after a chain that failed, unless it was the last line.
        if parts.len() > 1 && i + 1 != lines.len() {
            return None;
        }
        for part in parts {
            let odd = part.contains(['|', ';', '&', '<', '>', '(', ')', '`'])
                || part.contains("${{")
                || part.ends_with('\\')
                || part.matches('"').count() % 2 == 1
                || part.matches('\'').count() % 2 == 1;
            let first = part.split_whitespace().next()?;
            // It can put another tool in the place of the one that the check means.
            let path = first == "export" && part.contains("PATH");
            if odd
                || path
                || first.starts_with(['{', '!'])
                || FLOW.split_whitespace().any(|w| w == first)
            {
                return None;
            }
            out.push(part);
        }
    }
    Some(out)
}

/// Whether `command` is `wanted`, or a script of `package.json` in `dir` that runs it.
fn leads_to(root: &Path, dir: &str, command: &str, wanted: &str, deep: usize) -> bool {
    if plain(command) == wanted {
        return true;
    }
    let script = match command.split_whitespace().collect::<Vec<_>>()[..] {
        ["npm" | "pnpm" | "yarn", "run", name] => name,
        ["npm" | "pnpm" | "yarn", "test"] => "test",
        ["pnpm" | "yarn", name] => name,
        _ => return false,
    };
    let file = Path::new(dir).join("package.json");
    let text = read_optional(root, &file.to_string_lossy().replace('\\', "/"));
    let Some(json) = text.ok().flatten() else {
        return false;
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&json) else {
        return false;
    };
    let script = json["scripts"][script].as_str().and_then(commands);
    deep > 0
        && script.is_some_and(|all| {
            all.iter()
                .any(|one| leads_to(root, dir, one, wanted, deep - 1))
        })
}

/// Whether `map` has no other keys than the words of `known`.
fn only(map: &Mapping, known: &str) -> bool {
    map.keys().all(|key| {
        key.as_str()
            .is_some_and(|k| known.split_whitespace().any(|w| w == k))
    })
}

fn absent_or_false(value: Option<&Value>) -> bool {
    value.is_none_or(|v| v.as_bool() == Some(false))
}

/// Whether every push, or every pull request into `main`, starts the workflow.
fn starts_on_every_change(on: &Value, main: &str) -> bool {
    let change = |event: Option<&str>| matches!(event, Some("push" | "pull_request"));
    match on {
        Value::String(one) => change(Some(one)),
        Value::Sequence(all) => all.iter().any(|e| change(e.as_str())),
        Value::Mapping(map) => map.iter().any(|(event, filter)| {
            let none = filter.is_null() || filter.as_mapping().is_some_and(Mapping::is_empty);
            match event.as_str() {
                Some("push") => none,
                Some("pull_request") => {
                    none || filter.as_mapping().is_some_and(|f| {
                        only(f, "branches")
                            && filter["branches"].as_sequence().is_some_and(|all| {
                                let all: Vec<&str> = all.iter().filter_map(Value::as_str).collect();
                                // A `!` takes branches out again, maybe this one.
                                !all.iter().any(|b| b.starts_with('!'))
                                    && all.iter().any(|b| *b == main || *b == "**")
                            })
                    })
                }
                _ => false,
            }
        }),
        _ => false,
    }
}

/// The runners that the job asks for, when all are known ones of GitHub.
fn runners(job: &Value) -> Option<Vec<&str>> {
    let known = |name: &str| {
        let system = ["ubuntu-", "windows-", "macos-"];
        system.iter().any(|s| name.starts_with(s))
    };
    let one = job["runs-on"].as_str()?;
    let Some(inner) = one.strip_prefix("${{").and_then(|r| r.strip_suffix("}}")) else {
        return known(one).then(|| vec![one]);
    };
    let matrix = job["strategy"]["matrix"].as_mapping()?;
    let key = inner.trim().strip_prefix("matrix.")?;
    if matrix.contains_key("include") {
        return None;
    }
    let all = job["strategy"]["matrix"][key].as_sequence()?;
    let all: Vec<&str> = all.iter().filter_map(Value::as_str).collect();
    (!all.is_empty() && all.iter().all(|n| known(n))).then_some(all)
}

/// Whether the next run of the workflow, also of another branch, can cancel this one.
fn can_be_cancelled(concurrency: &Value) -> bool {
    let group = concurrency["group"].as_str();
    group.is_some_and(|g| !g.contains("${{"))
        && !absent_or_false(concurrency.get("cancel-in-progress"))
}

/// Whether a step of the job brings in other code than the change, or another environment.
fn job_changes_what_is_tested(job: &Value) -> bool {
    let steps = job["steps"].as_sequence().into_iter().flatten();
    steps.into_iter().any(|step| {
        let uses = step["uses"].as_str().unwrap_or_default().to_lowercase();
        let other_code = uses.starts_with("actions/checkout@")
            && ["repository", "ref", "path"]
                .iter()
                .any(|key| step["with"].get(key).is_some());
        let script = step["run"].as_str().unwrap_or_default();
        other_code || script.contains("GITHUB_ENV")
    })
}

/// Whether the job `id` surely runs, and fails the workflow when it fails.
fn job_surely_runs(jobs: &Value, id: &str, seen: &mut BTreeSet<String>) -> bool {
    let job = &jobs[id];
    let Some(map) = job.as_mapping() else {
        return false;
    };
    let strategy = serde_norway::to_string(&job["strategy"]).unwrap_or_default();
    let known = only(
        map,
        "name runs-on needs steps env defaults permissions strategy services container \
         timeout-minutes outputs concurrency continue-on-error",
    ) && absent_or_false(map.get("continue-on-error"))
        && !strategy.contains("${{")
        && !job["strategy"]["matrix"].as_mapping().is_some_and(|m| {
            let empty = |v: &Value| v.as_sequence().is_some_and(Vec::is_empty);
            m.contains_key("exclude") || m.values().any(empty)
        })
        && !can_be_cancelled(&job["concurrency"])
        && runners(job).is_some();
    let needs = match &job["needs"] {
        Value::Null => vec![],
        Value::String(one) => vec![Some(one.as_str())],
        Value::Sequence(all) => all.iter().map(Value::as_str).collect(),
        _ => vec![None],
    };
    // A job that needs itself never starts.
    known
        && seen.insert(id.to_string())
        && needs
            .iter()
            .all(|need| need.is_some_and(|need| job_surely_runs(jobs, need, &mut seen.clone())))
}

/// The folder of the step, if it surely runs and its failure counts.
fn step_surely_runs<'a>(workflow: &'a Value, job: &'a Value, step: &'a Value) -> Option<&'a str> {
    let map = step.as_mapping()?;
    let known = only(
        map,
        "name id run uses with env shell working-directory timeout-minutes continue-on-error",
    ) && absent_or_false(map.get("continue-on-error"));
    let set = |key: &str| {
        let own = step[key].as_str();
        own.or_else(|| job["defaults"]["run"][key].as_str())
            .or_else(|| workflow["defaults"]["run"][key].as_str())
    };
    let shell = set("shell");
    if !known || !matches!(shell, None | Some("bash" | "sh")) {
        return None;
    }
    // Without a `shell:`, Windows has PowerShell, which goes on after a line that failed.
    if let Some(script) = step["run"].as_str().filter(|_| shell.is_none()) {
        let windows = runners(job)?.iter().any(|r| r.starts_with("windows-"));
        if windows && commands(script)?.len() > 1 {
            return None;
        }
    }
    let dir = set("working-directory").unwrap_or_default();
    (!dir.contains("..")).then_some(dir)
}

/// The workflows of the repo, by file name.
fn workflow_files(root: &Path) -> Vec<(String, String)> {
    let Ok(entries) = std::fs::read_dir(root.join(".github/workflows")) else {
        return vec![];
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let yaml = name.ends_with(".yml") || name.ends_with(".yaml");
            let text = yaml.then(|| std::fs::read_to_string(e.path()).ok())??;
            Some((name, text))
        })
        .collect()
}

/// A workflow that runs on every change, and what `preci hosted` reads in it.
struct Sure {
    file: String,
    workflow: Value,
    read: Option<workflows::skip::HostedFile>,
}

impl Sure {
    /// The jobs that surely run and test the change.
    fn jobs(&self) -> impl Iterator<Item = (&str, &Value)> {
        let jobs = self.workflow["jobs"].as_mapping();
        jobs.into_iter()
            .flat_map(Mapping::keys)
            .filter_map(Value::as_str)
            .map(|id| (id, &self.workflow["jobs"][id]))
            .filter(|(id, job)| {
                job_surely_runs(&self.workflow["jobs"], id, &mut BTreeSet::new())
                    && !job_changes_what_is_tested(job)
            })
    }

    /// Whether the step that `claim` is about is still there and surely runs.
    fn holds(&self, claim: &str) -> bool {
        self.jobs().any(|(id, job)| {
            let says = claim.strip_prefix(&format!("{}/{id}: ", self.file));
            let at = says.and_then(|says| self.read.as_ref()?.step_of(id, says));
            let step = at.and_then(|at| job["steps"].as_sequence()?.get(at));
            step.is_some_and(|step| {
                step_surely_runs(&self.workflow, job, step).is_some()
                    && step["run"].as_str().is_none_or(|r| commands(r).is_some())
            })
        })
    }

    /// Whether a step of it runs `wanted` in the folder `cwd`.
    fn runs(&self, root: &Path, wanted: &str, cwd: &str) -> bool {
        self.jobs().any(|(_, job)| {
            let steps = job["steps"].as_sequence();
            steps.into_iter().flatten().any(|step| {
                let Some(dir) = step_surely_runs(&self.workflow, job, step) else {
                    return false;
                };
                let Some(script) = step["run"].as_str().filter(|_| folder(dir) == cwd) else {
                    return false;
                };
                commands(script).is_some_and(|all| {
                    // A check of several lines is the whole script.
                    plain(script) == wanted
                        || all
                            .iter()
                            .any(|one| leads_to(root, cwd, one, wanted, MOST_SCRIPTS))
                })
            })
        })
    }
}

fn sure_workflows(root: &Path, main: &str) -> Vec<Sure> {
    let files = workflow_files(root).into_iter();
    files
        .filter_map(|(file, text)| {
            let workflow = serde_norway::from_str::<Value>(&text).ok()?;
            let known = only(
                workflow.as_mapping()?,
                "name run-name on permissions env defaults jobs concurrency",
            );
            let sure = known
                && starts_on_every_change(&workflow["on"], main)
                && !can_be_cancelled(&workflow["concurrency"]);
            sure.then(|| Sure {
                read: workflows::skip::read(root, &file, &text).ok(),
                file,
                workflow,
            })
        })
        .collect()
}

/// Whether a workflow of the repo in `root` surely runs the command `run` in `cwd` on each change.
/// For a check that stands in for steps (`replaces`), each of them has to be there and surely run.
/// `main`: the default branch.
pub fn hosted_runs(
    root: &Path,
    run: &[String],
    cwd: Option<&Path>,
    replaces: &[String],
    main: &str,
) -> bool {
    let sure = sure_workflows(root, main);
    if !replaces.is_empty() {
        return replaces
            .iter()
            .all(|claim| sure.iter().any(|w| w.holds(claim)));
    }
    let wanted = plain(&run.join(" "));
    let cwd = cwd.map(|d| d.to_string_lossy().replace('\\', "/"));
    let cwd = folder(cwd.as_deref().unwrap_or_default());
    sure.iter().any(|w| w.runs(root, &wanted, cwd))
}

/// Why this check will likely be heavy here, if something in the repo says so.
pub fn likely_heavy(root: &Path, def: &CheckDef) -> Option<&'static str> {
    shows::forget();
    let text = def.run.join(" ");
    let dir = def.cwd.as_ref().map(|d| d.display().to_string());
    let read = shows::read(root, dir.as_deref(), &text);
    let commands: Vec<Vec<&str>> = text
        .lines()
        .chain(read.commands.iter().map(String::as_str))
        .map(|c| c.split_whitespace().collect())
        .collect();
    let any = |test: &dyn Fn(&[&str]) -> bool| commands.iter().any(|c| test(c));
    let tool = |words: &[&str], name: &str| {
        words
            .iter()
            .any(|w| w.rsplit(['/', '\\']).next() == Some(name))
    };
    if any(&|w| {
        (tool(w, "playwright") && w.contains(&"test")) || tool(w, "cypress") && w.contains(&"run")
    }) {
        return Some("runs tests in a browser");
    }
    if any(&|w| tool(w, "docker") && w.contains(&"build")) {
        return Some("builds a Docker image");
    }
    let workspace = [def.cwd.clone().unwrap_or_default(), Default::default()]
        .iter()
        .any(|dir| {
            let manifest = root.join(dir).join("Cargo.toml");
            std::fs::read_to_string(manifest).is_ok_and(|text| {
                text.lines()
                    .any(|l| l.trim_start().starts_with("[workspace"))
            })
        });
    let release =
        |w: &[&str]| tool(w, "cargo") && w.iter().any(|w| *w == "--release" || *w == "-r");
    (workspace && any(&release)).then_some("builds a Rust workspace in release mode")
}

#[cfg(test)]
mod tests {
    use preci_core::config::parse_config;

    use super::*;

    fn repo(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        dir
    }

    fn argv(command: &str) -> Vec<String> {
        command.split(' ').map(String::from).collect()
    }

    /// A workflow with one job `t`: `on`, more lines of the job, and the lines of its steps.
    fn ci(on: &str, job: &str, steps: &str) -> String {
        format!("on: {on}\njobs:\n  t:\n    runs-on: ubuntu-latest\n{job}    steps:\n{steps}")
    }

    fn runs(files: &[(&str, &str)], command: &str) -> bool {
        let dir = repo(files);
        hosted_runs(dir.path(), &argv(command), None, &[], "main")
    }

    const WF: &str = ".github/workflows/ci.yml";
    const STEP: &str = "      - run: cargo test\n";
    const IF_MAIN: &str = "    if: github.ref == 'refs/heads/main'\n";

    fn block(lines: &[&str]) -> String {
        let lines: String = lines.iter().map(|l| format!("          {l}\n")).collect();
        format!("      - run: |\n{lines}")
    }

    #[test]
    fn yes_only_where_the_workflow_surely_runs_it_and_its_failure_counts() {
        let step = |more: &str| format!("{STEP}{more}");
        let with_needs = |first: &str| {
            format!(
                "on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n{first}    steps:\n      - run: true\n  t:\n    needs: a\n    runs-on: ubuntu-latest\n    steps:\n{STEP}"
            )
        };
        let no = [
            // C1
            ("job if and services", ci("push", &format!("{IF_MAIN}    services:\n      db:\n        image: postgres\n"), STEP)),
            ("step if and shell", ci("push", "", &step("        if: github.ref == 'refs/heads/main'\n        shell: pwsh\n"))),
            ("step if and secret", ci("push", "", &step("        if: github.ref == 'refs/heads/main'\n        env:\n          T: ${{ secrets.T }}\n"))),
            ("needs a job that never runs", with_needs("    if: false\n")),
            ("step may fail", ci("push", "", &step("        continue-on-error: true\n"))),
            ("job may fail", ci("push", "    continue-on-error: true\n", STEP)),
            ("or true", ci("push", "", "      - run: cargo test || true\n")),
            ("in an if", ci("push", "", &block(&["if [ -f x ]; then", "  cargo test", "fi"]))),
            ("after exit", ci("push", "", &block(&["exit 0", "cargo test"]))),
            ("heredoc", ci("push", "", &block(&["cat <<EOF", "cargo test", "EOF"]))),
            ("cd and", ci("push", "", "      - run: cd web && cargo test\n")),
            ("cd line", ci("push", "", &block(&["cd web", "cargo test"]))),
            ("open quote", ci("push", "", &block(&["echo \"", "cargo test", "\""]))),
            ("chain before the end", ci("push", "", &block(&["cargo test && echo ok", "echo done"]))),
            ("errors off", ci("push", "", &block(&["set +e", "cargo test", "echo done"]))),
            ("windows goes on after a failure", "on: push\njobs:\n  t:\n    runs-on: windows-latest\n    steps:\n      - run: |\n          cargo test\n          echo done\n".to_string()),
            // C2
            ("docs only", ci("\n  push:\n    paths: ['docs/**']", "", STEP)),
            ("closed only", ci("\n  pull_request:\n    types: [closed]", "", STEP)),
            ("labeled only", ci("\n  pull_request:\n    types: [labeled]", "", STEP)),
            ("only after it is on main", ci("\n  push:\n    branches: [main]", "", STEP)),
            ("pulls into another branch", ci("\n  pull_request:\n    branches: [release]", "", STEP)),
            ("the workflow of the base", ci("pull_request_target", "", STEP)),
            // Unknown is no.
            ("unknown key", ci("push", "    sometimes: true\n", STEP)),
            ("environment", ci("push", "    environment: prod\n", STEP)),
            ("unknown runner", "on: push\njobs:\n  t:\n    runs-on: self-hosted\n    steps:\n      - run: cargo test\n".to_string()),
            ("needs what is not there", ci("push", "    needs: gone\n", STEP)),
            // Legs that nobody can count.
            ("matrix exclude", ci("push", "    strategy:\n      matrix:\n        n: [1]\n        exclude: [{ n: 1 }]\n", STEP)),
            ("matrix include with its runner", "on: push\njobs:\n  t:\n    strategy:\n      matrix:\n        os: [ubuntu-latest]\n        include: [{ os: self-hosted }]\n    runs-on: ${{ matrix.os }}\n    steps:\n      - run: cargo test\n".to_string()),
            ("matrix of an expression", ci("push", "    strategy:\n      matrix: ${{ fromJSON(needs.a.outputs.m) }}\n", STEP)),
            ("empty matrix", ci("push", "    strategy:\n      matrix:\n        n: []\n", STEP)),
            // S2
            ("all but main", ci("\n  pull_request:\n    branches: ['**', '!main']", "", STEP)),
            ("main but not main", ci("\n  pull_request:\n    branches: [main, '!main']", "", STEP)),
            ("another repo", ci("push", "", &format!("      - uses: actions/checkout@v4\n        with:\n          repository: a/b\n{STEP}"))),
            ("another ref", ci("push", "", &format!("      - uses: actions/checkout@v4\n        with:\n          ref: v1\n{STEP}"))),
            ("another folder", ci("push", "", &format!("      - uses: Actions/Checkout@v4\n        with:\n          path: x\n{STEP}"))),
            // Cancelled by the next push.
            ("one group for all", format!("concurrency:\n  group: ci\n  cancel-in-progress: true\n{}", ci("push", "", STEP))),
            ("one group for all jobs", ci("push", "    concurrency:\n      group: ci\n      cancel-in-progress: true\n", STEP)),
            ("another tool on the path", ci("push", "", &block(&["export PATH=$PWD/bin", "cargo test"]))),
            ("another environment", ci("push", "", &format!("      - run: echo \"A=1\" >> $GITHUB_ENV\n{STEP}"))),
            ("a folder above", ci("push", "", &step("        working-directory: ../web\n"))),
        ];
        for (why, yml) in &no {
            assert!(!runs(&[(WF, yml)], "cargo test"), "{why}:\n{yml}");
        }
        let yes = [
            ("push", ci("[push]", "", STEP)),
            ("pull request", ci("[pull_request]", "", STEP)),
            ("the usual", ci("\n  push:\n    branches: [main]\n  pull_request:", "", STEP)),
            ("pulls into main", ci("\n  pull_request:\n    branches: [main]", "", STEP)),
            ("needs a plain job", with_needs("")),
            ("plain lines", ci("push", "", &block(&["# all of them", "cargo build", "cargo test"]))),
            ("chain at the end", ci("push", "", "      - run: cargo build && cargo test\n")),
            ("bash", ci("push", "", &step("        shell: bash\n"))),
            ("plain checkout", ci("push", "", &format!("      - uses: actions/checkout@v4\n        with:\n          fetch-depth: 0\n{STEP}"))),
            ("a group for each branch", format!("concurrency:\n  group: ci-${{{{ github.ref }}}}\n  cancel-in-progress: true\n{}", ci("push", "", STEP))),
            ("matrix of runners", "on: push\njobs:\n  t:\n    strategy:\n      matrix:\n        os: [ubuntu-latest, windows-latest]\n    runs-on: ${{ matrix.os }}\n    steps:\n      - run: cargo test\n".to_string()),
        ];
        for (why, yml) in &yes {
            assert!(runs(&[(WF, yml)], "cargo test"), "{why}:\n{yml}");
        }
        assert!(!runs(
            &[(WF, &ci("push", "", STEP))],
            "cargo test --workspace"
        ));
        assert!(!runs(
            &[(WF, &ci("workflow_dispatch", "", STEP))],
            "cargo test"
        ));
        assert!(!runs(&[], "cargo test"));
    }

    #[test]
    fn scripts_are_followed_under_the_same_rules_and_folders_count() {
        let yml = ci("push", "", "      - run: npm run ci\n");
        let with = |script: &str| {
            format!(
                r#"{{"scripts":{{"ci":"{script}","lint":"eslint .","test":"playwright test"}}}}"#
            )
        };
        let moved = with("cd web && npm run lint && npm test");
        let plain = with("npm run lint && npm test");
        for command in ["npm test", "npm run lint", "playwright test"] {
            assert!(
                !runs(&[(WF, &yml), ("package.json", &moved)], command),
                "{command}"
            );
            assert!(
                runs(&[(WF, &yml), ("package.json", &plain)], command),
                "{command}"
            );
        }
        let web = ci(
            "push",
            "",
            "      - run: npm test\n        working-directory: web\n",
        );
        let dir = repo(&[(WF, &web)]);
        let at = |cwd: Option<&str>| {
            hosted_runs(
                dir.path(),
                &argv("npm test"),
                cwd.map(Path::new),
                &[],
                "main",
            )
        };
        assert!(at(Some("web")) && !at(None) && !at(Some("api")));
    }

    #[test]
    fn a_claimed_step_counts_only_while_it_is_there_and_surely_runs() {
        let good = ci("push", "", "      - run: make all\n");
        let dir = repo(&[(WF, &good)]);
        let claim = claimed(dir.path(), &good);
        let says = |yml: &str, claim: &str| {
            let dir = repo(&[(WF, yml)]);
            hosted_runs(dir.path(), &argv("x"), None, &[claim.to_string()], "main")
        };
        assert!(says(&good, &claim), "{claim}");
        assert!(
            !says(&good, "ci.yml/t"),
            "a job alone says nothing about its steps"
        );
        for (why, yml) in [
            ("step gone", ci("push", "", "      - run: echo nothing\n")),
            (
                "job off",
                ci("push", "    if: false\n", "      - run: make all\n"),
            ),
            (
                "job on main only",
                ci("push", IF_MAIN, "      - run: make all\n"),
            ),
            (
                "push to main only",
                ci(
                    "\n  push:\n    branches: [main]",
                    "",
                    "      - run: make all\n",
                ),
            ),
            (
                "docs only",
                ci(
                    "\n  push:\n    paths: ['docs/**']",
                    "",
                    "      - run: make all\n",
                ),
            ),
        ] {
            assert!(!says(&yml, &claim), "{why}");
        }
    }

    #[test]
    fn every_claim_needs_a_step_that_surely_runs() {
        let two = |u: &str| {
            format!(
                "on: push\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: make all\n  u:\n    runs-on: ubuntu-latest\n{u}"
            )
        };
        let good = two("    steps:\n      - run: make more\n");
        let dir = repo(&[(WF, &good)]);
        let file = workflows::skip::read(dir.path(), "ci.yml", &good).unwrap();
        let claims = [
            format!("ci.yml/t: {}", file.says("t")[0]),
            format!("ci.yml/u: {}", file.says("u")[0]),
        ];
        let says = |yml: &str| {
            let dir = repo(&[(WF, yml)]);
            // The command itself is there too: a broken claim is still a no.
            hosted_runs(dir.path(), &argv("make all"), None, &claims, "main")
        };
        assert!(says(&good));
        for (why, u) in [
            ("off", "    if: false\n    steps:\n      - run: make more\n"),
            ("changed", "    steps:\n      - run: echo nothing\n"),
        ] {
            assert!(!says(&two(u)), "{why}");
        }
    }

    /// The claim for the first step of job `t`, as `preci hosted` writes it.
    fn claimed(root: &Path, yml: &str) -> String {
        let file = workflows::skip::read(root, "ci.yml", yml).unwrap();
        format!("ci.yml/t: {}", file.says("t")[0])
    }

    #[test]
    fn what_is_likely_heavy() {
        let dir = repo(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"a\"]\n"),
            ("package.json", r#"{"scripts":{"e2e":"playwright test"}}"#),
        ]);
        let of = |run: &str| {
            let yml = format!(
                "version: 1\nchecks:\n  c:\n    run: [{}]\n",
                run.split(' ')
                    .map(|w| format!("\"{w}\""))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            likely_heavy(dir.path(), &parse_config(&yml).unwrap().checks["c"])
        };
        assert_eq!(of("npm run e2e"), Some("runs tests in a browser"));
        assert_eq!(of("docker build ."), Some("builds a Docker image"));
        assert_eq!(
            of("cargo build --release"),
            Some("builds a Rust workspace in release mode")
        );
        assert_eq!(of("cargo test"), None);
        assert_eq!(of("npm run lint"), None);
        let single = repo(&[("Cargo.toml", "[package]\nname = \"a\"\n")]);
        let def = parse_config("version: 1\nchecks:\n  c:\n    run: [cargo, build, --release]\n")
            .unwrap();
        assert_eq!(likely_heavy(single.path(), &def.checks["c"]), None);
    }
}
