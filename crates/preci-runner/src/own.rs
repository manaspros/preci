//! Which processes are a check's own, on Linux and macOS, where no job object holds them.
//!
//! They are those of its process group, those that carry its mark in [`TREE`], those that were seen
//! as its own before, and all that one of these started. The group alone is not enough: pnpm gives
//! a script a group of its own, and whatever calls `setsid` leaves it too. The mark stays with a
//! process whose parent has ended. A program that was there before the check has none of these, such
//! as the daemon of a build tool that a check only talks to.
//!
//! One thing is taken out again: a program that may hold a person's work, with all that it started,
//! unless it is in the check's group. See [`persons`]. In doubt such a program lives.
//!
//! A process is missed that left the group and lost its parent before preci saw it, and has no mark:
//! it emptied its environment, wrote its title over it (as redis does), runs as another user, or is a
//! program of macOS itself, whose environment the system shows nobody.
//!
//! Memory is measured and a stop is done with the same rules, from one list of all processes that the
//! checks of a preci share. What a process is, is read once: of each number with its start time.
//! [`GUARD`] is the rules of a stop in shell, without the memory of what was seen before.

#![cfg_attr(windows, allow(dead_code))]

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::sync::Arc;
#[cfg(unix)]
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// The variable with the marks of the checks that a process belongs to: `:<mark>:`, and in front
/// of it those of the checks around this preci.
pub(crate) const TREE: &str = "PRECI_TREE";

/// How old the shared list may be for a measurement.
const AGE: Duration = if cfg!(target_os = "linux") {
    Duration::from_millis(450)
} else {
    Duration::from_millis(950)
};
/// A stop is over after so many looks in a row with nothing new: a program that hands on to a
/// successor and ends can be between the two at one look.
const EMPTY_LOOKS: usize = 3;
/// No more lines than this in the log for what a stop ended.
const SAID: usize = 20;

#[derive(Debug, Clone)]
pub(crate) struct Own {
    pub group: u32,
    pub mark: String,
}

/// A mark that no other check has: a random number, so that it tells nothing about this computer
/// or this run, and nobody can name the mark of a check that they can't see.
pub(crate) fn new_mark() -> String {
    let random = || RandomState::new().build_hasher().finish();
    format!("{:016x}{:016x}", random(), random())
}

