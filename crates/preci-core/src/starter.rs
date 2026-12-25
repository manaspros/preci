//! Who started this preci: the shells above it, up to and with the first program that is no shell,
//! such as the coding agent.
//!
//! A shell doesn't end when the agent above it is killed, so looking at the parent alone isn't
//! enough to notice that nobody waits for a command any more.

/// More shells than this one inside the other are not worth a look.
const MOST: usize = 8;

/// They only pass a command on.
const SHELLS: [&str; 16] = [
    "sh",
    "bash",
    "zsh",
    "dash",
    "ash",
    "ksh",
    "fish",
    "cmd",
    "powershell",
    "pwsh",
    "env",
    "nice",
    "nohup",
    "time",
    "timeout",
    "winpty",
];

#[derive(Debug)]
pub struct Process {
    pub id: u32,
    /// `None` when the system doesn't say, as for a program of another user.
    pub command_line: Option<String>,
    #[cfg(windows)]
    handle: std::os::windows::io::OwnedHandle,
}

/// The processes that this one was started through, nearest first.
#[derive(Debug, Default)]
pub struct Starter {
    pub chain: Vec<Process>,
}

impl Starter {
    pub fn find() -> Starter {
        let mut chain: Vec<Process> = Vec::new();
        let mut next = parent_of_this();
        while chain.len() < MOST
            && let Some((process, parent)) = next
        {
            let shell = process.command_line.as_deref().is_some_and(is_shell);
            chain.push(process);
            if !shell {
                break;
            }
            next = parent.and_then(|id| look(id, chain.last()));
        }
        Starter { chain }
    }

    /// The program that is behind the shells.
    pub fn program(&self) -> Option<&Process> {
        let shell = |p: &&Process| p.command_line.as_deref().is_some_and(is_shell);
        self.chain.last().filter(|p| !shell(p))
    }

    /// The ids of the shells. Two commands of one pipeline have at least one in common.
    pub fn shells(&self) -> Vec<u32> {
        let shell = |p: &&Process| p.command_line.as_deref().is_some_and(is_shell);
        self.chain.iter().filter(shell).map(|p| p.id).collect()
    }

    /// The shell that the command was typed into, such as `bash` or `powershell`.
    pub fn shell(&self) -> Option<String> {
        const PASS_ON: [&str; 6] = ["env", "nice", "nohup", "time", "timeout", "winpty"];
        let lines = self.chain.iter().filter_map(|p| p.command_line.as_deref());
        let mut names = lines.map(program_of);
        names.find(|n| SHELLS.contains(&n.as_str()) && !PASS_ON.contains(&n.as_str()))
    }

    /// Whether the command is to go on without whoever started it, as `nohup` says. `nohup` starts a
    /// program with SIGHUP ignored, and on Unix nothing else is left of it. But when the program
    /// behind the shells ignores the signal too, the command only got that from there.
    pub fn is_let_go(&self) -> bool {
        const HANGUP: u128 = 1;
        let nohup =
            |p: &Process| p.command_line.as_deref().map(program_of).as_deref() == Some("nohup");
        let ignores = |id| ignored_signals(id).is_some_and(|mask| mask & HANGUP != 0);
        self.chain.iter().any(nohup)
            || (ignores(std::process::id()) && !self.program().is_some_and(|p| ignores(p.id)))
    }

    /// Whether one of them has ended. Then nobody reads the output any more. Asked all the time, so it
    /// starts no program. In doubt it is `false`.
    pub fn is_gone(&self) -> bool {
        #[cfg(windows)]
        return self
            .chain
            .iter()
            .any(|p| crate::proc::windows::has_ended(&p.handle));
        #[cfg(unix)]
        {
            let Some(first) = self.chain.first() else {
                return false;
            };
            std::os::unix::process::parent_id() != first.id
                || self.chain[1..].iter().any(|p| has_ended(p.id))
        }
    }
}

/// Every process above this one, nearest first, also those behind the first program that is no shell.
/// Where the way up ends before one that is `wanted`, the table of Git Bash may know how it goes on.
pub fn everyone_above(wanted: impl Fn(&Process) -> bool) -> Vec<Process> {
    const FAR: usize = 256;
    let top = top_for_tests();
    let mut all: Vec<Process> = Vec::new();
    let mut next = parent_of_this();
    while all.len() < FAR {
        if next.is_none() && !all.iter().any(&wanted) {
            // A busy computer answers late.
            next = past_a_gap(&all).or_else(|| past_a_gap(&all));
        }
        let Some((process, parent)) = next.filter(|(p, _)| Some(p.id) != top) else {
            break;
        };
        next = parent.and_then(|id| look(id, Some(&process)));
        all.push(process);
    }
    all
}

