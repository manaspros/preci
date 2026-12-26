//! Did a check fail because memory or disk space ran out?
//!
//! [`judge`] reads what the system and the tool say. Any test can print such words or end with such
//! a code, so they count only when preci itself has [`measured`] that something ran out. Otherwise
//! they are a hint beside the failure.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use preci_core::report::{Resource, Shortage, size_of};

use crate::machine::{LOW_DISK, Machine};

/// Why preci itself stopped a check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    /// It went over its own `memory`.
    OwnLimit,
    /// The computer was about to stop answering.
    Computer,
}

/// Everything known about a check that failed.
#[derive(Debug, Clone, Default)]
pub struct Evidence {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub stopped: Option<Stopped>,
    /// The kernel killed something for memory while the check ran.
    pub kernel_killed: bool,
    pub own_limit: Option<u64>,
    pub peak: u64,
    /// The most it had used in an earlier run.
    pub usual_peak: Option<u64>,
    /// The least that the computer had left while the check ran, and the computer then.
    pub least: Option<Machine>,
    pub least_disk: Option<u64>,
    /// preci itself could not write the log, because the disk was full.
    pub log_lost: bool,
}

/// Whether preci itself saw that `of` ran out. Only then has a failed check no result, and only
/// then is a pass on the second try a normal one.
pub fn measured(e: &Evidence, of: Resource) -> bool {
    match of {
        Resource::Memory => {
            e.stopped.is_some()
                || e.least.is_some_and(|m| m.available < m.low())
                || e.own_limit.is_some_and(|limit| e.peak >= limit)
        }
        Resource::Disk => e.log_lost || e.least_disk.is_some_and(|free| free < LOW_DISK),
        Resource::Time => false,
    }
}

/// What a tool prints when it gets no more memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Said {
    Memory(&'static str),
    /// The limit of one JavaScript process, which has nothing to do with the computer.
    JsHeap,
    Disk,
}

const SIGKILL: i32 = 9;

/// Exit codes of Windows that mean that there is no memory: STATUS_NO_MEMORY,
/// STATUS_COMMITMENT_LIMIT and STATUS_INSUFFICIENT_RESOURCES.
const WINDOWS_CODES: [u32; 3] = [0xC000_0017, 0xC000_012D, 0xC000_009A];

/// Whether a line says that no further process or thread could be started (`EAGAIN`).
fn says_no_more_processes(line: &str) -> bool {
    line.contains("Cannot fork")
        || (line.contains("fork") && line.contains("Resource temporarily unavailable"))
        || line.contains("Resource temporarily unavailable (os error 11)")
        || (line.contains("spawn") && line.contains("EAGAIN"))
}

/// A line of output that only a failed allocation prints.
pub fn said(line: &str) -> Option<Said> {
    let has = |words: &str| line.contains(words);
    let starts = |words: &str| line.trim_start().starts_with(words);
    if has("JavaScript heap out of memory") || has("ERR_WORKER_OUT_OF_MEMORY") {
        return Some(Said::JsHeap);
    }
    // ENOSPC is also what Linux says when there are too many file watchers.
    if (has("No space left on device") || has("(os error 112)") || has("ENOSPC: no space left"))
        && !has("watch")
    {
        return Some(Said::Disk);
    }
    if has("There is not enough space on the disk") {
        return Some(Said::Disk);
    }
    let who = if starts("memory allocation of ") && has(" bytes failed") {
        "Rust"
    } else if has("LLVM ERROR: out of memory") || has("rustc-LLVM ERROR: out of memory") {
        "LLVM"
    } else if has("fatal error LNK1102") || has("LNK1102: out of memory") {
        "the linker"
    } else if has("fatal error C1060") || has("fatal error C1002") {
        "the C compiler"
    } else if (has("ld: ") || has("ld.lld: ") || has("collect2: "))
        && (has("memory exhausted")
            || has("Cannot allocate memory")
            || has("ld terminated with signal 9"))
    {
        "the linker"
    } else if has("virtual memory exhausted") {
        "the C compiler"
    } else if has("java.lang.OutOfMemoryError") || has("insufficient memory for the Java Runtime") {
        "Java"
    } else if starts("fatal error: runtime: out of memory")
        || starts("runtime: out of memory")
        || starts("fatal error: out of memory")
    {
        "Go"
    } else if line.trim() == "MemoryError" || starts("MemoryError: ") {
        "Python"
    } else if has("std::bad_alloc") {
        "a C++ program"
    } else if has("(os error 1455)") || has("The paging file is too small") {
        "Windows"
    } else if has("Cannot allocate memory (os error 12)") || has("ENOMEM: not enough memory") {
        "the system"
    } else {
        return None;
    };
    Some(Said::Memory(who))
}