fn is_mark(word: &str) -> bool {
    word.len() == 32 && word.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The value of [`TREE`] for a check. Of what was around preci only marks are passed on: a check
/// must not learn anything else from the variable.
pub(crate) fn value_of_tree(around: &str, mark: &str) -> String {
    let outer = around.split(':').filter(|word| is_mark(word));
    let all = outer.chain([mark]);
    all.map(|mark| format!(":{mark}:")).collect()
}

/// The value of [`TREE`], if `variable` is it.
fn tree_of(variable: &str) -> Option<&str> {
    variable.strip_prefix(TREE)?.strip_prefix('=')
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Row {
    pub id: u32,
    pub parent: u32,
    pub group: u32,
    /// When it started, in whatever unit: a number with another start is another process.
    pub start: u64,
    pub name: String,
    pub tree: Option<Arc<str>>,
    /// It may hold a person's work, see [`persons`].
    pub persons: bool,
    /// Memory in bytes, where the list of the system says it.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub rss: u64,
}

impl Row {
    fn marked(&self, mark: &str) -> bool {
        self.tree
            .as_ref()
            .is_some_and(|tree| tree.split(':').any(|one| one == mark))
    }
}

/// Browsers, editors and the like, by the name of their program.
const APPS: [&str; 28] = [
    "firefox",
    "firefox-bin",
    "firefox-esr",
    "Firefox",
    "chrome",
    "google-chrome",
    "google-chrome-stable",
    "Google Chrome",
    "chromium",
    "chromium-browser",
    "Chromium",
    "brave",
    "brave-browser",
    "Brave Browser",
    "msedge",
    "Microsoft Edge",
    "opera",
    "Opera",
    "vivaldi",
    "vivaldi-bin",
    "Vivaldi",
    "Safari",
    "code",
    "Code",
    "codium",
    "cursor",
    "thunderbird",
    "soffice.bin",
];
/// Words with which a test drives a program: then it is the test's, not a person's.
const DRIVERS: [&str; 10] = [
    "--headless",
    "-headless",
    "--enable-automation",
    "--remote-debugging-pipe",
    "-juggler-pipe",
    "--juggler-pipe",
    "-marionette",
    "--marionette",
    "--test-type",
    "--extensionTestsPath",
];
/// Where test tools keep the browsers that they download. Looked for in the program and in its flags
/// only: a file of that name that an editor opens says nothing.
const TOOL_PATHS: [&str; 3] = ["ms-playwright", "/puppeteer/", "/Cypress/"];
/// A profile that is thrown away, as a part of the command. A debugging port that the system picks is
/// what a driver asks for.
const DRIVEN_PATHS: [&str; 4] = [
    "--user-data-dir=/tmp/",
    "--user-data-dir=/var/folders/",
    "--user-data-dir=/private/var/folders/",
    "--remote-debugging-port=0 ",
];

/// Whether this program may hold a person's work: tabs, a text that isn't saved, containers. Such a
/// program is never ended and not counted, unless it is in the check's group.
///
/// It is one when nothing shows that a test drives it, and it is a browser or an editor, or a
/// desktop opened it (`gio`: it says that it launched this very process), or on macOS it is an app
/// that the system started, as `open` does. A part of such a program follows its parent.
pub(crate) fn persons(program: &str, command: &str, parent: u32, gio: bool, macos: bool) -> bool {
    let command = format!("{command} ");
    let mut words = command.split_whitespace();
    let part = |w: &str| w.starts_with("--type=") || w == "-contentproc";
    let driver = |w: &str| {
        DRIVERS.iter().any(|d| {
            w.strip_prefix(d)
                .is_some_and(|r| r.is_empty() || r.starts_with('='))
        })
    };
    if words.any(|w| part(w) || driver(w))
        || DRIVEN_PATHS.iter().any(|p| command.contains(p))
        || of_test_tool(program, &command)
    {
        return false;
    }
    // The name of an app may hold spaces: in its bundle it is found as a whole.
    let first = command.split(' ').next().unwrap_or_default();
    let name = first.rsplit('/').next().unwrap_or_default();
    APPS.contains(&name)
        || APPS
            .iter()
            .any(|app| command.contains(&format!("/Contents/MacOS/{app} ")))
        || gio
        || (macos && parent == 1 && opened_app(program, &command))
}

/// Whether the process is an app's own program. Without a path, as for an app whose folder was
/// deleted, the command says what runs. And an app's program may be a script: then the program is
/// the shell, and the word after it is the app's.
fn opened_app(program: &str, command: &str) -> bool {
    if program.is_empty() {
        return in_command(command);
    }
    let first = |text: &str| {
        text.split_once(' ')
            .map_or("", |(_, rest)| rest)
            .to_string()
    };
    let rest = command
        .strip_prefix(program)
        .map_or_else(|| first(command), str::to_string);
    in_app(program) || in_command(rest.trim_start())
}

/// [`in_app`] for text of a command line, where the path may be a later argument's: a bundle with a
/// second path or a flag before it is not taken. So a name with ` -` or ` /` is not recognised here.
fn in_command(text: &str) -> bool {
    let before = text
        .split_once(".app/Contents/")
        .map_or("", |(before, _)| before);
    !before.contains(" /") && !before.contains(" -") && in_app(text)
}

fn of_test_tool(program: &str, command: &str) -> bool {
    let tool = |text: &str| TOOL_PATHS.iter().any(|path| text.contains(path));
    // A flag and its value. One after `=` may hold spaces, up to the next path.
    let flag = |text: &str| {
        let word = text.split(' ').next().unwrap_or_default();
        if word.contains('=') {
            tool(text.split(" /").next().unwrap_or_default())
        } else {
            tool(word)
        }
    };
    tool(program) || command.split(" -").skip(1).any(flag)
}

/// Whether the path `program` is an app's own. The first bundle of the path says so. A framework and Xcode's tools have bundles too, in which for example Python runs.
fn in_app(program: &str) -> bool {
    let bundle = program.split_once(".app/Contents/");
    program.starts_with('/')
        && bundle.is_some_and(|(before, after)| {
            !before.contains(".framework/") && !after.starts_with("Developer/")
        })
}

/// The rows of `all` that belong to the check of `group`. `known`: whether a row is the check's by
/// itself, by its mark or because it was seen as such.
fn of_check(all: &[Row], group: u32, known: impl Fn(&Row) -> bool) -> HashSet<u32> {
    let mut children = HashMap::<u32, Vec<&Row>>::new();
    for row in all {
        children.entry(row.parent).or_default().push(row);
    }
    let spread = |mut next: Vec<u32>, barred: &HashSet<u32>| {
        let mut found = HashSet::new();
        while let Some(id) = next.pop() {
            if found.insert(id) {
                let theirs = children.get(&id).into_iter().flatten();
                next.extend(theirs.filter(|r| !barred.contains(&r.id)).map(|r| r.id));
            }
        }
        found
    };
    let of_the_group: HashSet<u32> = all
        .iter()
        .filter(|r| r.group == group)
        .map(|r| r.id)
        .collect();
    let persons = all.iter().filter(|r| r.persons && r.group != group);
    let spared = spread(persons.map(|r| r.id).collect(), &of_the_group);
    let first = all
        .iter()
        .filter(|r| r.group == group || (!spared.contains(&r.id) && known(r)));
    spread(first.map(|r| r.id).collect(), &spared)
}

/// The parent, the process group and the start in `/proc/<pid>/stat`. The name before them may
/// hold spaces and brackets.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn of_stat(stat: &str) -> Option<Row> {
    let (before, after) = stat.rsplit_once(')')?;
    let words: Vec<&str> = after.split_whitespace().collect();
    Some(Row {
        id: before.split_once(' ')?.0.parse().ok()?,
        name: before.split_once('(')?.1.to_string(),
        parent: words.get(1)?.parse().ok()?,
        group: words.get(2)?.parse().ok()?,
        start: words.get(19)?.parse().ok()?,
        ..Row::default()
    })
}

/// What was read about one process, once.
#[derive(Debug, Default)]
struct Read {
    name: String,
    tree: Option<Arc<str>>,
    persons: bool,
    /// The marks of the checks that it was seen as a part of.
    seen_in: Vec<String>,
}

type Reads = HashMap<(u32, u64), Read>;

/// The list that all checks of this preci share.
#[derive(Default)]
struct Shared {
    at: Option<Instant>,
    rows: Vec<Row>,
    reads: Reads,
}

/// The processes of the check now, from a list that is at most `age` old. `all_anew` reads again
/// also what was read before. `None`: the system didn't say.
#[cfg(unix)]
pub(crate) fn members_within(own: &Own, age: Duration, all_anew: bool) -> Option<Vec<Row>> {
    static SHARED: Mutex<Option<Shared>> = Mutex::new(None);
    let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
    let shared = shared.get_or_insert_with(Shared::default);
    if age.is_zero() || all_anew || shared.at.is_none_or(|at| at.elapsed() >= age) {
        shared.at = None;
        shared.rows = list(&mut shared.reads, all_anew)?;
        shared.at = Some(Instant::now());
    }
    let reads = &mut shared.reads;
    let found = of_check(&shared.rows, own.group, |row| {
        let seen = reads.get(&(row.id, row.start));
        row.marked(&own.mark) || seen.is_some_and(|r| r.seen_in.contains(&own.mark))
    });
    let members: Vec<Row> = shared
        .rows
        .iter()
        .filter(|r| found.contains(&r.id))
        .cloned()
        .collect();
    for row in &members {
        if let Some(read) = reads.get_mut(&(row.id, row.start))
            && !read.seen_in.contains(&own.mark)
        {
            read.seen_in.push(own.mark.clone());
        }
    }
    Some(members)
}

/// For measuring.
#[cfg(unix)]
pub(crate) fn members(own: &Own) -> Option<Vec<Row>> {
    members_within(own, AGE, false)
}

/// Fill in what was read of each row before, and return the rows that have to be read.
fn recall(rows: &mut [Row], reads: &Reads, all_anew: bool) -> Vec<usize> {
    let mut new = Vec::new();
    for (at, row) in rows.iter_mut().enumerate() {
        match reads.get(&(row.id, row.start)) {
            // Another name: it has become another program, with another environment.
            Some(read) if !all_anew && read.name == row.name => {
                row.tree.clone_from(&read.tree);
                row.persons = read.persons;
            }
            _ => new.push(at),
        }
    }
    new
}

/// Keep what was read, and forget those that are gone.
fn keep(rows: &[Row], new: &[usize], reads: &mut Reads) {
    let there: HashSet<(u32, u64)> = rows.iter().map(|r| (r.id, r.start)).collect();
    reads.retain(|key, _| there.contains(key));
    for row in new.iter().map(|at| &rows[*at]) {
        let read = reads.entry((row.id, row.start)).or_default();
        read.name.clone_from(&row.name);
        read.tree.clone_from(&row.tree);
        read.persons = row.persons;
    }
}

#[cfg(target_os = "linux")]
fn stats() -> Option<Vec<Row>> {
    let all = std::fs::read_dir("/proc")
        .ok()?
        .flatten()
        .filter_map(|entry| {
            entry.file_name().to_str()?.parse::<u32>().ok()?;
            // Linux cuts a name after 15 bytes, also inside a letter.
            of_stat(&String::from_utf8_lossy(
                &std::fs::read(entry.path().join("stat")).ok()?,
            ))
        });
    Some(all.collect())
}

#[cfg(target_os = "linux")]
fn list(reads: &mut Reads, all_anew: bool) -> Option<Vec<Row>> {
    let mut rows = stats()?;
    let new = recall(&mut rows, reads, all_anew);
    for &at in &new {
        let row = &mut rows[at];
        let file =
            |name: &str| std::fs::read(format!("/proc/{}/{name}", row.id)).unwrap_or_default();
        let environ = file("environ");
        let variables = environ
            .split(|byte| *byte == 0)
            .filter_map(|v| std::str::from_utf8(v).ok());
        let launched = format!("GIO_LAUNCHED_DESKTOP_FILE_PID={}", row.id);
        let (mut tree, mut gio) = (None, false);
        for variable in variables {
            tree = tree.or_else(|| tree_of(variable).map(Arc::from));
            gio |= variable == launched;
        }
        let command = String::from_utf8_lossy(&file("cmdline")).into_owned();
        let program = command.split('\0').next().unwrap_or_default();
        let spaced = command.replace('\0', " ");
        row.persons = persons(program, &spaced, row.parent, gio, false);
        row.tree = tree;
    }
    keep(&rows, &new, reads);
    Some(rows)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn ps(args: &[&str]) -> Option<String> {
    let mut cmd = preci_core::proc::system("ps");
    cmd.args(args).env("LC_ALL", "C");
    crate::machine::told_by(&mut cmd)
}

/// Asked of the system directly: to start `ps` for it costs over 10 ms of a processor each time.
/// The processes of other users are not in the list, as preci can neither measure nor end them.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn stats() -> Option<Vec<Row>> {
    use std::ffi::{CStr, c_int, c_void};
    let one = size_of::<libc::pid_t>();
    // SAFETY: with no buffer, only the number of processes is returned.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    // Room for those that start meanwhile.
    let mut ids: Vec<libc::pid_t> = vec![0; usize::try_from(count).ok()? + 128];
    let room = c_int::try_from(ids.len() * one).ok()?;
    // SAFETY: the buffer is as long as said, and the number of ids written is returned.
    let count = unsafe { libc::proc_listallpids(ids.as_mut_ptr().cast::<c_void>(), room) };
    ids.truncate(usize::try_from(count).ok().filter(|n| *n > 0)?);
    let size = c_int::try_from(size_of::<libc::proc_taskallinfo>()).ok()?;
    let row = |id: libc::pid_t| {
        // SAFETY: a struct of numbers and arrays of bytes, for which zeros are a value.
        let mut info: libc::proc_taskallinfo = unsafe { std::mem::zeroed() };
        let to = std::ptr::from_mut(&mut info).cast::<c_void>();
        // SAFETY: `to` points to `size` bytes that may be written.
        let got = unsafe { libc::proc_pidinfo(id, libc::PROC_PIDTASKALLINFO, 0, to, size) };
        // Less: it is gone, or another user's.
        (got == size).then_some(())?;
        let bsd = &info.pbsd;
        let name: Vec<u8> = bsd.pbi_name.iter().map(|c| c.to_ne_bytes()[0]).collect();
        let short: Vec<u8> = bsd.pbi_comm.iter().map(|c| c.to_ne_bytes()[0]).collect();
        let text = |bytes: &[u8]| {
            let name = CStr::from_bytes_until_nul(bytes).ok()?;
            Some(name.to_string_lossy().into_owned()).filter(|n| !n.is_empty())
        };
        Some(Row {
            id: u32::try_from(id).ok()?,
            parent: bsd.pbi_ppid,
            group: bsd.pbi_pgid,
            start: bsd.pbi_start_tvsec * 1_000_000 + bsd.pbi_start_tvusec,
            name: text(&name).or_else(|| text(&short)).unwrap_or_default(),
            rss: info.ptinfo.pti_resident_size,
            ..Row::default()
        })
    };
    Some(ids.into_iter().filter_map(row).collect())
}

/// The file that the process runs. Empty when the system doesn't say.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn program_of(id: u32) -> String {
    let mut path = [0u8; 4096];
    let Ok(id) = i32::try_from(id) else {
        return String::new();
    };
    // SAFETY: the buffer is as long as said, and the number of bytes written is returned.
    let got = unsafe { libc::proc_pidpath(id, path.as_mut_ptr().cast(), 4096) };
    let got = usize::try_from(got).unwrap_or(0).min(path.len());
    String::from_utf8_lossy(&path[..got]).into_owned()
}

