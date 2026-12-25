//! Everything in a workflow file that preci understands. This is the only list.
//!
//! A job can be skipped only when each key and each value in it, and at the top of its file, is on
//! this list. GitHub gets new keys, and an action new inputs: what isn't here can change what a job
//! checks, so the job runs, and the reason names the key.
//!
//! The same goes for `${{ }}`. preci works out only `${{ env.NAME }}` in an input of an action, when
//! the file says what `NAME` is. Any other one keeps the job running, except where the value changes
//! nothing about the checks ([`Rule::Any`], [`In::Free`]), such as the name of a step.

use std::collections::BTreeMap;

use serde_norway::Value;

use super::reads;
use crate::workflows::hosted::{events_of, plain};

/// What is known about the value of a key.
enum Rule {
    /// It changes nothing about what is checked.
    Any,
    /// One text or number, without `${{ }}`. It is compared, or it is part of the hash of a step.
    Plain,
    /// Names, each with such a value.
    Env,
    /// Only these keys.
    Map(&'static [(&'static str, Rule)]),
    /// Text, or only these keys.
    TextOr(&'static [(&'static str, Rule)]),
    /// What GitHub allows the token of the job. Whether that is too much is asked elsewhere.
    Rights,
    /// The events, each with only its known filters.
    Events,
    /// Read somewhere else in [`super`], which has a reason of its own for what it doesn't
    /// understand.
    Elsewhere,
}
use Rule::*;

const RUN_DEFAULTS: Rule = Map(&[(
    "run",
    Map(&[("shell", Plain), ("working-directory", Plain)]),
)]);

const CONCURRENCY: Rule = TextOr(&[("group", Any), ("cancel-in-progress", Any), ("queue", Any)]);

const WORKFLOW: &[(&str, Rule)] = &[
    ("name", Any),
    ("run-name", Any),
    ("on", Events),
    ("permissions", Rights),
    ("env", Env),
    ("defaults", RUN_DEFAULTS),
    ("concurrency", CONCURRENCY),
    ("cache-mode", Any),
    ("jobs", Elsewhere),
];

const JOB: &[(&str, Rule)] = &[
    // GitHub shows a skipped job without working out its name.
    ("name", Plain),
    ("permissions", Rights),
    ("needs", Elsewhere),
    ("if", Elsewhere),
    ("runs-on", Elsewhere),
    ("environment", Elsewhere),
    ("concurrency", CONCURRENCY),
    ("cache-mode", Any),
    ("outputs", Elsewhere),
    ("env", Env),
    ("defaults", RUN_DEFAULTS),
    ("steps", Elsewhere),
    ("timeout-minutes", Any),
    ("strategy", Elsewhere),
    ("continue-on-error", Any),
    ("container", Elsewhere),
    ("services", Elsewhere),
    ("uses", Elsewhere),
    // Only for a job that calls another workflow, which always runs.
    ("with", Elsewhere),
    ("secrets", Elsewhere),
];

const STEP: &[(&str, Rule)] = &[
    ("id", Any),
    ("if", Elsewhere),
    ("name", Any),
    ("uses", Elsewhere),
    ("run", Plain),
    ("working-directory", Plain),
    ("shell", Plain),
    ("with", Elsewhere),
    ("env", Env),
    ("continue-on-error", Any),
    ("timeout-minutes", Any),
];

const EVENTS: &[(&str, &[&str])] = &[
    (
        "push",
        &[
            "branches",
            "branches-ignore",
            "tags",
            "tags-ignore",
            "paths",
            "paths-ignore",
        ],
    ),
    (
        "pull_request",
        &[
            "types",
            "branches",
            "branches-ignore",
            "paths",
            "paths-ignore",
        ],
    ),
    // A mark is only ever about a push or a pull request, so these run everything.
    ("workflow_dispatch", &["inputs"]),
    ("schedule", &["cron", "timezone"]),
    ("merge_group", &["types", "branches", "branches-ignore"]),
    ("release", &["types"]),
    // These have a reason of their own.
    (
        "pull_request_target",
        &[
            "types",
            "branches",
            "branches-ignore",
            "paths",
            "paths-ignore",
        ],
    ),
    ("workflow_call", &["inputs", "outputs", "secrets"]),
];