/// So many lines may follow the one about the shortage. More of them mean that the check went on.
const END: usize = 30;
/// So many lines about other problems are kept. With more of them, the check simply failed.
const OTHERS: usize = 50;

/// So much of a log is read, from its end.
const MOST: u64 = 32 << 20;

/// What the output of a check says, line by line.
#[derive(Debug, Default)]
pub struct Heard {
    said: Option<Said>,
    after: usize,
    others: Vec<String>,
    /// The lines since the last one about processes that could not be started.
    since_no_fork: Option<usize>,
}

impl Heard {
    /// The log, and what it could not take because the disk was full.
    pub fn read(log: &Path, lost: &[u8]) -> Heard {
        let mut heard = Heard::default();
        if let Ok(mut file) = File::open(log) {
            let size = file.metadata().map_or(0, |m| m.len());
            let _ = file.seek(SeekFrom::Start(size.saturating_sub(MOST)));
            heard.lines(BufReader::new(file.take(MOST)));
        }
        heard.lines(lost);
        heard
    }

    fn lines(&mut self, from: impl BufRead) {
        for line in from.split(b'\n').map_while(Result::ok) {
            self.line(&String::from_utf8_lossy(&line));
        }
    }

    pub fn line(&mut self, line: &str) {
        let line = without_colours(line);
        let line = line.trim_end();
        if line.is_empty() {
            return;
        }
        if says_no_more_processes(line) {
            self.since_no_fork = Some(0);
        } else if let Some(since) = &mut self.since_no_fork {
            *since += 1;
        }
        if let Some(said) = said(line) {
            // A cache that could not be written, and the check went on.
            if !words(line).any(|w| matches!(w.to_lowercase().as_str(), "warn" | "warning")) {
                self.said = Some(said);
                self.after = 0;
            }
            return;
        }
        let trace = line.starts_with(char::is_whitespace)
            || line.starts_with("goroutine ")
            || line.contains("(0x");
        if !trace {
            self.after += 1;
        }
        if self.others.len() <= OTHERS && tells_of_a_problem(line) {
            self.others.push(line.to_string());
        }
    }

    /// The output ends with words that a process or a thread could not be started.
    pub fn no_more_processes(&self) -> bool {
        self.since_no_fork.is_some_and(|since| since <= END)
    }

    /// The shortage with which the output ends.
    pub fn at_the_end(&self) -> Option<Said> {
        self.said.filter(|_| self.after <= END)
    }

    /// Whether there is a problem that the shortage doesn't explain. `for_lack`: names of tests
    /// that are known to have failed for it. In doubt this is true: then it is a failure.
    pub fn tells_of_more(&self, for_lack: &[String]) -> bool {
        let explained = |line: &String| for_lack.iter().any(|name| line.contains(name.as_str()));
        self.others.len() > OTHERS || !self.others.iter().all(explained)
    }
}

fn without_colours(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find("\u{1b}[") {
        out.push_str(&rest[..at]);
        let code = &rest[at + 2..];
        let end = code.find(|c: char| c.is_ascii_alphabetic());
        rest = end.map_or("", |end| &code[end + 1..]);
    }
    out.push_str(rest);
    out
}

fn words(line: &str) -> impl Iterator<Item = &str> {
    line.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
}