/// Number and the rest of each line.
#[cfg(all(unix, not(target_os = "linux")))]
fn by_number(said: &str) -> HashMap<u32, &str> {
    let lines = said.lines().filter_map(|line| {
        let (id, rest) = line.trim_start().split_once(' ')?;
        Some((id.parse().ok()?, rest.trim_start()))
    });
    lines.collect()
}

#[cfg(all(unix, not(target_os = "linux")))]
fn list(reads: &mut Reads, all_anew: bool) -> Option<Vec<Row>> {
    let mut rows = stats()?;
    let new = recall(&mut rows, reads, all_anew);
    if !new.is_empty() {
        // The environment is behind the command, so the command alone is asked for as well.
        let ids: Vec<String> = new.iter().map(|&at| rows[at].id.to_string()).collect();
        let ids = ids.join(",");
        let which: &[&str] = if all_anew { &["-ax"] } else { &["-p", &ids] };
        let of = |how: &str| ps(&[&[how, "-o", "pid=,command="][..], which].concat());
        let (plain, with_env) = (of("-ww")?, of("-Eww")?);
        let (plain, with_env) = (by_number(&plain), by_number(&with_env));
        for &at in &new {
            let row = &mut rows[at];
            let command = plain.get(&row.id).copied().unwrap_or_default();
            let all = with_env.get(&row.id).copied().unwrap_or_default();
            let env = all.strip_prefix(command).unwrap_or(all);
            row.tree = env.split_whitespace().find_map(tree_of).map(Arc::from);
            row.persons = persons(&program_of(row.id), command, row.parent, false, true);
        }
    }
    keep(&rows, &new, reads);
    Some(rows)
}

