//! The steps of a job as they run here: with the values that the file itself gives, such as those of
//! the matrix, and with the steps of the repo's own actions.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Deserialize;
use serde_norway::{Mapping, Value};

use super::{Job, Outer, Step, defaults, stringify_env};
use crate::condition::{Facts, Runs, runs};
use crate::verdict;

/// More legs than this are only looked at up to here.
const MOST_LEGS: usize = 256;
/// More commands than this from one step are parts of something bigger.
const MOST_COMMANDS: usize = 8;
/// How deep actions of the repo can call each other.
const MOST_ACTIONS: usize = 4;

/// A step that runs here, or may.
pub(super) struct Planned {
    pub step: Step,
    /// The condition that decides, if only GitHub can.
    pub condition: Option<String>,
}

pub(super) fn steps(root: &Path, job: &Job, outer: &Outer) -> Vec<Planned> {
    let (legs, elsewhere) = legs(job.strategy.as_ref().and_then(|s| s.get("matrix")));
    let facts = |leg: Option<BTreeMap<String, String>>| Facts {
        matrix: leg,
        inputs: outer.inputs.clone(),
    };
    let known: Vec<Facts> = match legs.is_empty() {
        true => vec![facts(None)],
        false => legs.into_iter().map(|l| facts(Some(l))).collect(),
    };
    let elsewhere: Vec<Facts> = elsewhere.into_iter().map(|l| facts(Some(l))).collect();

    let known = Known {
        here: known,
        elsewhere,
    };
    planned(root, &job.steps, &known, outer, MOST_ACTIONS)
}

/// What the steps can know, in each leg of the matrix.
struct Known {
    here: Vec<Facts>,
    /// The legs for another system.
    elsewhere: Vec<Facts>,
}

fn planned(root: &Path, steps: &[Step], known: &Known, outer: &Outer, deep: usize) -> Vec<Planned> {
    let mut out = vec![];
    for step in steps {
        let answer = |facts: &Facts| runs(step.condition.as_ref(), facts);
        let on = known.here.iter().filter(|f| answer(f) == Runs::Yes);
        let on: Vec<&Facts> = on.collect();
        let mut all = known.here.iter().chain(&known.elsewhere);
        if !all.any(|f| answer(f) != Runs::No) {
            continue;
        }
        let condition = on.is_empty().then(|| {
            let text = step.condition.as_ref().and_then(Value::as_str);
            text.unwrap_or("if:").to_string()
        });
        // Which leg it would be doesn't matter to a step that doesn't run.
        let on = match on.is_empty() {
            true => vec![&known.here[0]],
            false => on,
        };
        let mut step = step.clone();
        step.working_directory = step.working_directory.or_else(|| outer.dir.clone());
        let others: Vec<&Facts> = known
            .elsewhere
            .iter()
            .filter(|f| answer(f) != Runs::No)
            .collect();
        let mut here = filled(&step, &on, &outer.env);
        if condition.is_none() && other_commands(&step, &here, &on, &others, &outer.env) {
            here.push(step.clone());
        }
        for step in here {
            let Some((steps, inputs)) = action(root, &step).filter(|_| deep > 0) else {
                out.push(Planned {
                    step,
                    condition: condition.clone(),
                });
                continue;
            };
            let known = Known {
                here: vec![Facts {
                    matrix: None,
                    inputs: Some(inputs),
                }],
                elsewhere: vec![],
            };
            let mut outer = outer.clone();
            outer.env.extend(stringify_env(&step.env));
            // An action starts at the root of the repo.
            outer.dir = None;
            let inner = planned(root, &steps, &known, &outer, deep - 1);
            out.extend(inner.into_iter().map(|p| Planned {
                condition: condition.clone().or(p.condition),
                step: Step {
                    env: step.env.clone().into_iter().chain(p.step.env).collect(),
                    ..p.step
                },
            }));
        }
    }
    out
}

/// The steps of an action of this repo (`uses: ./.github/actions/setup`), and what it is called with.
/// `None` for one that isn't made of steps.
fn action(root: &Path, step: &Step) -> Option<(Vec<Step>, BTreeMap<String, String>)> {
    #[derive(Deserialize)]
    struct Action {
        #[serde(default)]
        inputs: Option<Value>,
        runs: Composite,
    }
    #[derive(Deserialize)]
    struct Composite {
        #[serde(default)]
        steps: Option<Vec<Step>>,
    }
    let folder = step.uses.as_ref()?.strip_prefix("./")?;
    let folder = folder.trim_end_matches('/');
    if folder.split('/').any(|p| p == "..") {
        return None;
    }
    let mut files = ["action.yml", "action.yaml"].into_iter();
    let text = files.find_map(|f| {
        let file = format!("{folder}/{f}");
        crate::read_optional(root, &file).ok().flatten()
    })?;
    let action: Action = serde_norway::from_str(&text).ok()?;
    let mut inputs = defaults(action.inputs.as_ref());
    inputs.extend(stringify_env(&step.with));
    Some((action.runs.steps?, inputs))
}

