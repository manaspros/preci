//! One command that somebody typed, under the same protection as a check: it waits until it fits,
//! gets its share of the workers, and is stopped before the computer runs out of memory.
//!
//! Unlike a check it keeps preci's own stdin, stdout and stderr, so its output is not read here.
//! Only what preci measures says that memory ran out, never the command's words. There is no log and
//! no timeout, and nothing is kept but how much memory it needed.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use preci_core::config::CheckDef;
use preci_core::report::{Resource, Shortage, size_of};
use preci_core::starter::{Starter, ignored_signals};

pub use crate::budget::Ends;
use crate::budget::Typed;
use crate::governor::{Governed, Turn};
use crate::process::{self, Outcome, Tree};
use crate::streams::{self, Output};
use crate::trouble::{self, Evidence};
use crate::watch::{Seen, Watcher};

/// Never cut short: whoever started it decides how long it may take.
const NO_LIMIT: Duration = Duration::from_secs(365 * 24 * 60 * 60);
/// How long a killed tree may take to be gone, before it runs again or preci ends.
const TO_END: Duration = Duration::from_secs(10);
const LOOK_FOR_STARTER: Duration = if cfg!(any(windows, target_os = "linux")) {
    Duration::from_secs(1)
} else {
    // It has to start a program there.
    Duration::from_secs(3)
};

pub struct Command {
    /// The program and its arguments, as the shell handed them over, and the folder to run in.
    pub def: CheckDef,
    /// For people: `cargo test`.
    pub name: String,
    /// The root of the repo, or the same folder.
    pub root: PathBuf,
    /// It is known to be a check or a build, so it may run a second time. Anything else can have done
    /// something that must not happen twice.
    pub repeatable: bool,
    /// Nothing waits for a server to end.
    pub ends: Ends,
}

/// How it went.
#[derive(Debug)]
pub enum Ending {
    /// The exit code of the command. `hint` is about a failure while memory was low.
    Exited { code: i32, hint: Option<String> },
    /// As shells number it: 127 for a program that isn't there, 126 for one that can't be run.
    NotStarted { code: i32, why: String },
    /// Nobody can tell how it ended.
    Lost { why: String },
    /// There is no result.
    NoMemory { shortage: Shortage, tries: Tries },
    /// Whoever started preci has ended, so nobody reads the output. There is no result either.
    Abandoned { ran: bool },
}

/// How often a command without a result was started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tries {
    None,
    /// It may have changed something.
    OnlyOne,
    /// A second one would get no input, because the first has read it.
    InputIsRead,
    /// The output of the first is in a file or a pipe, and would mix with that of a second.
    OutputHasBegun,
    Two,
}

/// `tell` gets what there is to say meanwhile, a line at a time.
pub async fn run(command: &Command, by: &Governed, tell: impl Fn(String)) -> Ending {
    let def = &command.def;
    let get = |name: &str| std::env::var(name).ok();
    let mut signals = Signals::listen(ignored_signals(std::process::id()).unwrap_or(0));
    let starter = Starter::find();
    let (input, output) = streams::pipes();
    let typed = Typed {
        ends: command.ends,
        input,
        output,
        shells: starter.shells(),
    };
    let starter = Some(starter).filter(|s| !s.is_let_go());
    let mut turn = Turn::join(by, &command.name, def, &command.root, Some(typed), get);
    let mut tries = Tries::None;
    loop {
        let waiting = turn.wait(def, &command.root, get, &tell);
        let share = tokio::select! {
            share = waiting => match share {
                Ok(share) => share,
                Err(shortage) => return Ending::NoMemory { shortage, tries },
            },
            signal = signals.next() => return exited(128 + signal),
            () = left_alone(starter.as_ref()) => return Ending::Abandoned { ran: false },
        };
        if !share.limits.shown().is_empty() {
            tell(format!(
                "it gets at most {} of {} workers, so that it fits the memory that is left",
                share.workers, share.cores
            ));
        }
        let before = Output::now();
        let started = Instant::now();
        let mut tree = match process::spawn_same(def, &share) {
            Ok(tree) => tree,
            Err(e) => return not_started(def, &e),
        };
        let slot = turn.slot();
        let uses = move |bytes| {
            if let Some(slot) = &slot {
                slot.uses(bytes);
            }
        };
        let (watcher, mut stop) = Watcher::start(tree.meter(), None, command.root.clone(), uses);
        let mut stopped = None;
        let mut watched = true;
        let outcome = loop {
            tokio::select! {
                outcome = tree.wait(NO_LIMIT) => break outcome,
                why = &mut stop, if watched => match why {
                    Ok(why) => {
                        stopped = Some(why);
                        end(&mut tree).await;
                        break Outcome::Stopped;
                    }
                    Err(_) => watched = false,
                },
                signal = signals.next() => pass_on(&tree, signal),
                () = left_alone(starter.as_ref()) => {
                    end(&mut tree).await;
                    return Ending::Abandoned { ran: true };
                }
            }
        };
        let seen = watcher.map(Watcher::finish).unwrap_or_default();
        let (code, signal) = match outcome {
            Outcome::Exited { code, signal, .. } => (code, signal),
            Outcome::WaitFailed(e) => {
                return Ending::Lost {
                    why: format!(
                        "lost track of `{}` ({e}), so there is no result",
                        command.name
                    ),
                };
            }
            Outcome::Stopped | Outcome::TimedOut => (None, None),
        };
        let evidence = Evidence {
            exit_code: code,
            signal,
            stopped,
            kernel_killed: seen.kernel_killed,
            peak: seen.peak,
            usual_peak: turn.usual_peak(),
            least: seen.least,
            ..Evidence::default()
        };
        let shortage = match code {
            Some(0) => None,
            _ => trouble::judge(&evidence, None)
                .filter(|s| trouble::measured(&evidence, s.of) && s.of == Resource::Memory),
        };
        let Some(mut shortage) = shortage else {
            tree.release();
            let code = code.unwrap_or_else(|| 128 + signal.unwrap_or(1));
            let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            turn.learn(code == 0, seen.peak, ms, share.workers);
            let hint = (code != 0).then(|| low(&seen)).flatten();
            return Ending::Exited { code, hint };
        };
        tree.kill();
        shortage.running = seen.programs;
        tries = if !command.repeatable {
            Tries::OnlyOne
        } else if tries != Tries::None {
            Tries::Two
        } else if !streams::input_can_be_read_again() {
            Tries::InputIsRead
        } else if !before.is_untouched() {
            Tries::OutputHasBegun
        } else {
            // Until the second one is over.
            Tries::None
        };
        if tries == Tries::None && turn.again(share.workers, false) {
            tries = Tries::Two;
            tell(format!(
                "not enough memory: {}. It runs once more from the start, alone and with fewer workers",
                shortage.why
            ));
            continue;
        }
        if tries != Tries::Two {
            turn.fewer_next(seen.peak, share.workers);
        }
        return Ending::NoMemory { shortage, tries };
    }
}