/// Kill all of the check's processes (best effort). Returns what to write into the check's log:
/// what was ended outside of its group, or that only the group could be ended.
#[cfg(unix)]
pub(crate) fn end(own: &Own) -> Vec<String> {
    let send = |id: u32, signal: Signal| {
        let id = i32::try_from(id)
            .ok()
            .and_then(rustix::process::Pid::from_raw);
        if let Some(id) = id {
            use rustix::process::Signal as To;
            let to = match signal {
                Signal::Stop => To::STOP,
                Signal::Kill => To::KILL,
                Signal::GoOn => To::CONT,
            };
            let _ = rustix::process::kill_process(id, to);
        }
    };
    let mut first = true;
    let ended = end_with(
        std::process::id(),
        || members_within(own, Duration::ZERO, std::mem::take(&mut first)),
        || stats().map(|all| all.iter().map(|r| (r.id, r.start)).collect()),
        send,
    );
    said(own.group, ended)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Signal {
    Stop,
    Kill,
    GoOn,
}

/// [`end`], with the list and the signals given. Each process is first stopped, and the list is
/// taken again until it has had nothing new [`EMPTY_LOOKS`] times, so that none can start another
/// behind our back. One whose number has another start at the end is a stranger and goes on.
/// `None`: the first look failed.
fn end_with(
    me: u32,
    mut look: impl FnMut() -> Option<Vec<Row>>,
    starts: impl FnOnce() -> Option<HashMap<u32, u64>>,
    mut send: impl FnMut(u32, Signal),
) -> Option<Vec<Row>> {
    let mut held: Vec<Row> = Vec::new();
    let mut empty = 0;
    let mut looked = false;
    for _ in 0..40 {
        let Some(found) = look() else { break };
        looked = true;
        let held_already = |row: &Row| held.iter().any(|h| (h.id, h.start) == (row.id, row.start));
        let new: Vec<Row> = found
            .into_iter()
            .filter(|row| row.id != me && !held_already(row))
            .collect();
        if new.is_empty() {
            empty += 1;
            if empty == EMPTY_LOOKS {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        empty = 0;
        for row in new {
            send(row.id, Signal::Stop);
            held.push(row);
        }
    }
    let now = starts();
    held.retain(|row| {
        let same = now
            .as_ref()
            .is_none_or(|now| now.get(&row.id) == Some(&row.start));
        send(row.id, if same { Signal::Kill } else { Signal::GoOn });
        same
    });
    looked.then_some(held)
}

fn said(group: u32, ended: Option<Vec<Row>>) -> Vec<String> {
    let Some(ended) = ended else {
        let only = "preci could not list the processes, so it ended only the check's process group";
        return vec![only.to_string()];
    };
    let outside: Vec<&Row> = ended.iter().filter(|r| r.group != group).collect();
    let mut lines: Vec<String> = outside
        .iter()
        .take(SAID)
        .map(|r| {
            format!(
                "preci also ended {} (pid {}), which this check started",
                r.name, r.id
            )
        })
        .collect();
    if outside.len() > SAID {
        let more = outside.len() - SAID;
        lines.push(format!(
            "preci also ended {more} more, which this check started"
        ));
    }
    lines
}

/// The same when preci is killed and can't do it itself. `$1` is the group, `$2` the mark. It reads
/// from a pipe which only preci holds: a line means that all is well, and the end of the pipe that
/// preci is gone.
pub(crate) const GUARD: &str = r#"read -r line && exit 0
group=$1 mark=":$2:" PATH=$PATH:/bin:/usr/bin
table() {
  if [ -r /proc/self/stat ]; then
    for file in /proc/[0-9]*/stat; do
      s=
      read -r s 2>/dev/null <"$file"
      id=${s%% *}
      set -- ${s##*") "}
      [ -z "$s" ] || echo "p $id $2 $3"
    done
    grep -l -a -F -e "$mark" /proc/[0-9]*/environ 2>/dev/null |
      while IFS=/ read -r _ _ id _; do echo "m $id"; done
  else
    ps -axEww -o pid=,ppid=,pgid=,command= | awk -v mark="$mark" '{
      print "p", $1, $2, $3
      for (i = 4; i <= NF; i++) if (index($i, "PRECI_TREE=") == 1 && index($i, mark)) print "m", $1
    }'
  fi
}
own() {
  table | awk -v group="$group" -v spared="$spared" '
    BEGIN { n = split(spared, one, " "); for (i = 1; i <= n; i++) out[one[i]] = 1 }
    $1 == "m" { mark[$2] = 1; next }
    { parent[$2] = $3; if ($4 == group) ours[$2] = 1 }
    END {
      do {
        more = 0
        for (id in parent) if (!(id in out) && !(id in ours) && (parent[id] in out)) { out[id] = 1; more = 1 }
      } while (more)
      for (id in mark) if (!(id in out)) found[id] = 1
      for (id in ours) found[id] = 1
      do {
        more = 0
        for (id in parent) if (!(id in found) && !(id in out) && (parent[id] in found)) { found[id] = 1; more = 1 }
      } while (more)
      for (id in found) print id, (id in ours) ? 1 : 0
      for (id in mark) if (!(id in found)) print id, 2
      for (id in out) if (!(id in found) && !(id in mark)) print id, 2
    }'
}
# On macOS `ps` is asked once for all new numbers: one run each took seconds for some hundred.
look_up() {
  [ -r /proc/self/stat ] && return
  all=$(echo $1 | tr ' ' ',')
  while read -r id ppid command; do
    case $id in '' | *[!0-9]*) continue ;; esac
    eval "ppid_$id=\$ppid command_$id=\"\$command \""
  done <<EOF
$(ps -ww -o pid=,ppid=,command= -p "$all" 2>/dev/null)
EOF
  while read -r id program; do
    case $id in '' | *[!0-9]*) continue ;; esac
    eval "program_$id=\$program"
  done <<EOF
$(ps -ww -o pid=,comm= -p "$all" 2>/dev/null)
EOF
}
# Whether a process may hold the work of a person, as `persons` in preci says.
persons() {
  if [ -r /proc/self/stat ]; then
    command=$(tr '\0' ' ' 2>/dev/null <"/proc/$1/cmdline")
    program=$(tr '\0' '\n' 2>/dev/null <"/proc/$1/cmdline" | head -n 1)
  else
    eval "command=\${command_$1-} program=\${program_$1-} ppid=\${ppid_$1-}"
  fi
  case " $command " in
    *" --type="* | *" -contentproc "*) return 1 ;;
    *" --headless "* | *" --headless="* | *" -headless "* | *" --enable-automation "*) return 1 ;;
    *" --remote-debugging-pipe "* | *" -juggler-pipe "* | *" --juggler-pipe "*) return 1 ;;
    *" -marionette "* | *" --marionette "* | *" --test-type "* | *" --test-type="*) return 1 ;;
    *" --extensionTestsPath"*) return 1 ;;
    *"--user-data-dir=/tmp/"* | *"--user-data-dir=/var/folders/"* | *"--user-data-dir=/private/var/folders/"*) return 1 ;;
    *"--remote-debugging-port=0 "*) return 1 ;;
  esac
  case $program in *ms-playwright* | */puppeteer/* | */Cypress/*) return 1 ;; esac
  # `awk` only for a command that names such a folder: it is a process of its own.
  case $command in *ms-playwright* | */puppeteer/* | */Cypress/*) printf '%s\n' "$command" | awk '{
    n = split($0, flag, " -")
    for (i = 2; i <= n; i++) {
      text = flag[i]
      split(text, word, " ")
      if (index(word[1], "=")) sub(/ \/.*/, "", text); else text = word[1]
      if (index(text, "ms-playwright") || index(text, "/puppeteer/") || index(text, "/Cypress/")) exit 1
    }
  }' || return 1 ;; esac
  name=${command%% *}
  case " $command " in
    *"/Contents/MacOS/Google Chrome "*) name="Google Chrome" ;;
    *"/Contents/MacOS/Brave Browser "*) name="Brave Browser" ;;
    *"/Contents/MacOS/Microsoft Edge "*) name="Microsoft Edge" ;;
  esac
  case ${name##*/} in
    firefox | firefox-bin | firefox-esr | Firefox | chrome | google-chrome | google-chrome-stable | \
    "Google Chrome" | chromium | chromium-browser | Chromium | brave | brave-browser | "Brave Browser" | \
    msedge | "Microsoft Edge" | opera | Opera | vivaldi | vivaldi-bin | Vivaldi | Safari | code | Code | \
    codium | cursor | thunderbird | soffice.bin) return 0 ;;
  esac
  if [ -r /proc/self/stat ]; then
    tr '\0' '\n' 2>/dev/null <"/proc/$1/environ" | grep -q -x "GIO_LAUNCHED_DESKTOP_FILE_PID=$1"
  else
    [ "$ppid" = 1 ] || return 1
    if [ -n "$program" ]; then
      in_app "$program" && return
    else
      in_command "$command"
      return
    fi
    case $command in
      "$program "*) rest=${command#"$program "} ;;
      *) rest=${command#* } ;;
    esac
    in_command "$rest"
  fi
}
in_app() {
  case $1 in /*.app/Contents/*) ;; *) return 1 ;; esac
  case ${1%%.app/Contents/*} in *.framework/*) return 1 ;; esac
  case ${1#*.app/Contents/} in Developer/*) return 1 ;; esac
}
# For text of a command line, where the path may be a later argument's.
in_command() {
  case ${1%%.app/Contents/*} in *" /"* | *" -"*) return 1 ;; esac
  in_app "$1"
}
# Sets `ids` to the check's processes, without those of a person, and adds what is spared to `conts`.
spared=' ' asked=' ' conts=
sift() {
  list=$(own) more= fresh=
  for id in $(echo "$list" | awk '$2 == 0 { print $1 }'); do
    case $asked in *" $id "*) continue ;; esac
    asked="$asked$id "
    fresh="$fresh $id"
  done
  [ -z "$fresh" ] || look_up "$fresh"
  for id in $fresh; do
    if persons "$id"; then spared="$spared$id " more=1; fi
  done
  [ -z "$more" ] || list=$(own)
  ids=$(echo "$list" | awk '$2 != 2 { print $1 }' | tr '\n' ' ')
  conts="$conts $(echo "$list" | awk '$2 == 2 { print $1 }')"
}
held=' ' empty=0
for round in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
  sift
  new=
  for id in $ids; do
    case $held in *" $id "*) ;; *) new="$new $id" ;; esac
  done
  if [ -z "$new" ]; then
    empty=$((empty + 1))
    [ "$empty" -lt 3 ] || break
    continue
  fi
  empty=0
  kill -STOP $new 2>/dev/null
  held="$held${new# } "
done
sift
still=" $ids "
for id in $held; do
  case $still in
    *" $id "*) kill -9 "$id" 2>/dev/null ;;
    *) kill -CONT "$id" 2>/dev/null ;;
  esac
done
# What is spared may have been stopped by preci, before it was killed: none must stay frozen.
kill -CONT $conts 2>/dev/null
# Without `--` before the group: the `kill` of dash takes it for a process.
kill -9 "-$group" 2>/dev/null"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: u32, parent: u32, group: u32) -> Row {
        Row {
            id,
            parent,
            group,
            start: u64::from(id),
            name: format!("p{id}"),
            ..Row::default()
        }
    }

    fn marked(mut row: Row) -> Row {
        row.tree = Some(Arc::from(":m:"));
        row
    }

    fn found(all: &[Row], group: u32) -> Vec<u32> {
        let mut found: Vec<u32> = of_check(all, group, |r| r.marked("m"))
            .into_iter()
            .collect();
        found.sort_unstable();
        found
    }

    #[test]
    fn a_check_is_its_group_its_mark_and_what_they_started() {
        let all = [
            row(10, 1, 10),
            // Left the group, its parent lives.
            row(11, 10, 11),
            row(12, 11, 11),
            // Left the group and lost its parent.
            marked(row(20, 1, 20)),
            row(21, 20, 20),
            // Was there before.
            row(30, 1, 30),
            row(31, 30, 30),
        ];
        assert_eq!(found(&all, 10), [10, 11, 12, 20, 21]);
    }

    #[test]
    fn a_persons_program_and_all_it_started_stay_out() {
        let app = |id, parent, group| Row {
            persons: true,
            ..marked(row(id, parent, group))
        };
        let all = [
            row(10, 1, 10),
            // Opened by the check, from a shell that left the group.
            row(11, 10, 11),
            app(20, 11, 20),
            marked(row(21, 20, 20)),
            row(22, 21, 22),
            // In the check's group it ends with it, as it always did.
            app(30, 10, 10),
        ];
        assert_eq!(found(&all, 10), [10, 11, 30]);
    }

    #[test]
    fn whose_program_it_is() {
        let program = |command: &str| command.split(" -").next().unwrap_or_default().to_string();
        // On Linux the program is the first word, on macOS its path may hold spaces.
        let linux = |command: &str| {
            let first = command.split(' ').next().unwrap_or_default();
            persons(first, command, 1, false, false)
        };
        let mac = |command: &str, parent| persons(&program(command), command, parent, false, true);
        for command in [
            "/usr/lib/firefox/firefox",
            "/opt/google/chrome/chrome http://localhost:5173",
            "/usr/share/code/code .",
            "firefox --new-tab http://localhost",
        ] {
            assert!(linux(command), "{command}");
        }
        for command in [
            "/usr/lib/firefox/firefox -marionette -headless -profile /tmp/x",
            "/home/a/.cache/ms-playwright/chromium-1/chrome-linux/chrome --no-sandbox",
            "/opt/google/chrome/chrome --enable-automation --remote-debugging-port=0",
            "/opt/google/chrome/chrome --headless=new",
            "/opt/google/chrome/chrome --user-data-dir=/tmp/puppeteer_dev_profile-x",
            "/opt/google/chrome/chrome --type=renderer",
            "node server.js",
            "gradle daemon",
        ] {
            assert!(!linux(command), "{command}");
        }
        assert!(
            persons("/usr/bin/gedit", "/usr/bin/gedit notes", 1, true, false),
            "opened by the desktop"
        );
        let app = "/System/Applications/TextEdit.app/Contents/MacOS/TextEdit";
        assert!(mac(app, 1));
        assert!(!mac(app, 77), "a test started it and still waits for it");
        assert!(!mac(&format!("{app} --headless"), 1));
        assert!(mac(
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            77
        ));
        assert!(!linux(app), "an app is only that on macOS");
        // Python runs in a bundle inside a framework: Homebrew, python.org, Xcode and its tools.
        for python in [
            "/opt/homebrew/Cellar/python@3.13/3.13.1/Frameworks/Python.framework/Versions/3.13/Resources/Python.app/Contents/MacOS/Python",
            "/Library/Frameworks/Python.framework/Versions/3.12/Resources/Python.app/Contents/MacOS/Python",
            "/Applications/Xcode.app/Contents/Developer/Library/Frameworks/Python3.framework/Versions/3.9/Resources/Python.app/Contents/MacOS/Python",
            "/Library/Developer/CommandLineTools/Library/Frameworks/Python3.framework/Versions/3.9/Resources/Python.app/Contents/MacOS/Python",
        ] {
            assert!(!mac(python, 1), "{python}");
        }
        assert!(mac("/Applications/Xcode.app/Contents/MacOS/Xcode", 1));
        // The path is not to be had once the app's folder is deleted.
        assert!(persons("", app, 1, false, true));
        // The path of a program is exact, whatever its folders are called.
        for name in ["Setup - Tool", "Work /x"] {
            let path = format!("/Applications/{name}.app/Contents/MacOS/x");
            assert!(persons(&path, &path, 1, false, true), "{path}");
            assert!(!persons("", &path, 1, false, true), "as a command: {path}");
        }
        // An app whose program is a script: a shell runs it.
        for command in [
            "/bin/sh /Users/a/My Tools.app/Contents/MacOS/start",
            "bash /Applications/Some.app/Contents/MacOS/start --flag",
        ] {
            assert!(persons("/bin/sh", command, 1, false, true), "{command}");
        }
        let argument = format!("/usr/bin/python3 -m serve {app}");
        assert!(!mac(&argument, 1), "a bundle that is only an argument");
        assert!(!persons("", &argument, 1, false, true));
        let later = format!("/bin/sh /tmp/x.sh {app}");
        assert!(!persons("/bin/sh", &later, 1, false, true), "a later path");
        // What an editor opens says nothing about who drives it.
        for command in [
            "/usr/share/code/code /home/a/ms-playwright/notes.md",
            "/usr/share/code/code -n /home/a/puppeteer/index.js",
            "/usr/bin/cursor /home/a/Cypress/e2e.cy.ts",
        ] {
            assert!(linux(command), "{command}");
        }
        let cypress =
            "/usr/bin/chrome --user-data-dir=/Users/a/Library/Application Support/Cypress/cy";
        assert!(!linux(cypress));
    }

    #[test]
    fn the_guard_knows_the_same_names_and_words() {
        let words = APPS.iter().chain(&DRIVERS).chain(&DRIVEN_PATHS);
        for word in words.chain(&TOOL_PATHS) {
            assert!(GUARD.contains(word.trim_end()), "{word}");
        }
    }

    /// Ends a made-up check. `looks`: what each look finds, the last one from then on.
    fn ended(looks: &[Vec<Row>], starts: &[(u32, u64)]) -> (Vec<(u32, Signal)>, Vec<u32>) {
        let mut sent = Vec::new();
        let mut at = 0;
        let held = end_with(
            99,
            || {
                at += 1;
                Some(looks[(at - 1).min(looks.len() - 1)].clone())
            },
            || Some(starts.iter().copied().collect()),
            |id, signal| sent.push((id, signal)),
        );
        (sent, held.unwrap().iter().map(|r| r.id).collect())
    }

    #[test]
    fn each_is_stopped_before_it_is_killed() {
        let all = vec![row(10, 1, 10), row(11, 10, 11), row(99, 1, 10)];
        let (sent, held) = ended(&[all], &[(10, 10), (11, 11)]);
        let expected = [
            (10, Signal::Stop),
            (11, Signal::Stop),
            (10, Signal::Kill),
            (11, Signal::Kill),
        ];
        assert_eq!(sent, expected, "and never preci itself");
        assert_eq!(held, [10, 11]);
    }

    #[test]
    fn what_appears_after_an_empty_look_is_ended_too() {
        let first = vec![row(10, 1, 10)];
        let second = vec![row(10, 1, 10), row(11, 1, 11)];
        let looks = [first.clone(), first, second];
        let (_, held) = ended(&looks, &[(10, 10), (11, 11)]);
        assert_eq!(held, [10, 11]);
    }

    #[test]
    fn a_number_that_is_a_strangers_by_now_goes_on() {
        let all = vec![row(10, 1, 10), row(11, 10, 11)];
        let (sent, held) = ended(&[all], &[(10, 10), (11, 5555)]);
        assert!(sent.contains(&(11, Signal::GoOn)), "{sent:?}");
        assert!(!sent.contains(&(11, Signal::Kill)), "{sent:?}");
        assert_eq!(held, [10]);
    }

    #[test]
    fn a_stop_says_what_it_ended_outside_the_group() {
        let lines = said(10, Some(vec![row(10, 1, 10), row(11, 10, 11)]));
        assert_eq!(
            lines,
            ["preci also ended p11 (pid 11), which this check started"]
        );
        assert!(said(10, None)[0].contains("only the check's process group"));
    }

    #[test]
    fn reads_what_linux_says() {
        let stat = of_stat("7 (a) b (c) S 3 5 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 42 0").unwrap();
        assert_eq!(
            (stat.id, stat.parent, stat.group, stat.start),
            (7, 3, 5, 42)
        );
        assert_eq!(stat.name, "a) b (c");
    }

    #[test]
    fn a_mark_is_found_among_those_of_the_checks_around() {
        let (outer, inner) = (new_mark(), new_mark());
        assert!(is_mark(&outer) && is_mark(&inner) && outer != inner);
        let value = value_of_tree(&value_of_tree("", &outer), &inner);
        let row = Row {
            tree: tree_of(&format!("{TREE}={value}")).map(Arc::from),
            ..Row::default()
        };
        assert!(row.marked(&outer) && row.marked(&inner) && !row.marked(&new_mark()));
    }

    #[test]
    fn nothing_but_marks_is_passed_on_from_around() {
        let (outer, inner) = (new_mark(), new_mark());
        let around = format!("/home/a/key:secret::{outer}:{}:", outer.to_uppercase());
        assert_eq!(
            value_of_tree(&around, &inner),
            format!(":{outer}::{inner}:")
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_guard_is_a_script_that_a_shell_can_read() {
        let read = std::process::Command::new("sh")
            .args(["-n", "-c", GUARD])
            .status();
        assert!(read.unwrap().success());
    }

    /// preci was killed in the middle of a stop: it had frozen a program that the guard spares.
    #[cfg(unix)]
    #[test]
    fn the_guard_leaves_nothing_frozen() {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        let dir = tempfile::tempdir().unwrap();
        let (browser, file) = (dir.path().join("firefox"), dir.path().join("pid"));
        std::fs::copy(preci_testkit::fake_tool_path(), &browser).unwrap();
        let mark = new_mark();
        let mut group = Command::new("sleep")
            .arg("120")
            .process_group(0)
            .spawn()
            .unwrap();
        let mut spared = Command::new(&browser)
            .args(["--spawn-child-sleep-ms", "120000", "--sleep-ms", "120000"])
            .arg("--pid-file")
            .arg(&file)
            .env(TREE, value_of_tree("", &mark))
            .process_group(0)
            .spawn()
            .unwrap();
        let child = loop {
            let text = std::fs::read_to_string(&file).unwrap_or_default();
            if let Ok(id) = text.trim().parse::<u32>() {
                break id;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let both = [spared.id(), child].map(|id| id.to_string());
        let kill = |how: &str| Command::new("kill").arg(how).args(&both).status().unwrap();
        assert!(kill("-STOP").success());
        let guard = Command::new("sh")
            .args(["-c", GUARD, "sh", &group.id().to_string(), &mark])
            .stdin(Stdio::null())
            .status();
        guard.unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let states = both.each_ref().map(|id| {
            let out = Command::new("ps").args(["-o", "stat=", "-p", id]).output();
            String::from_utf8_lossy(&out.unwrap().stdout)
                .trim()
                .to_string()
        });
        kill("-9");
        let _ = spared.wait();
        let _ = group.wait();
        for state in &states {
            assert!(
                !state.is_empty() && !state.starts_with(['T', 'Z']),
                "{states:?}"
            );
        }
    }
}