/// The step with the values of `legs`. Several, when it runs another command in each of them, as
/// `npm run ${{ matrix.task }}` does.
fn filled(step: &Step, legs: &[&Facts], env: &BTreeMap<String, String>) -> Vec<Step> {
    let mut env = env.clone();
    env.extend(stringify_env(&step.env));
    let with = |facts: &Facts| {
        let mut own = step.clone();
        let fill = |text: &Option<String>| text.as_ref().map(|t| fill(t, facts, &env));
        own.run = fill(&step.run);
        own.working_directory = fill(&step.working_directory);
        own.name = fill(&step.name);
        for value in own.env.values_mut().chain(own.with.values_mut()) {
            if let Value::String(text) = value {
                *text = self::fill(text, facts, &env);
            }
        }
        own
    };
    let key = |s: &Step| {
        let with = stringify_env(&s.with);
        (s.run.clone(), s.working_directory.clone(), with)
    };
    let mut all: Vec<Step> = vec![];
    for step in legs.iter().map(|facts| with(facts)) {
        if !all.iter().any(|s| key(s) == key(&step)) {
            all.push(step);
        }
    }
    if let [only] = &mut all[..] {
        only.name.clone_from(&step.name);
        // A variable with another value in each leg has none here.
        for (name, value) in &mut only.env {
            let differs = legs
                .iter()
                .any(|facts| with(facts).env.get(name) != Some(&*value));
            if differs {
                value.clone_from(&step.env[name]);
            }
        }
        return all;
    }

    let used: BTreeSet<&str> = [&step.run, &step.working_directory]
        .into_iter()
        .flatten()
        .flat_map(|text| paths(text))
        .filter_map(|path| path.strip_prefix("matrix."))
        .collect();
    let value = |facts: &Facts, name: &str| facts.value(&format!("matrix.{name}"));
    let differing = used.iter().copied().filter(|name| {
        let first = value(legs[0], name);
        legs.iter().any(|facts| value(facts, name) != first)
    });
    let differing: Vec<&str> = differing.collect();
    // The usual version of a tool that is tried with several.
    if let [name] = differing[..]
        && let Some(stable) = legs
            .iter()
            .find(|f| value(f, name).as_deref() == Some("stable"))
    {
        let name = step.name.clone();
        return vec![Step {
            name,
            ..with(stable)
        }];
    }
    // A version or a part of the tests is a number. Each of the others is a command of its own.
    let mut commands: Vec<Step> = vec![];
    let mut others = false;
    for facts in legs {
        let own = differing
            .iter()
            .all(|name| is_a_command(&value(facts, name).unwrap_or_default()));
        let filled = with(facts);
        match own {
            true if commands.iter().any(|s| key(s) == key(&filled)) => {}
            true => commands.push(filled),
            false => others = true,
        }
    }
    // `task: [test, deploy]`: the same step does both, so nobody can tell what else it does.
    let releases = legs.iter().any(|facts| {
        let mut values = differing.iter().filter_map(|name| value(facts, name));
        values.any(|value| verdict::names_a_release(&value))
    });
    if commands.is_empty() || commands.len() > MOST_COMMANDS || releases {
        return vec![step.clone()];
    }
    commands.extend(others.then(|| step.clone()));
    commands
}

/// Whether a leg of the matrix runs another command than those that are `chosen`. Hosted CI checks
/// more than this computer then, and signoff has to know. The number of a version in a leg for
/// another one makes a command of its own, too: `cargo +1.80 test`.
fn other_commands(
    step: &Step,
    chosen: &[Step],
    here: &[&Facts],
    elsewhere: &[&Facts],
    env: &BTreeMap<String, String>,
) -> bool {
    // A step that still has the name of the value stands for all other legs already.
    let open = |s: &Step| {
        [&s.run, &s.working_directory]
            .into_iter()
            .flatten()
            .any(|t| t.contains("matrix."))
    };
    if step.run.is_none() || chosen.iter().any(open) {
        return false;
    }
    let mut env = env.clone();
    env.extend(stringify_env(&step.env));
    let of = |facts: &Facts| {
        let fill = |text: &Option<String>| text.as_ref().map(|t| fill(t, facts, &env));
        (fill(&step.run), fill(&step.working_directory))
    };
    here.iter().chain(elsewhere).any(|facts| {
        let own = of(facts);
        !chosen
            .iter()
            .any(|s| (&s.run, &s.working_directory) == (&own.0, &own.1))
    })
}