fn exited(code: i32) -> Ending {
    Ending::Exited { code, hint: None }
}

/// A hint, because a failure stays a failure as long as nothing shows that memory was the reason.
fn low(seen: &Seen) -> Option<String> {
    let least = seen.least.filter(|m| m.available < m.low())?;
    Some(format!(
        "only {} of memory was left while this ran, which can make a command fail",
        size_of(least.available)
    ))
}

async fn end(tree: &mut Tree) {
    tree.kill();
    let _ = tree.wait(TO_END).await;
}

/// Resolves when a program that this preci was started through has ended.
async fn left_alone(starter: Option<&Starter>) {
    let Some(starter) = starter else {
        return std::future::pending().await;
    };
    loop {
        tokio::time::sleep(LOOK_FOR_STARTER).await;
        if starter.is_gone() {
            return;
        }
    }
}

fn not_started(def: &CheckDef, e: &std::io::Error) -> Ending {
    let program = def.run[0].as_str();
    let dir = def.cwd.as_deref().unwrap_or(Path::new("."));
    if !dir.is_dir() {
        let why = format!("the folder {} does not exist", dir.display());
        return Ending::NotStarted { code: 126, why };
    }
    match e.kind() {
        std::io::ErrorKind::NotFound if program.contains(['/', '\\']) => Ending::NotStarted {
            code: 127,
            why: format!("`{program}` does not exist, or the program that runs it is missing"),
        },
        std::io::ErrorKind::NotFound => Ending::NotStarted {
            code: 127,
            why: format!("`{program}` is not installed or not on your PATH"),
        },
        _ => Ending::NotStarted {
            code: 126,
            why: format!("`{program}` could not be run ({e})"),
        },
    }
}

/// The signals that ask a command to end. preci stays until the command has decided what to do.
struct Signals {
    #[cfg(unix)]
    all: Vec<(i32, tokio::signal::unix::Signal)>,
    #[cfg(windows)]
    ctrl_c: Option<tokio::signal::windows::CtrlC>,
    #[cfg(windows)]
    ctrl_break: Option<tokio::signal::windows::CtrlBreak>,
}

impl Signals {
    /// `ignored`: the signals that this preci was told to ignore, as in the background of a script. A
    /// handler here would undo that for the command. That is why SIGHUP has none at all.
    #[cfg(unix)]
    fn listen(ignored: u128) -> Signals {
        use tokio::signal::unix::{SignalKind, signal};
        let kinds = [
            SignalKind::interrupt(),
            SignalKind::terminate(),
            SignalKind::quit(),
        ];
        let all = kinds
            .into_iter()
            .filter(|kind| ignored >> (kind.as_raw_value() - 1) & 1 == 0);
        let all = all.filter_map(|kind| Some((kind.as_raw_value(), signal(kind).ok()?)));
        Signals { all: all.collect() }
    }

    #[cfg(windows)]
    fn listen(_ignored: u128) -> Signals {
        Signals {
            ctrl_c: tokio::signal::windows::ctrl_c().ok(),
            ctrl_break: tokio::signal::windows::ctrl_break().ok(),
        }
    }

    /// The number of the next signal.
    #[cfg(unix)]
    async fn next(&mut self) -> i32 {
        std::future::poll_fn(|cx| {
            for (number, signal) in &mut self.all {
                if signal.poll_recv(cx).is_ready() {
                    return std::task::Poll::Ready(*number);
                }
            }
            std::task::Poll::Pending
        })
        .await
    }

    #[cfg(windows)]
    async fn next(&mut self) -> i32 {
        const SIGINT: i32 = 2;
        std::future::poll_fn(|cx| {
            let c = self
                .ctrl_c
                .as_mut()
                .is_some_and(|s| s.poll_recv(cx).is_ready());
            let ctrl_break = self.ctrl_break.as_mut();
            if c || ctrl_break.is_some_and(|s| s.poll_recv(cx).is_ready()) {
                return std::task::Poll::Ready(SIGINT);
            }
            std::task::Poll::Pending
        })
        .await
    }
}

#[cfg(unix)]
fn pass_on(tree: &Tree, signal: i32) {
    tree.signal(signal);
}

/// The console has told every program in it already.
#[cfg(windows)]
fn pass_on(_tree: &Tree, _signal: i32) {}