/// A process that is no parent of this one, if it is there.
pub fn process(id: u32) -> Option<Process> {
    #[cfg(windows)]
    return look_before(id, u64::MAX).map(|(process, _)| process);
    #[cfg(unix)]
    look(id, None).map(|(process, _)| process)
}

/// Tests run below an agent, too. For them the way up ends at the test.
fn top_for_tests() -> Option<u32> {
    #[cfg(debug_assertions)]
    return std::env::var("PRECI_TEST_TOP").ok()?.parse().ok();
    #[cfg(not(debug_assertions))]
    None
}

/// When a program of Git Bash starts another one in its own place, as `env` in a script, Windows only
/// knows a parent that has ended. The `ps` beside such a program knows the real one.
#[cfg(windows)]
fn past_a_gap(all: &[Process]) -> Option<(Process, Option<u32>)> {
    let tool = crate::proc::windows::program_file(&all.last()?.handle)?.with_file_name("ps.exe");
    if !tool.with_file_name("msys-2.0.dll").is_file() || !tool.is_file() {
        return None;
    }
    let table = crate::proc::told_by(&mut crate::proc::command(tool))?;
    let mut known: Vec<u32> = all.iter().map(|p| p.id).collect();
    known.push(std::process::id());
    look_before(next_above(&table, &known)?, u64::MAX)
}

#[cfg(unix)]
fn past_a_gap(_all: &[Process]) -> Option<(Process, Option<u32>)> {
    None
}

/// The first parent of the `known` processes that isn't known, by the numbers of Windows. The columns
/// are PID, PPID, PGID and WINPID, with a letter in front when the process waits.
#[cfg(windows)]
fn next_above(table: &str, known: &[u32]) -> Option<u32> {
    let rows: Vec<[u32; 3]> = table
        .lines()
        .filter_map(|line| {
            let line = line.trim_start_matches(|c: char| c.is_ascii_alphabetic());
            let mut numbers = line.split_whitespace().map_while(|n| n.parse().ok());
            let (id, parent) = (numbers.next()?, numbers.next()?);
            Some([id, parent, numbers.nth(1)?])
        })
        .collect();
    let mut starts = rows.iter().filter(|r| known.contains(&r[2]));
    starts.find_map(|mut row| {
        for _ in 0..rows.len() {
            row = rows.iter().find(|r| r[0] == row[1])?;
            if !known.contains(&row[2]) {
                return Some(row[2]);
            }
        }
        None
    })
}

impl Process {
    /// Whether this is Claude Code: `claude`, or Node with its script.
    pub fn is_claude(&self) -> bool {
        let Some(line) = &self.command_line else {
            return false;
        };
        // Joined with spaces, a folder such as `Application Support` looks like two words.
        let whole = line.split(" -").next().unwrap_or_default();
        let whole = whole.trim_matches('"').replace('\\', "/");
        let named = |path: &str| {
            let name = path.rsplit('/').next().unwrap_or_default().to_lowercase();
            name.strip_suffix(".exe").unwrap_or(&name) == "claude"
        };
        let script = ["/claude-code/", "/claude-agent-sdk/"];
        program_of(line) == "claude"
            || (named(&whole) && std::path::Path::new(&whole).is_file())
            || whole
                .split(' ')
                .next()
                .unwrap_or_default()
                .contains("/claude/versions/")
            || (["node", "bun", "deno"].contains(&program_of(line).as_str())
                && script.iter().any(|s| line.replace('\\', "/").contains(s)))
    }