/// Whether a line reports a problem of its own: not one that only follows from another, and not
/// the count at the end of a test run.
fn tells_of_a_problem(line: &str) -> bool {
    let text = line.trim_start();
    let lower = text.to_lowercase();
    // `TypeError`, `java.io.IOException`: a real one, whatever else the line says.
    let named = |w: &str| {
        w.starts_with(char::is_uppercase)
            && w.contains(char::is_lowercase)
            && !matches!(w, "Error" | "Exception" | "Werror")
            && (w.ends_with("Error") || w.ends_with("Exception"))
    };
    if words(text).any(named) {
        return true;
    }
    const FINE: [&str; 11] = [
        "ok ",
        "✓",
        "✔",
        "√",
        "pass ",
        "compiling ",
        "checking ",
        "downloading ",
        "downloaded ",
        "installing ",
        "0 errors",
    ];
    if FINE.iter().any(|f| lower.starts_with(f))
        || (lower.starts_with("test ") && lower.ends_with(" ok"))
    {
        return false;
    }
    const COUNTS: [&str; 5] = ["==", "tests:", "test suites:", "test result:", "failures:"];
    const FOLLOWS: [&str; 26] = [
        "could not compile",
        "linking with",
        "linker command failed",
        "ld returned",
        "aborting due to",
        "build failed",
        "build stopped",
        "test failed, to rerun",
        "tests failed, to rerun",
        "process didn't exit successfully",
        "terminate called",
        "allocation failure",
        "core dumped",
        "for more information about this error",
        "some errors have detailed",
        "failed to execute goal",
        "command failed",
        "elifecycle",
        "npm err!",
        "npm error",
        "make: ***",
        "make[",
        "failed with exit code",
        "exited with code",
        "failed with exit status",
        "traceback (most recent call last)",
    ];
    if COUNTS.iter().any(|c| lower.starts_with(c)) || FOLLOWS.iter().any(|f| lower.contains(f)) {
        return false;
    }
    if text.contains(['✗', '✕', '✖']) || lower.contains("cannot find") {
        return true;
    }
    let mut none = false;
    for word in words(&lower) {
        let problem = matches!(
            word,
            "error"
                | "errors"
                | "failed"
                | "failure"
                | "failures"
                | "fail"
                | "fatal"
                | "panicked"
                | "exception"
                | "uncaught"
                | "undefined"
                | "unresolved"
        );
        // `0 errors`, `no failures`.
        if problem && !none {
            return true;
        }
        none = matches!(word, "0" | "no");
    }
    false
}

/// A check that suddenly needs far more than before is the change's fault, not the computer's.
fn since_before(e: &Evidence) -> Option<String> {
    let usual = e.usual_peak.filter(|usual| {
        e.peak > usual.saturating_mul(2) && e.peak > usual.saturating_add(1 << 30)
    })?;
    let usual = size_of(usual);
    Some(format!(
        ", and {usual} before, so the change may be the reason"
    ))
}

/// What to say when Node.js ended at its heap, and the try with a larger one ran out of memory too.
/// `None`: the second try went over the `memory` of the check, and its own reason stands.
pub(crate) fn never_fits(e: &Evidence) -> Option<String> {
    let own = e.stopped == Some(Stopped::OwnLimit)
        || e.own_limit.is_some_and(|limit| e.peak >= limit / 10 * 9);
    (!own).then(|| {
        format!(
            "Node.js reached the memory limit of one process, and {}. It used up to {}{}",
            Shortage::NEVER_FITS,
            size_of(e.peak),
            since_before(e).unwrap_or_default()
        )
    })
}

