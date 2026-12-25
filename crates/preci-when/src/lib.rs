//! `when:` conditions, written in CEL over the changed files, the branch and the repo.
//!
//! The laptop and the server must reach the same answer, so the limits count something in the
//! expression or its input. The time limit is only for a computer that is far too busy. A condition
//! that cannot be answered within them means the check runs: it is never a reason to skip one.

mod cost;
mod regexes;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use cel::common::ast::{EntryExpr, Expr, IdedEntryExpr, IdedExpr};
use cel::{Context, Deadline, Env, ExecutionError, Program, RuntimeOptions, Value};
use preci_core::config::Config;

use regexes::{Built, Problem};

/// The most changed files a condition is asked about. GitHub's compare lists no more.
pub const MAX_FILES: usize = 300;
/// The longest condition, in bytes. It also bounds how deep the parser can be led.
pub const MAX_EXPRESSION_BYTES: usize = 2048;
/// The most bytes of repo, branch and file names together.
pub const MAX_INPUT_BYTES: usize = 128 * 1024;
/// Loop steps in one evaluation, nested loops included. One `exists` over [`MAX_FILES`] takes
/// 300, so thirty of them fit; a loop over the files inside another one does not.
const MAX_ITERATIONS: u64 = 10_000;
/// `+`, `map` and `filter` in one condition. Each can multiply the size of a value. This
/// stops repeated doubling. [`cost`] bounds what a condition can use.
const MAX_GROWTH_STEPS: usize = 10;
/// What the other limits let through takes a small part of this, also in a debug build.
const MAX_TIME: Duration = Duration::from_secs(5);
/// Of the thread that evaluates.
const STACK_BYTES: usize = 8 << 20;

const VARIABLES: [&str; 3] = ["repo", "branch", "files"];
/// CEL's type names read like variables, as in `type(branch) == string`.
const TYPE_NAMES: [&str; 10] = [
    "bool",
    "bytes",
    "double",
    "int",
    "list",
    "map",
    "null_type",
    "string",
    "type",
    "uint",
];

/// Whether the condition asks for nothing but the changed files. Then its answer is about the
/// change, and the same on every branch.
pub fn only_files(text: &str) -> bool {
    // CEL has no other way to spell a name, so a condition without the word doesn't use it.
    When::parse(text).is_ok()
        && text.contains("files")
        && !text.contains("repo")
        && !text.contains("branch")
}

/// What a condition is asked about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub repo: String,
    pub branch: String,
    /// `None` when there are more than [`MAX_FILES`] or the list is unknown.
    pub files: Option<Vec<String>>,
}

/// Why a condition cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct WhenError(String);

/// A parsed condition.
pub struct When(Arc<Condition>);

struct Condition {
    env: Arc<Env>,
    expression: IdedExpr,
    /// `None` when one is invalid or they are too large. Then the check runs.
    regexes: Option<Built>,
}

/// What came of evaluating a condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    No,
    /// Yes, no plain yes or no, or an error.
    Other,
    TooManySteps,
}

impl When {
    /// Parse a condition. When this fails, run the check.
    pub fn parse(text: &str) -> Result<When, WhenError> {
        if text.len() > MAX_EXPRESSION_BYTES {
            return Err(WhenError(format!(
                "is longer than {MAX_EXPRESSION_BYTES} bytes"
            )));
        }
        let mut env = Env::stdlib();
        env.set_options(RuntimeOptions::default().with_max_iterations(MAX_ITERATIONS));
        let program = catch_unwind(AssertUnwindSafe(|| env.compile(text)))
            .map_err(|_| WhenError("does not parse".into()))?
            .map_err(|e| WhenError(format!("does not parse: {e}")))?;
        check_names(&env, &program)?;
        check_shape(program.expression())?;
        let mut expression = program.expression().clone();
        let regexes = match regexes::build(&mut expression) {
            Ok(regexes) => Some(regexes),
            Err(Problem::Unusable) => None,
            Err(Problem::Refused(why)) => return Err(WhenError(why)),
        };
        Ok(When(Arc::new(Condition {
            env: Arc::new(env),
            expression,
            regexes,
        })))
    }

    /// Whether the check should run. Only a plain `false` says no.
    pub fn holds(&self, c: &Change) -> bool {
        self.evaluate(c) != Some(Answer::No)
    }

    /// Whether the iteration limit is why [`When::holds`] said yes. For tests.
    #[doc(hidden)]
    pub fn stopped_by_iteration_limit(&self, c: &Change) -> bool {
        self.evaluate(c) == Some(Answer::TooManySteps)
    }

    /// `None` when the condition was not evaluated, took too long or panicked.
    fn evaluate(&self, c: &Change) -> Option<Answer> {
        let files = c.files.as_ref()?;
        let bytes: usize =
            c.repo.len() + c.branch.len() + files.iter().map(String::len).sum::<usize>();
        if files.len() > MAX_FILES || bytes > MAX_INPUT_BYTES {
            return None;
        }
        // The forge and git may list the same files in different orders.
        let mut files = files.clone();
        files.sort();
        if !cost::fits(&self.0.expression, self.0.regexes.as_ref()?, c, &files) {
            return None;
        }
        let condition = Arc::clone(&self.0);
        let (repo, branch) = (c.repo.clone(), c.branch.clone());
        let until = Instant::now() + MAX_TIME;
        let (send, answer) = mpsc::sync_channel(1);
        // Nobody waits for this thread after the time is up. It ends at its next loop step.
        std::thread::Builder::new()
            .name("preci-when".into())
            .stack_size(STACK_BYTES)
            .spawn(move || {
                let run = || condition.run(repo, branch, files, until);
                // Without an answer, the channel closes.
                if let Ok(answer) = catch_unwind(AssertUnwindSafe(run)) {
                    let _ = send.send(answer);
                }
            })
            .ok()?;
        answer.recv_timeout(MAX_TIME).ok()
    }
}