    /// Whether this is a coding agent that preci knows: its program, or Node with its script.
    pub fn is_agent(&self) -> bool {
        const AGENTS: [&str; 19] = [
            "aider",
            "amp",
            "auggie",
            "cline",
            "codex",
            "copilot",
            "crush",
            "cursor-agent",
            "devin",
            "droid",
            "gemini",
            "goose",
            "grok",
            "hermes",
            "kilo",
            "kiro-cli",
            "opencode",
            "qwen",
            "vibe",
        ];
        let Some(line) = &self.command_line else {
            return false;
        };
        let script = || {
            let mut words = line.split(' ').skip(1).filter(|w| !w.starts_with('-'));
            let script = words.next().unwrap_or_default().trim_matches('"');
            let script = script.replace('\\', "/").to_lowercase();
            let mut parts = script.split('/').map(|p| p.trim_end_matches(".js"));
            parts.any(|p| AGENTS.contains(&p.trim_end_matches("-cli")))
        };
        let program = program_of(line);
        self.is_claude()
            || AGENTS.contains(&program.as_str())
            || (["node", "bun", "deno", "python", "python3"].contains(&program.as_str())
                && script())
    }

    /// Its command line, word by word. macOS doesn't say where one ends that has spaces in it.
    pub fn words(&self) -> Option<Vec<String>> {
        #[cfg(target_os = "linux")]
        if let Ok(line) = std::fs::read(format!("/proc/{}/cmdline", self.id)) {
            let line = String::from_utf8_lossy(&line);
            return Some(line.split('\0').map(String::from).collect());
        }
        let line = self.command_line.as_ref()?;
        let (mut words, mut quoted, mut before) = (vec![String::new()], false, ' ');
        for c in line.chars() {
            match c {
                '"' if before != '\\' => quoted = !quoted,
                ' ' | '\t' if !quoted => words.push(String::new()),
                c => words.last_mut()?.push(c),
            }
            before = c;
        }
        Some(words)
    }