const RIGHTS: &[&str] = &[
    "actions",
    "artifact-metadata",
    "attestations",
    "checks",
    "code-quality",
    "contents",
    "copilot-requests",
    "deployments",
    "discussions",
    "id-token",
    "issues",
    "packages",
    "pages",
    "pull-requests",
    "security-events",
    "statuses",
    "vulnerability-alerts",
];

/// What is known about an input of an action.
#[derive(Clone, Copy)]
enum In {
    /// It changes nothing about what is checked.
    Free,
    /// Part of the hash of every step.
    Tool,
    /// The same, and shown next to what this program is here.
    Version(&'static str),
    /// The same, and the version is in the file that it names.
    File(&'static str),
}
use In::*;

struct Action {
    names: &'static [&'static str],
    /// Separated by spaces, in lower case.
    inputs: &'static [(In, &'static str)],
}

const ACTIONS: &[Action] = &[
    Action {
        names: &["actions/checkout"],
        inputs: &[(
            Free,
            "fetch-depth fetch-tags persist-credentials clean filter show-progress set-safe-directory",
        )],
    },
    Action {
        names: &[
            "actions/cache",
            "actions/cache/restore",
            "actions/cache/save",
        ],
        inputs: &[(
            Free,
            "path key restore-keys upload-chunk-size enablecrossosarchive fail-on-cache-miss lookup-only save-always",
        )],
    },
    Action {
        names: &["actions/upload-artifact"],
        inputs: &[(
            Free,
            "name path if-no-files-found retention-days compression-level overwrite include-hidden-files",
        )],
    },
    Action {
        names: &["actions/setup-node"],
        inputs: &[
            (Version("node"), "node-version"),
            (File("node"), "node-version-file"),
            (Tool, "architecture"),
            (
                Free,
                "check-latest cache package-manager-cache cache-dependency-path",
            ),
        ],
    },
    Action {
        names: &["actions/setup-python"],
        inputs: &[
            (Version("python"), "python-version"),
            (File("python"), "python-version-file"),
            (
                Tool,
                "architecture allow-prereleases freethreaded update-environment pip-version",
            ),
            (Free, "check-latest cache cache-dependency-path"),
        ],
    },
    Action {
        names: &["actions/setup-go"],
        inputs: &[
            (Version("go"), "go-version"),
            (File("go"), "go-version-file"),
            (Tool, "architecture"),
            (Free, "check-latest cache cache-dependency-path"),
        ],
    },
    Action {
        names: &["actions/setup-java"],
        inputs: &[
            (Version("java"), "java-version"),
            (File("java"), "java-version-file"),
            (Tool, "distribution java-package architecture set-default"),
            (
                Free,
                "check-latest cache cache-dependency-path show-download-progress",
            ),
        ],
    },
    Action {
        names: &["actions/setup-dotnet"],
        inputs: &[
            (Version("dotnet"), "dotnet-version"),
            (File("dotnet"), "global-json-file"),
            (Tool, "dotnet-quality dotnet-channel workloads architecture"),
            (Free, "cache cache-dependency-path"),
        ],
    },
    Action {
        names: &["dtolnay/rust-toolchain"],
        inputs: &[
            (Version("rustc"), "toolchain"),
            (Tool, "targets target components"),
        ],
    },
    Action {
        names: &["swatinem/rust-cache"],
        inputs: &[(
            Free,
            "prefix-key shared-key key add-job-id-key add-rust-environment-hash-key env-vars workspaces \
             cache-directories cache-targets cache-on-failure cache-all-crates cache-workspace-crates save-if \
             cache-provider cache-bin lookup-only",
        )],
    },
    Action {
        names: &["pnpm/action-setup"],
        inputs: &[
            (Version("pnpm"), "version"),
            (File("pnpm"), "package_json_file"),
            (Tool, "run_install standalone"),
            (Free, "cache cache_dependency_path"),
        ],
    },
    Action {
        names: &["oven-sh/setup-bun"],
        inputs: &[
            (Version("bun"), "bun-version"),
            (File("bun"), "bun-version-file"),
            (Free, "no-cache"),
        ],
    },
    Action {
        names: &["denoland/setup-deno"],
        inputs: &[
            (Version("deno"), "deno-version"),
            (File("deno"), "deno-version-file"),
            (Free, "cache cache-hash"),
        ],
    },
    Action {
        names: &["astral-sh/setup-uv"],
        inputs: &[
            (Version("uv"), "version"),
            (File("uv"), "version-file"),
            (Version("python"), "python-version"),
            (Tool, "activate-environment working-directory"),
            (
                Free,
                "enable-cache cache-dependency-glob restore-cache save-cache cache-suffix cache-local-path \
                 prune-cache ignore-nothing-to-cache ignore-empty-workdir add-problem-matchers",
            ),
        ],
    },
    Action {
        names: &["ruby/setup-ruby"],
        inputs: &[
            (Version("ruby"), "ruby-version"),
            (Tool, "rubygems bundler bundler-cache working-directory"),
            (Free, "cache-version"),
        ],
    },
    Action {
        names: &["shivammathur/setup-php"],
        inputs: &[
            (Version("php"), "php-version"),
            (File("php"), "php-version-file"),
            (Tool, "extensions ini-file ini-values coverage tools"),
        ],
    },
    Action {
        names: &["erlef/setup-beam"],
        inputs: &[
            (
                Tool,
                "otp-version otp-architecture elixir-version gleam-version install-hex install-rebar version-type",
            ),
            (File("elixir"), "version-file"),
            (Free, "disable_problem_matchers"),
        ],
    },
    Action {
        names: &["extractions/setup-just"],
        inputs: &[(Version("just"), "just-version")],
    },
    Action {
        names: &["gradle/actions/setup-gradle"],
        inputs: &[
            (Version("gradle"), "gradle-version"),
            (
                Free,
                "cache-disabled cache-read-only cache-write-only cache-overwrite-existing cache-cleanup \
                 add-job-summary",
            ),
        ],
    },
    Action {
        names: &["hashicorp/setup-terraform"],
        inputs: &[
            (Version("terraform"), "terraform_version"),
            (Tool, "terraform_wrapper"),
        ],
    },
    Action {
        names: &["bazel-contrib/setup-bazel"],
        inputs: &[
            (Version("bazelisk"), "bazelisk-version"),
            (Tool, "bazelrc"),
            (
                Free,
                "bazelisk-cache cache-save cache-version disk-cache external-cache repository-cache",
            ),
        ],
    },
    // These two are checks themselves. All that they say is in the hash of their step.
    Action {
        names: &["golangci/golangci-lint-action"],
        inputs: &[
            (Version("golangci-lint"), "version"),
            (
                Tool,
                "install-mode working-directory verify only-new-issues args",
            ),
            (
                Free,
                "skip-cache skip-save-cache problem-matchers cache-invalidation-interval",
            ),
        ],
    },
    Action {
        names: &["pre-commit/action"],
        inputs: &[(Tool, "extra_args")],
    },
];