/// `lint` and `test:unit`, but not `3.12`, `py312` or `node-20`.
fn is_a_command(value: &str) -> bool {
    const TOOLS: [&str; 10] = [
        "python", "pypy", "py", "node", "ruby", "php", "java", "jdk", "go", "rust",
    ];
    let lower = value.to_ascii_lowercase();
    let version = TOOLS.iter().any(|tool| {
        let rest = lower.strip_prefix(tool).unwrap_or("");
        let rest = rest.trim_start_matches(['-', '_', '@', ':']);
        rest.starts_with(|c: char| c.is_ascii_digit())
    });
    value.starts_with(|c: char| c.is_ascii_alphabetic() || c == '.') && !version
}

/// The names inside of `${{ }}`.
fn paths(text: &str) -> impl Iterator<Item = &str> {
    text.split("${{")
        .skip(1)
        .filter_map(|t| t.split_once("}}"))
        .map(|(path, _)| path.trim())
}

/// `text` with the values of `matrix.x`, `inputs.x` and `env.x` that the file itself gives.
pub(super) fn fill(text: &str, facts: &Facts, env: &BTreeMap<String, String>) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("${{")
        && let Some((path, behind)) = after.split_once("}}")
    {
        out.push_str(before);
        let name = path.trim();
        let from_env = || {
            let value = env.get(name.strip_prefix("env.")?)?;
            (!value.contains("${{")).then(|| value.clone())
        };
        match facts.value(name).or_else(from_env) {
            Some(value) => out.push_str(&value),
            None => {
                out.push_str("${{");
                out.push_str(path);
                out.push_str("}}");
            }
        }
        rest = behind;
    }
    out + rest
}

type Leg = BTreeMap<String, String>;

/// The legs of a matrix, and apart from them those for another system than most servers have. A
/// matrix that is worked out by another job has none.
fn legs(matrix: Option<&Value>) -> (Vec<Leg>, Vec<Leg>) {
    let Some(Value::Mapping(matrix)) = matrix else {
        return (vec![], vec![]);
    };
    let mut all: Vec<Leg> = vec![];
    let lists = matrix
        .iter()
        .filter_map(|(key, value)| Some((key.as_str()?, value)));
    for (key, values) in lists.filter(|(key, _)| !["include", "exclude"].contains(key)) {
        let Value::Sequence(values) = values else {
            return (vec![], vec![]);
        };
        let before = if all.is_empty() {
            vec![Leg::new()]
        } else {
            all
        };
        let each = before.iter().flat_map(|leg| {
            values.iter().map(move |value| {
                let mut leg = leg.clone();
                put(&mut leg, key, value);
                leg
            })
        });
        all = each.take(MOST_LEGS).collect();
    }
    // Without lists, each `include` is a leg of its own.
    let combined = all.len();
    let base: BTreeSet<String> = all.iter().flat_map(|l| l.keys().cloned()).collect();
    match matrix.get("include") {
        None => {}
        Some(Value::Sequence(more)) => {
            for more in more.iter().filter_map(Value::as_mapping) {
                let more = leg_of(more);
                let fits = |leg: &Leg| {
                    let mut own = more.iter().filter(|(key, _)| base.contains(*key));
                    own.all(|(key, value)| leg.get(key) == Some(value))
                };
                match all[..combined].iter().any(fits) {
                    true => {
                        for leg in all[..combined].iter_mut().filter(|leg| fits(leg)) {
                            leg.extend(more.clone());
                        }
                    }
                    false => all.push(more),
                }
            }
        }
        Some(_) => return (vec![], vec![]),
    }
    // Most jobs run on Linux, and what is written for it is what most projects check with.
    let names = |leg: &Leg, systems: &[&str]| {
        leg.values().any(|value| {
            let value = value.to_ascii_lowercase();
            systems.iter().any(|system| value.contains(system))
        })
    };
    let other = ["windows", "macos", "darwin", "msvc"];
    let (there, here): (Vec<Leg>, Vec<Leg>) = all.into_iter().partition(|l| names(l, &other));
    match here.is_empty() {
        true => (there, vec![]),
        false => (here, there),
    }
}

fn leg_of(map: &Mapping) -> Leg {
    let mut leg = Leg::new();
    for (key, value) in map {
        if let Some(key) = key.as_str() {
            put(&mut leg, key, value);
        }
    }
    leg
}

/// `matrix.os`, and `matrix.job.os` when the value has parts of its own.
fn put(leg: &mut Leg, key: &str, value: &Value) {
    match value {
        Value::String(text) => drop(leg.insert(key.into(), text.clone())),
        Value::Bool(yes) => drop(leg.insert(key.into(), yes.to_string())),
        Value::Number(number) => drop(leg.insert(key.into(), number.to_string())),
        Value::Mapping(map) => {
            for (inner, value) in leg_of(map) {
                leg.insert(format!("{key}.{inner}"), value);
            }
        }
        // Not known as text, and not empty either.
        _ => drop(leg.insert(key.into(), "${{ }}".into())),
    }
}
