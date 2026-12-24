//! The steps of a job as they run here: with the values that the file itself gives, such as those of
//! the matrix.

use std::collections::{BTreeMap, BTreeSet};

use serde_norway::{Mapping, Value};

use super::{Job, Step, stringify_env};
use crate::condition::{Facts, Runs, runs};
use crate::verdict;

/// More legs than this are only looked at up to here.
const MOST_LEGS: usize = 256;
/// More commands than this from one step are parts of something bigger.
const MOST_COMMANDS: usize = 8;

/// A step that runs here, or may.
pub(super) struct Planned {
    pub step: Step,
    /// The condition that decides, if only GitHub can.
    pub condition: Option<String>,
}

/// `inputs`: what the workflow is called with. `env`: the variables around the steps.
pub(super) fn steps(
    job: &Job,
    inputs: Option<&BTreeMap<String, String>>,
    env: &BTreeMap<String, String>,
    dir: Option<&String>,
) -> Vec<Planned> {
    let (legs, elsewhere) = legs(job.strategy.as_ref().and_then(|s| s.get("matrix")));
    let facts = |leg: Option<BTreeMap<String, String>>| Facts {
        matrix: leg,
        inputs: inputs.cloned(),
    };
    let known: Vec<Facts> = match legs.is_empty() {
        true => vec![facts(None)],
        false => legs.into_iter().map(|l| facts(Some(l))).collect(),
    };
    let elsewhere: Vec<Facts> = elsewhere.into_iter().map(|l| facts(Some(l))).collect();

    let mut out = vec![];
    for step in &job.steps {
        let answer = |facts: &Facts| runs(step.condition.as_ref(), facts);
        let on: Vec<&Facts> = known.iter().filter(|f| answer(f) == Runs::Yes).collect();
        let may = known
            .iter()
            .chain(&elsewhere)
            .any(|f| answer(f) != Runs::No);
        if on.is_empty() && !may {
            continue;
        }
        let condition = on.is_empty().then(|| {
            let text = step.condition.as_ref().and_then(Value::as_str);
            text.unwrap_or("if:").to_string()
        });
        // Which leg it would be doesn't matter to a step that doesn't run.
        let on = if on.is_empty() { vec![&known[0]] } else { on };
        let mut step = step.clone();
        step.working_directory = step.working_directory.or_else(|| dir.cloned());
        let steps = filled(&step, &on, env);
        out.extend(steps.into_iter().map(|step| Planned {
            step,
            condition: condition.clone(),
        }));
    }
    out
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
    let key = |s: &Step| (s.run.clone(), s.working_directory.clone());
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
                .any(|facts| with(facts).env.get(name) != Some(value));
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
    let commands = differing.iter().all(|name| {
        legs.iter().all(|facts| {
            let value = value(facts, name).unwrap_or_default();
            value.starts_with(|c: char| c.is_ascii_alphabetic() || c == '.')
                && !verdict::names_a_release(&value)
        })
    });
    match commands && all.len() <= MOST_COMMANDS {
        true => all,
        false => vec![step.clone()],
    }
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
                match all.iter().any(fits) {
                    true => {
                        for leg in all.iter_mut().filter(|leg| fits(leg)) {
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