/// `None`: an ordinary failure, as far as anyone can tell.
pub fn judge(e: &Evidence, said: Option<Said>) -> Option<Shortage> {
    let shortage = |of, proven, computer, why: String| {
        Some(Shortage {
            of,
            proven,
            computer,
            why,
            running: Vec::new(),
        })
    };
    let used = match e.peak {
        0 => String::new(),
        peak => format!(" It used up to {}", size_of(peak)),
    };

    let change = since_before(e);
    let grew = change.is_some();
    let low = e
        .least
        .is_some_and(|m| m.available < m.low() && !m.own_limit);
    // With a limit of its own, an allocation fails for that limit, however little is left.
    let computer = low && !grew && e.own_limit.is_none();
    let left = match e.least {
        Some(m) => format!("this computer had only {} left", size_of(m.available)),
        None => "this computer had no memory left".to_string(),
    };
    let blame = |start: String| {
        let mut why = match used.as_str() {
            "" => start,
            used => format!("{start}.{used}"),
        };
        if let Some(change) = &change {
            why.push_str(change);
        } else if !computer && let Some(m) = e.least {
            why.push_str(&format!(
                "{}while this computer still had {}",
                if used.is_empty() { ". That was " } else { ", " },
                size_of(m.available)
            ));
        }
        why
    };

    match e.stopped {
        Some(Stopped::Computer) => {
            return shortage(
                Resource::Memory,
                true,
                // Not for its limit: preci has measured that the computer was at its end.
                low && !grew,
                blame(format!("preci stopped it, because {left}")),
            );
        }
        Some(Stopped::OwnLimit) => {
            return shortage(Resource::Memory, true, false, over(e));
        }
        None => {}
    }
    if said == Some(Said::Disk) {
        let short = e.least_disk.is_some_and(|free| free < LOW_DISK);
        let free = e
            .least_disk
            .map_or_else(String::new, |f| format!(", with {} free", size_of(f)));
        return shortage(
            Resource::Disk,
            true,
            short,
            format!("a file could not be written because the disk was full{free}"),
        );
    }
    let near_own_limit = e.own_limit.is_some_and(|l| e.peak >= l / 10 * 9);
    if near_own_limit && (said.is_some() || no_memory_code(e.exit_code)) {
        return shortage(Resource::Memory, true, false, over(e));
    }
    match said {
        Some(Said::JsHeap) => {
            return shortage(
                Resource::Memory,
                true,
                // Its own limit stopped it, whatever the computer had left.
                false,
                blame("Node.js reached the memory limit of one process".into()),
            );
        }
        Some(Said::Memory(who)) => {
            return shortage(
                Resource::Memory,
                true,
                computer,
                blame(match e.own_limit {
                    None => format!("{who} asked for more memory and got none"),
                    Some(limit) => format!(
                        "{who} asked for more memory and got none, with a limit of {} (`memory` in .preci.yml)",
                        size_of(limit)
                    ),
                }),
            );
        }
        Some(Said::Disk) | None => {}
    }
    if no_memory_code(e.exit_code) {
        return shortage(
            Resource::Memory,
            true,
            computer,
            blame("Windows ended it because it got no more memory".into()),
        );
    }
    let killed = e.signal == Some(SIGKILL) || e.exit_code == Some(128 + SIGKILL);
    if killed && e.kernel_killed {
        return shortage(
            Resource::Memory,
            true,
            // The kernel counts for the whole system: it may have been the limit of a container
            // that the check started. So the computer must have been short, too.
            low && !grew,
            blame("the system killed it because memory ran out".into()),
        );
    }
    if killed {
        return shortage(
            Resource::Memory,
            false,
            computer,
            blame("something killed it, perhaps because memory ran out".into()),
        );
    }
    None
}

fn over(e: &Evidence) -> String {
    format!(
        "it needed more than its own limit of {} (`memory` in .preci.yml)",
        size_of(e.own_limit.unwrap_or(0))
    )
}