/// A version that a job asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    /// The program that has it, as it is called on a computer.
    pub program: &'static str,
    /// As the file says it, such as `node-version 20`.
    pub asked: String,
}

/// What an action does to the computer of its job.
#[derive(Debug, Default)]
pub(super) struct Prepares {
    /// For the hash: the name of the action, and each input that matters.
    pub tools: Vec<String>,
    pub versions: Vec<Version>,
    /// The files that it reads.
    pub reads: Vec<String>,
}

/// The first thing at the top of the file `raw` that preci doesn't understand.
pub(super) fn workflow(raw: &Value) -> Option<String> {
    keys(raw, WORKFLOW, "").map(|why| format!("{why}, at the top of the file"))
}

/// The first key of the job `raw` that preci doesn't understand. Its steps are asked about with
/// [`step`].
pub(super) fn job(raw: &Value) -> Option<String> {
    keys(raw, JOB, "")
}

/// The first key of the step `raw` that preci doesn't understand. `name`: what people call it.
pub(super) fn step(raw: &Value, name: &str) -> Option<String> {
    keys(raw, STEP, "").map(|why| format!("{why}, in the step `{name}`"))
}

fn unknown(key: &str) -> Option<String> {
    Some(format!("preci doesn't know the key `{key}`"))
}

fn only_github(key: &str) -> Option<String> {
    Some(format!("`{key}` has a value that only GitHub can work out"))
}