    /// The folder it is in, and those of the variables `names` that its own environment has, as far
    /// as the system shows it. `None` when it doesn't say the folder.
    pub fn folder_and<'a>(
        &self,
        names: &[&'a str],
    ) -> Option<(std::path::PathBuf, Vec<(&'a str, String)>)> {
        let (folder, mut all) = folder_and_variables(self.id)?;
        if cfg!(debug_assertions) && std::env::var_os("PRECI_TEST_HIDDEN_ENVIRONMENT").is_some() {
            all.clear();
        }
        let value = |line: &String| {
            let (name, value) = line.split_once('=')?;
            let same = |n: &&str| match cfg!(windows) {
                true => n.eq_ignore_ascii_case(name),
                false => **n == *name,
            };
            let name = names.iter().find(|n| same(n) && !value.is_empty())?;
            Some((*name, value.to_string()))
        };
        Some((folder, all.iter().filter_map(value).collect()))
    }
}

#[cfg(windows)]
use crate::proc::windows::folder_and_variables;

#[cfg(target_os = "linux")]
fn folder_and_variables(id: u32) -> Option<(std::path::PathBuf, Vec<String>)> {
    let folder = std::fs::read_link(format!("/proc/{id}/cwd")).ok()?;
    let all = std::fs::read(format!("/proc/{id}/environ")).unwrap_or_default();
    let all = String::from_utf8_lossy(&all);
    Some((folder, all.split('\0').map(String::from).collect()))
}

/// `ps -E` puts the environment behind the command line, all of it with spaces in between.
#[cfg(all(unix, not(target_os = "linux")))]
fn folder_and_variables(id: u32) -> Option<(std::path::PathBuf, Vec<String>)> {
    let id = id.to_string();
    let mut lsof = crate::proc::system("lsof");
    let said = crate::proc::told_by(lsof.args(["-a", "-d", "cwd", "-F", "n", "-p", &id]))?;
    let folder = said.lines().find_map(|l| l.strip_prefix('n'))?.into();
    let mut ps = crate::proc::system("ps");
    let said = crate::proc::told_by(ps.args(["-E", "-ww", "-o", "command=", "-p", &id]));
    let said = said.unwrap_or_default();
    let mut all: Vec<String> = Vec::new();
    for word in said.trim_end().split(' ') {
        let is_new = word.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        match all.last_mut().filter(|_| !is_new) {
            Some(last) => *last = format!("{last} {word}"),
            None => all.push(word.to_string()),
        }
    }
    Some((folder, all))
}

/// Only when the system says that there is no such process, or that only its exit code is left.
#[cfg(unix)]
fn has_ended(id: u32) -> bool {
    let id_there = i32::try_from(id)
        .ok()
        .and_then(rustix::process::Pid::from_raw);
    let gone = id_there
        .is_some_and(|id| rustix::process::test_kill_process(id) == Err(rustix::io::Errno::SRCH));
    #[cfg(target_os = "linux")]
    let gone = gone
        || std::fs::read_to_string(format!("/proc/{id}/stat"))
            .is_ok_and(|stat| state_of(&stat).is_some_and(|s| ["Z", "X"].contains(&s)));
    gone
}

/// What comes after the name, which may hold spaces and brackets.
#[cfg(target_os = "linux")]
fn state_of(stat: &str) -> Option<&str> {
    stat[stat.rfind(')')? + 1..].split_whitespace().next()
}

/// `bash` for `/usr/bin/bash -c "npm test"`, `"C:\Program Files\Git\bin\bash.exe" -c x` and `-zsh`.
fn is_shell(command_line: &str) -> bool {
    SHELLS.contains(&program_of(command_line).as_str())
}

fn program_of(command_line: &str) -> String {
    let line = command_line.trim_start();
    let program = match line.strip_prefix('"') {
        Some(rest) => rest.split('"').next(),
        None => line.split([' ', '\t', '\0']).next(),
    };
    let name = program.unwrap_or_default().rsplit(['/', '\\']).next();
    let name = name.unwrap_or_default().to_ascii_lowercase();
    let name = name.trim_start_matches('-');
    name.strip_suffix(".exe").unwrap_or(name).to_string()
}

/// The signals that a process ignores, signal 1 in the lowest bit. `None` when nobody says, and on
/// Windows, which has no such thing.
pub fn ignored_signals(id: u32) -> Option<u128> {
    #[cfg(target_os = "linux")]
    let mask = {
        let text = std::fs::read_to_string(format!("/proc/{id}/status")).ok()?;
        let line = text.lines().find_map(|l| l.strip_prefix("SigIgn:"));
        line?.to_string()
    };
    #[cfg(all(unix, not(target_os = "linux")))]
    let mask = {
        if id == std::process::id() {
            return survived();
        }
        let mut cmd = crate::proc::system("ps");
        crate::proc::told_by(cmd.args(["-o", "sigignore=", "-p", &id.to_string()]))?
    };
    #[cfg(windows)]
    let mask = {
        let _ = id;
        String::new()
    };
    read_mask(&mask)
}

/// The signals 1, 2, 3 and 15, as far as this process ignores them. A program gets that from the one
/// that starts it, so a shell that a signal doesn't end says it for this process.
#[cfg(all(unix, not(target_os = "linux")))]
fn survived() -> Option<u128> {
    const TRY: &str =
        "for s in 1 2 3 15; do /bin/sh -c \"kill -$s \\$\\$; echo $s\"; done; echo end";
    let said = crate::proc::told_by(crate::proc::command("/bin/sh").args(["-c", TRY]))?;
    let numbers = said.strip_suffix("end\n")?.split_whitespace();
    numbers
        .map(|n| Some(1 << (n.parse::<u32>().ok()? - 1)))
        .sum::<Option<u128>>()
}

fn read_mask(mask: &str) -> Option<u128> {
    u128::from_str_radix(mask.trim().trim_start_matches("0x"), 16).ok()
}

#[cfg(windows)]
fn parent_of_this() -> Option<(Process, Option<u32>)> {
    let this = crate::proc::windows::open(std::process::id())?;
    let parent = crate::proc::windows::parent_of(&this)?;
    look_before(parent, crate::proc::windows::started_at(&this)?)
}

#[cfg(windows)]
fn look(id: u32, child: Option<&Process>) -> Option<(Process, Option<u32>)> {
    look_before(id, crate::proc::windows::started_at(&child?.handle)?)
}

/// `None` when the process has ended. Its id can belong to a newer one then.
#[cfg(windows)]
fn look_before(id: u32, child_started: u64) -> Option<(Process, Option<u32>)> {
    use crate::proc::windows::{command_line, has_ended, open, parent_of, started_at};
    let handle = open(id)?;
    if has_ended(&handle) || started_at(&handle)? > child_started {
        return None;
    }
    let parent = parent_of(&handle);
    let process = Process {
        id,
        command_line: command_line(&handle),
        handle,
    };
    Some((process, parent))
}

#[cfg(unix)]
fn parent_of_this() -> Option<(Process, Option<u32>)> {
    look(std::os::unix::process::parent_id(), None)
}

#[cfg(unix)]
fn look(id: u32, _child: Option<&Process>) -> Option<(Process, Option<u32>)> {
    // The first process of the system or of a container never waits for anybody.
    if id <= 1 {
        return None;
    }
    let (parent, command_line) = status(id)?;
    Some((Process { id, command_line }, Some(parent)))
}

/// The parent and the command line of a process. `None` when it has ended.
#[cfg(target_os = "linux")]
fn status(id: u32) -> Option<(u32, Option<String>)> {
    let stat = std::fs::read_to_string(format!("/proc/{id}/stat")).ok()?;
    // The name before it may hold spaces and brackets.
    let mut after = stat[stat.rfind(')')? + 1..].split_whitespace();
    if ["Z", "X"].contains(&after.next()?) {
        return None;
    }
    let parent = after.next()?.parse().ok()?;
    let line = std::fs::read(format!("/proc/{id}/cmdline")).ok();
    let line = line.map(|l| String::from_utf8_lossy(&l).trim_end_matches('\0').into());
    let line = line.map(|l: String| l.replace('\0', " "));
    Some((parent, line.filter(|l| !l.is_empty())))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn status(id: u32) -> Option<(u32, Option<String>)> {
    let mut cmd = crate::proc::system("ps");
    cmd.args(["-ww", "-o", "stat=,ppid=,command=", "-p", &id.to_string()]);
    let said = crate::proc::told_by(&mut cmd)?;
    let (stat, rest) = said.trim().split_once(char::is_whitespace)?;
    let rest = rest.trim_start();
    let (parent, line) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    if stat.starts_with('Z') {
        return None;
    }
    let line = line.trim_start().to_string();
    Some((parent.parse().ok()?, Some(line).filter(|l| !l.is_empty())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shell_is_known_by_its_program() {
        for line in [
            "/usr/bin/bash -c npm test",
            "\"C:\\Program Files\\Git\\bin\\bash.exe\" -c \"npm test\"",
            "-zsh",
            "sh",
            "C:\\Windows\\System32\\cmd.exe /c x",
        ] {
            assert!(is_shell(line), "{line}");
        }
        for line in ["claude --settings bash", "/opt/node /usr/bin/sh.js", ""] {
            assert!(!is_shell(line), "{line}");
        }
    }

    #[test]
    fn claude_code_is_known_in_all_its_forms() {
        let is = |line: &str| {
            let mut all = Starter::find().chain;
            let mut process = all.remove(0);
            process.command_line = Some(line.into());
            process.is_claude()
        };
        for line in [
            "claude",
            "claude --settings x",
            "\"C:\\Users\\a b\\.local\\bin\\claude.exe\" --model x",
            "/home/a/.local/share/claude/versions/2.1.358 -p x",
            "node /usr/lib/node_modules/@anthropic-ai/claude-code/cli.js",
            "\"C:\\Program Files\\nodejs\\node.exe\" C:\\x\\@anthropic-ai\\claude-code\\cli.js",
        ] {
            assert!(is(line), "{line}");
        }
        for line in [
            "bash -c claude",
            "node claude.js",
            "vim /x/claude",
            "",
            "claude-x",
        ] {
            assert!(!is(line), "{line}");
        }
    }

    /// Of a process that is there: this one's parent has the folder that it gave to this one, or at
    /// least one of its own.
    #[test]
    fn says_where_another_process_is() {
        let mut child = crate::proc::command(if cfg!(windows) { "ping" } else { "sleep" });
        let dir = tempfile::tempdir().unwrap();
        let wait: &[&str] = if cfg!(windows) {
            &["-n", "60", "127.0.0.1"]
        } else {
            &["60"]
        };
        let mut child = child
            .args(wait)
            .current_dir(dir.path())
            .env("PRECI_TEST_WORD", "a b")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // For a moment a program that was just started has no environment to read yet.
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let look = || process(child.id())?.folder_and(&["PRECI_TEST_WORD"]);
        let mut found = look();
        while found.as_ref().is_none_or(|(_, words)| words.is_empty())
            && std::time::Instant::now() < limit
        {
            std::thread::sleep(std::time::Duration::from_millis(20));
            found = look();
        }
        // For a look at a system that isn't here.
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            let id = child.id().to_string();
            let mut lsof = crate::proc::system("lsof");
            let lsof = lsof.args(["-a", "-d", "cwd", "-F", "n", "-p", &id]);
            println!("lsof: {:?}", lsof.output());
            let mut ps = crate::proc::system("ps");
            let ps = ps.args(["-E", "-ww", "-o", "command=", "-p", &id]);
            println!("ps -E: {:?}", ps.output());
        }
        child.kill().unwrap();
        child.wait().unwrap();
        let (folder, words) = found.unwrap();
        let real = |p: &std::path::Path| p.canonicalize().unwrap();
        assert_eq!(real(&folder), real(dir.path()));
        assert_eq!(words, [("PRECI_TEST_WORD", "a b".to_string())]);
    }

    #[cfg(windows)]
    #[test]
    fn the_table_of_git_bash_leads_over_a_gap() {
        let table = "      PID    PPID    PGID     WINPID   TTY         UID    STIME COMMAND\n\
                     \x20   33520   33515   33515      83976  ?         197609 05:14:40 /c/preci\n\
                     I   33515   33501   33515      53876  ?         197609 05:14:39 /usr/bin/bash\n\
                     \x20   33501       1   33501        700  ?         197609 05:14:39 /usr/bin/bash\n";
        assert_eq!(next_above(table, &[83976]), Some(53876));
        assert_eq!(next_above(table, &[82884, 83976, 53876]), Some(700));
        assert_eq!(next_above(table, &[83976, 53876, 700]), None);
        assert_eq!(next_above(table, &[1]), None);
        assert_eq!(next_above("", &[1]), None);
    }

    #[test]
    fn reads_the_mask_of_ignored_signals() {
        assert_eq!(read_mask("\t0000000000000003\n"), Some(3));
        assert_eq!(read_mask("0x1001"), Some(0x1001));
        assert_eq!((read_mask(""), read_mask("-")), (None, None));
    }

    /// A `ps` that fails or hangs says nothing, and then the command must live on.
    #[cfg(unix)]
    #[test]
    fn only_a_process_that_is_not_there_has_ended() {
        let mut child = crate::proc::command("sleep").arg("60").spawn().unwrap();
        assert!(!has_ended(child.id()));
        assert!(!has_ended(1), "of another user");
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(has_ended(child.id()));
        assert!(!has_ended(u32::MAX), "no number of a process");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sees_what_this_process_ignores() {
        // Rust has SIGPIPE ignored, which is signal 13.
        let mask = ignored_signals(std::process::id()).unwrap();
        assert_eq!(mask >> 12 & 1, 1, "{mask:x}");
    }

    /// What this process ignores itself, no test can change. So this one starts itself once more from a
    /// shell that ignores two signals. `ps` is only shown, for a look at what this system says.
    #[cfg(all(unix, not(target_os = "linux")))]
    #[test]
    fn sees_what_this_process_ignores() {
        if std::env::var_os("PRECI_TEST_INNER").is_some() {
            let id = std::process::id().to_string();
            for name in ["sigignore=", "ignored=", "stat=,ppid=,command="] {
                let mut ps = crate::proc::system("ps");
                let out = ps.args(["-ww", "-o", name, "-p", &id]).output();
                println!("ps -o {name}: {out:?}");
            }
            println!("mask {:?}", ignored_signals(std::process::id()));
            return;
        }
        let me = std::env::current_exe().unwrap();
        for (ignored, mask) in [("HUP INT", 3), ("TERM", 1 << 14), ("USR1", 0)] {
            let script = format!(
                "trap '' {ignored}; '{}' --exact starter::tests::sees_what_this_process_ignores --nocapture",
                me.display()
            );
            let mut cmd = crate::proc::command("sh");
            let out = cmd
                .args(["-c", &script])
                .env("PRECI_TEST_INNER", "1")
                .output();
            let said = format!("{:?}", out.unwrap());
            // An agent or a build server can ignore some itself.
            let got: u128 = said
                .split("mask Some(")
                .nth(1)
                .and_then(|rest| rest.split(')').next()?.parse().ok())
                .unwrap_or_else(|| panic!("no mask: {said}"));
            assert_eq!(got & mask, mask, "{ignored}: {said}");
        }
    }

    #[test]
    fn finds_the_program_that_runs_this_test() {
        let starter = Starter::find();
        assert!(!starter.is_gone());
        let program = starter.program().expect("cargo or a shell's parent");
        assert!(program.id > 1);
        assert!(program.command_line.is_some());
    }
}