fn no_memory_code(code: Option<i32>) -> bool {
    cfg!(windows) && code.is_some_and(|c| WINDOWS_CODES.contains(&c.cast_unsigned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;

    fn left(gb_tenths: u64) -> Option<Machine> {
        Some(Machine {
            total: 16 * GB,
            available: gb_tenths * GB / 10,
            room: gb_tenths * GB / 10,
            cores: 8,
            own_limit: false,
        })
    }

    #[test]
    fn the_words_of_each_tool() {
        let memory = [
            "memory allocation of 1048576 bytes failed",
            "rustc-LLVM ERROR: out of memory",
            "LINK : fatal error LNK1102: out of memory",
            "c1xx: fatal error C1060: compiler is out of heap space",
            "/usr/bin/ld: final link failed: memory exhausted",
            "collect2: fatal error: ld terminated with signal 9 [Killed]",
            "Exception in thread \"main\" java.lang.OutOfMemoryError: Java heap space",
            "fatal error: runtime: out of memory",
            "MemoryError",
            "terminate called after throwing an instance of 'std::bad_alloc'",
            "The paging file is too small for this operation to complete. (os error 1455)",
        ];
        for line in memory {
            assert!(matches!(said(line), Some(Said::Memory(_))), "{line}");
        }
        let heap =
            "FATAL ERROR: Reached heap limit Allocation failed - JavaScript heap out of memory";
        assert_eq!(said(heap), Some(Said::JsHeap));
        for line in [
            "error: No space left on device (os error 28)",
            "There is not enough space on the disk. (os error 112)",
            "Error: ENOSPC: no space left on device, write",
        ] {
            assert_eq!(said(line), Some(Said::Disk), "{line}");
        }
        for line in [
            "Error: ENOSPC: System limit for number of file watchers reached, watch '/x'",
            "test handles_out_of_memory ... FAILED",
            "assert raises MemoryError in parse()",
            "error[E0308]: mismatched types",
        ] {
            assert_eq!(said(line), None, "{line}");
        }
    }

    fn heard(lines: &[&str]) -> Heard {
        let mut heard = Heard::default();
        lines.iter().for_each(|line| heard.line(line));
        heard
    }

    #[test]
    fn a_shortage_explains_only_the_end_of_the_output() {
        let noise = ["still working"; END + 1];
        assert_eq!(
            heard(&["MemoryError"]).at_the_end(),
            Some(Said::Memory("Python"))
        );
        assert_eq!(
            heard(&[&["MemoryError"], &noise[..]].concat()).at_the_end(),
            None
        );
        let last = heard(&[&noise[..], &["MemoryError"]].concat());
        assert_eq!(last.at_the_end(), Some(Said::Memory("Python")));
        let trace = ["\tat a.B.c(B.java:1)"; END * 2];
        let java = heard(&[&["java.lang.OutOfMemoryError: Java heap space"], &trace[..]].concat());
        assert_eq!(java.at_the_end(), Some(Said::Memory("Java")));
        assert!(!java.tells_of_more(&[]));
        let warned = heard(&["warning: cache: No space left on device"]);
        assert_eq!(warned.at_the_end(), None);
    }

    #[test]
    fn what_never_fits_keeps_the_hint_at_the_change() {
        let mut e = Evidence {
            peak: 3 * GB,
            usual_peak: Some(GB),
            ..Evidence::default()
        };
        let why = never_fits(&e).unwrap();
        assert!(why.contains(Shortage::NEVER_FITS), "{why}");
        assert!(
            why.contains("before, so the change may be the reason"),
            "{why}"
        );
        e.stopped = Some(Stopped::OwnLimit);
        assert_eq!(never_fits(&e), None);
    }

    #[test]
    fn a_limit_on_processes_is_heard() {
        for line in [
            "sh: 0: Cannot fork",
            "bash: fork: retry: Resource temporarily unavailable",
            "error: could not execute process `rustc -vV` (never executed)\nResource temporarily unavailable (os error 11)",
            "Error: spawn /usr/local/bin/node EAGAIN",
        ] {
            assert!(heard(&[line]).no_more_processes(), "{line}");
        }
        assert!(!heard(&["error: 3 rules are broken"]).no_more_processes());
        // Long before the end it is a line of the tool's own tests, or a lock that was busy.
        let mut lines = vec!["expected error to contain 'Cannot fork'"];
        lines.extend(["test passed"; 40]);
        assert!(!heard(&lines).no_more_processes());
    }

    #[test]
    fn what_the_log_could_not_take_is_heard_too() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("x.log");
        std::fs::write(&log, "error: 3 rules are broken\n").unwrap();
        let heard = Heard::read(&log, b"No space left on device\r\n");
        assert_eq!(heard.at_the_end(), Some(Said::Disk));
        assert!(heard.tells_of_more(&[]));
        let none = Heard::read(&dir.path().join("none.log"), b"");
        assert!(none.at_the_end().is_none() && !none.tells_of_more(&[]));
    }

    #[test]
    fn another_problem_is_told_from_what_follows() {
        for line in [
            "error: 3 rules are broken",
            "\u{1b}[31merror\u{1b}[0m: 3 rules are broken",
            "error[E0308]: mismatched types",
            "x.obj : error LNK2019: unresolved external symbol foo",
            "main.c:3: undefined reference to `foo'",
            "FAILED t.py::test_sum - assert 1 == 2",
            "test adds ... FAILED",
            "Found 3 errors.",
            "AssertionError: npm ERR! was not printed",
            "  ✕ adds (3 ms)",
            "thread 'adds' panicked at src/lib.rs:3:5:",
        ] {
            assert!(heard(&[line]).tells_of_more(&[]), "{line}");
        }
        for line in [
            "error: could not compile `web` (lib)",
            "error: linking with `link.exe` failed: exit code: 1102",
            "collect2: error: ld returned 1 exit status",
            "make: *** [Makefile:3: all] Error 1",
            "npm ERR! Test failed.",
            "terminate called after throwing an instance of 'x'",
            "[12:0x1] 9 ms: Mark-Compact (reduce) allocation failure; scavenge might not succeed",
            "test handles_error ... ok",
            "Compiling error-chain v0.12.4",
            "Found 0 errors",
            "===== 1 failed in 0.12s =====",
            "FAILED t.py::test_save - OSError: No space left on device",
        ] {
            assert!(!heard(&[line]).tells_of_more(&[]), "{line}");
        }
        let test = heard(&["test saves ... FAILED"]);
        assert!(!test.tells_of_more(&["saves".to_string()]));
        assert!(heard(&["error: x"; OTHERS + 2]).tells_of_more(&["error".to_string()]));
    }

    #[test]
    fn only_a_real_shortage_of_the_computer_counts_as_one() {
        let said = Some(Said::Memory("Rust"));
        let short = Evidence {
            least: left(3),
            peak: 9 * GB,
            ..Evidence::default()
        };
        assert!(judge(&short, said).unwrap().computer);
        // Plenty was left: someone set a limit.
        let plenty = Evidence {
            least: left(80),
            ..short.clone()
        };
        let found = judge(&plenty, said).unwrap();
        assert!(found.proven && !found.computer, "{found:?}");
        // The limit of a cgroup that the agent can set itself.
        let mut own = short.clone();
        own.least.as_mut().unwrap().own_limit = true;
        assert!(!judge(&own, said).unwrap().computer);
        // It used 2 GB before this change.
        let grew = Evidence {
            usual_peak: Some(2 * GB),
            ..short.clone()
        };
        let found = judge(&grew, said).unwrap();
        assert!(
            !found.computer && found.why.contains("the change"),
            "{found:?}"
        );
        // One Node process has its own limit.
        assert!(!judge(&short, Some(Said::JsHeap)).unwrap().computer);
    }

    #[test]
    fn a_kill_without_proof_is_a_guess() {
        let killed = Evidence {
            signal: Some(9),
            least: left(80),
            ..Evidence::default()
        };
        let guess = judge(&killed, None).unwrap();
        assert!(!guess.proven && !guess.computer);
        assert_eq!(guess.title(), "was killed, perhaps for memory");
        let sure = Evidence {
            kernel_killed: true,
            ..killed.clone()
        };
        let sure = judge(&sure, None).unwrap();
        assert!(sure.proven && !sure.computer, "8 GB were left");
        let low = Evidence {
            kernel_killed: true,
            least: left(1),
            ..killed
        };
        assert!(judge(&low, None).unwrap().computer);
        let plain = Evidence {
            exit_code: Some(1),
            kernel_killed: true,
            least: left(1),
            ..Evidence::default()
        };
        assert_eq!(judge(&plain, None), None, "a plain failure stays one");
    }

    #[test]
    fn only_what_preci_saw_itself_is_measured() {
        let memory = |e: &Evidence| measured(e, Resource::Memory);
        // What the check says or how it ends is no measurement.
        let mut e = Evidence {
            exit_code: Some(137),
            signal: Some(9),
            kernel_killed: true,
            least: left(80),
            peak: 9 * GB / 10,
            own_limit: Some(GB),
            ..Evidence::default()
        };
        assert!(!memory(&e));
        e.peak = GB;
        assert!(memory(&e), "it reached its own limit");
        for stopped in [Stopped::OwnLimit, Stopped::Computer] {
            let e = Evidence {
                stopped: Some(stopped),
                ..Evidence::default()
            };
            assert!(memory(&e));
        }
        let mut low = Evidence {
            least: left(3),
            least_disk: Some(90 * GB),
            ..Evidence::default()
        };
        assert!(memory(&low) && !measured(&low, Resource::Disk));
        low.log_lost = true;
        assert!(measured(&low, Resource::Disk));
        let full = Evidence {
            least_disk: Some(3 << 20),
            ..Evidence::default()
        };
        assert!(measured(&full, Resource::Disk) && !memory(&full));
    }

    #[test]
    fn a_full_disk_counts_only_when_it_was_full() {
        let full = |mb: u64| Evidence {
            exit_code: Some(1),
            least_disk: Some(mb << 20),
            ..Evidence::default()
        };
        let found = judge(&full(3), Some(Said::Disk)).unwrap();
        assert!(found.computer && found.of == Resource::Disk);
        assert!(!judge(&full(90_000), Some(Said::Disk)).unwrap().computer);
    }

    #[test]
    fn its_own_limit_never_counts_as_the_computer() {
        let e = Evidence {
            stopped: Some(Stopped::OwnLimit),
            own_limit: Some(GB),
            least: left(1),
            ..Evidence::default()
        };
        let found = judge(&e, None).unwrap();
        assert!(!found.computer && found.why.contains("1.0 GB"), "{found:?}");
    }
}