fn unread(key: &str) -> Option<String> {
    Some(format!("preci can't read the value of `{key}`"))
}

fn keys(value: &Value, known: &[(&str, Rule)], before: &str) -> Option<String> {
    let map = match value {
        Value::Null => return None,
        Value::Mapping(map) => map,
        _ => return unread(before.trim_end_matches('.')),
    };
    map.iter().find_map(|(key, value)| {
        let key = plain(key).unwrap_or_else(|| "?".into());
        let path = format!("{before}{key}");
        match known.iter().find(|(name, _)| *name == key) {
            Some((_, rule)) => check(value, rule, &path),
            None => unknown(&path),
        }
    })
}

fn check(value: &Value, rule: &Rule, path: &str) -> Option<String> {
    match rule {
        Any | Elsewhere => None,
        Plain => match plain(value) {
            Some(text) if text.contains("${{") => only_github(path),
            None if !value.is_null() => unread(path),
            _ => None,
        },
        Env => match value {
            Value::Null => None,
            Value::Mapping(map) => map.iter().find_map(|(name, value)| {
                let name = plain(name).unwrap_or_else(|| "?".into());
                let path = format!("{path}.{name}");
                match plain(value) {
                    Some(text) if text.contains("${{") => only_github(&path),
                    Some(_) => None,
                    // GitHub sets it to nothing, which isn't the same as not setting it.
                    None => unread(&path),
                }
            }),
            // `env: ${{ fromJSON(…) }}`
            _ => only_github(path),
        },
        Map(known) => keys(value, known, &format!("{path}.")),
        TextOr(known) => match value {
            Value::String(_) => None,
            _ => keys(value, known, &format!("{path}.")),
        },
        Rights => match value {
            Value::Null => None,
            Value::String(all) if all == "read-all" || all == "write-all" => None,
            Value::Mapping(map) => map.iter().find_map(|(right, value)| {
                let right = plain(right).unwrap_or_else(|| "?".into());
                let path = format!("{path}.{right}");
                if !RIGHTS.contains(&right.as_str()) {
                    return unknown(&path);
                }
                let known = matches!(value.as_str(), Some("read" | "write" | "none"));
                if known { None } else { unread(&path) }
            }),
            _ => unread(path),
        },
        Events => events_of(Some(value)).iter().find_map(|(event, filter)| {
            let path = format!("{path}.{event}");
            let Some((_, filters)) = EVENTS.iter().find(|(name, _)| name == event) else {
                return unknown(&path);
            };
            // `schedule` has a list of them.
            let all: Vec<&Value> = match filter {
                None | Some(Value::Null) => vec![],
                Some(Value::Sequence(list)) => list.iter().collect(),
                Some(one) => vec![one],
            };
            all.into_iter().find_map(|filter| {
                let Value::Mapping(map) = filter else {
                    return unread(&path);
                };
                let names = map.keys().map(|k| plain(k).unwrap_or_else(|| "?".into()));
                names
                    .into_iter()
                    .find(|name| !filters.contains(&name.as_str()))
                    .and_then(|name| unknown(&format!("{path}.{name}")))
            })
        }),
    }
}