impl Condition {
    fn run(
        self: &Arc<Self>,
        repo: String,
        branch: String,
        files: Vec<String>,
        until: Instant,
    ) -> Answer {
        let deadline = Deadline::at(until);
        let mut context = Context::with_env(Arc::clone(&self.env));
        context.set_interrupt(&deadline);
        context.add_variable_from_value("repo", repo);
        context.add_variable_from_value("branch", branch);
        context.add_variable_from_value("files", files);
        let condition = Arc::clone(self);
        let matches = move |text: Arc<String>, number: i64| {
            let regex = usize::try_from(number).ok();
            let regex = regex.and_then(|n| condition.regexes.as_ref()?.get(n));
            match regex {
                Some((regex, _)) => Ok(regex.is_match(&text)),
                None => Err(ExecutionError::function_error("matches", "no such regex")),
            }
        };
        if context.add_function(regexes::MATCHES, matches).is_err() {
            return Answer::Other;
        }
        match context.resolve(&self.expression) {
            Ok(Value::Bool(false)) => Answer::No,
            Err(ExecutionError::IterationBudgetExceeded { .. }) => Answer::TooManySteps,
            _ => Answer::Other,
        }
    }
}

/// Every check whose `when` cannot be used. Such a check always runs.
pub fn problems(config: &Config) -> Vec<String> {
    config
        .checks
        .iter()
        .filter_map(|(name, def)| {
            let error = When::parse(def.when.as_deref()?).err()?;
            Some(format!("check `{name}`: its `when` {error}"))
        })
        .collect()
}

fn check_names(env: &Env, program: &Program) -> Result<(), WhenError> {
    let references = program.references();
    let variable = references
        .variables()
        .into_iter()
        .filter(|name| !VARIABLES.contains(name) && !TYPE_NAMES.contains(name));
    // Operators are calls too, and their names start with a symbol.
    let function = references.functions().into_iter().filter(|name| {
        name.starts_with(|c: char| c.is_ascii_alphabetic()) && env.function(name).is_none()
    });
    match variable.chain(function).min() {
        Some(name) => Err(WhenError(format!(
            "uses `{name}`, which is not known; a condition can use `repo`, `branch`, `files` and CEL's own functions"
        ))),
        None => Ok(()),
    }
}

fn check_shape(expression: &IdedExpr) -> Result<(), WhenError> {
    let mut growth = 0;
    let mut matches_in_nested_loop = false;
    walk(expression, 0, &mut growth, &mut matches_in_nested_loop);
    if growth > MAX_GROWTH_STEPS {
        return Err(WhenError(format!(
            "has more than {MAX_GROWTH_STEPS} uses of `+`, `map` and `filter`"
        )));
    }
    if matches_in_nested_loop {
        return Err(WhenError(
            "calls `matches` in a loop inside a loop, which can take too long".into(),
        ));
    }
    Ok(())
}

fn walk(e: &IdedExpr, loops: usize, growth: &mut usize, nested_match: &mut bool) {
    for (child, inner) in children(e) {
        walk(child, loops + usize::from(inner), growth, nested_match);
    }
    match &e.expr {
        Expr::Call(call) => {
            // The `+` a macro writes itself adds to its accumulator, `@result`.
            let by_macro = call
                .args
                .iter()
                .any(|a| matches!(&a.expr, Expr::Ident(name) if name.starts_with('@')));
            if call.func_name == "_+_" && !by_macro {
                *growth += 1;
            }
            if call.func_name == "matches" && loops >= 2 {
                *nested_match = true;
            }
        }
        // `map` and `filter` start from an empty list; `all` and `exists` do not.
        Expr::Comprehension(c) if matches!(c.accu_init.expr, Expr::List(_)) => *growth += 1,
        _ => {}
    }
}

/// The parts of an expression, and whether each is evaluated in every step of its loop.
fn children(e: &IdedExpr) -> Vec<(&IdedExpr, bool)> {
    let once = |e| (e, false);
    match &e.expr {
        Expr::Call(call) => {
            let target = call.target.iter().map(|t| &**t);
            target.chain(&call.args).map(once).collect()
        }
        Expr::Comprehension(c) => vec![
            (&c.iter_range, false),
            (&c.accu_init, false),
            (&c.loop_cond, true),
            (&c.loop_step, true),
            (&c.result, false),
        ],
        Expr::Select(select) => vec![once(&*select.operand)],
        Expr::List(list) => list.elements.iter().map(once).collect(),
        Expr::Map(map) => map.entries.iter().flat_map(parts).map(once).collect(),
        Expr::Struct(s) => s.entries.iter().flat_map(parts).map(once).collect(),
        Expr::Ident(_) | Expr::Literal(_) | Expr::Unspecified => Vec::new(),
    }
}

fn parts(entry: &IdedEntryExpr) -> Vec<&IdedExpr> {
    match &entry.expr {
        EntryExpr::MapEntry(entry) => vec![&entry.key, &entry.value],
        EntryExpr::StructField(field) => vec![&field.value],
    }
}