/// `uses` with the inputs `with` and the variables `env`. `Err`: what preci doesn't understand about
/// it.
pub(super) fn action(
    uses: &str,
    with: &Value,
    env: &BTreeMap<String, String>,
) -> Result<Prepares, String> {
    let (name, at) = uses.split_once('@').unwrap_or((uses, ""));
    let name = name.to_lowercase();
    let known = ACTIONS.iter().find(|a| a.names.contains(&name.as_str()));
    let Some(known) = known else {
        return Err(format!("preci doesn't know what `{uses}` does"));
    };
    let mut out = Prepares::default();
    let mut tools: BTreeMap<String, String> = BTreeMap::new();
    let mut matters = known.inputs.iter().any(|(rule, _)| !matches!(rule, Free));
    let given = match with {
        Value::Null => None,
        Value::Mapping(map) => Some(map),
        _ => return Err(format!("preci can't read the `with:` of `{uses}`")),
    };
    for (key, value) in given.into_iter().flatten() {
        // GitHub takes them in any case.
        let key = plain(key).unwrap_or_else(|| "?".into()).to_lowercase();
        let rule = known
            .inputs
            .iter()
            .find(|(_, names)| names.split_whitespace().any(|n| n == key));
        let Some((rule, _)) = rule else {
            return Err(format!(
                "`{uses}` has the input `{key}`, and preci can't tell what that changes"
            ));
        };
        if matches!(rule, Free) {
            continue;
        }
        let value = match value {
            Value::Null => String::new(),
            value => plain(value)
                .ok_or_else(|| format!("preci can't read the input `{key}` of `{uses}`"))?,
        };
        let value = worked_out(&value, env).ok_or_else(|| {
            format!("the input `{key}` of `{uses}` has a value that only GitHub can work out")
        })?;
        let shown = value.split_whitespace().collect::<Vec<_>>().join(" ");
        match rule {
            Version(program) => out.versions.push(self::Version {
                program,
                asked: format!("{key} {shown}"),
            }),
            File(program) => {
                out.versions.push(self::Version {
                    program,
                    asked: format!("{key} {shown}"),
                });
                out.reads.push(value.trim_start_matches("./").to_string());
            }
            _ => {}
        }
        out.reads.extend(reads::of_action(&name, &key, &value));
        tools.insert(key, value);
    }
    if name == "dtolnay/rust-toolchain" && !tools.contains_key("toolchain") {
        // Its version is the name of the branch or tag.
        out.versions.push(self::Version {
            program: "rustc",
            asked: format!("rust {at}"),
        });
        tools.insert("@".into(), at.into());
        matters = true;
    }
    if matters {
        out.tools.push(name);
        out.tools
            .extend(tools.iter().map(|(key, value)| format!("{key}={value}")));
    }
    Ok(out)
}

/// `value` with each `${{ env.NAME }}` replaced. `None`: it has something else that only GitHub knows.
fn worked_out(value: &str, env: &BTreeMap<String, String>) -> Option<String> {
    let mut out = String::new();
    let mut rest = value;
    while let Some((before, after)) = rest.split_once("${{") {
        let (inner, after) = after.split_once("}}")?;
        out.push_str(before);
        out.push_str(env.get(inner.trim().strip_prefix("env.")?)?);
        rest = after;
    }
    out.push_str(rest);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inputs_are_worked_out_only_from_the_file() {
        let env = BTreeMap::from([("NODE".to_string(), "20".to_string())]);
        let ask = |with: &str| {
            let with: Value = serde_norway::from_str(with).unwrap();
            action("actions/setup-node@v4", &with, &env)
        };
        let good = ask("{node-version: '${{ env.NODE }}.x', Cache: '${{ x }}'}").unwrap();
        assert_eq!(good.tools, ["actions/setup-node", "node-version=20.x"]);
        assert_eq!(good.versions[0].asked, "node-version 20.x");
        for with in [
            "{node-version: '${{ env.OTHER }}'}",
            "{node-version: '${{ vars.NODE }}'}",
            "{node-version: '${{ env.NODE'}",
            "{node-version: [20]}",
            "{token: x}",
            "[20]",
        ] {
            assert!(ask(with).is_err(), "{with}");
        }
    }

    #[test]
    fn the_checks_of_an_action_are_on_the_list() {
        for (name, ..) in crate::workflows::WRAPPERS {
            assert!(ACTIONS.iter().any(|a| a.names.contains(name)), "{name}");
        }
    }
}
