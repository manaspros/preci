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

    /// Whether the command is to go on without whoever started it, as `nohup` says.
    pub fn is_let_go(&self) -> bool {
        let nohup = |p: &Process| {
            let line = p.command_line.as_deref().unwrap_or_default();
            program_of(line) == "nohup"
        };
        self.chain.iter().any(nohup) || ignores_hangup()
    }

    /// Whether one of them has ended. Then nobody reads the output any more.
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
                || self.chain[1..].iter().any(|p| status(p.id).is_none())
        }
    }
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

/// `nohup` starts a program with SIGHUP ignored.
fn ignores_hangup() -> bool {
    #[cfg(target_os = "linux")]
    let mask = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| {
            let line = text.lines().find_map(|l| l.strip_prefix("SigIgn:"));
            Some(line?.trim().to_string())
        });
    #[cfg(all(unix, not(target_os = "linux")))]
    let mask = {
        let mut cmd = crate::proc::command("ps");
        cmd.args(["-o", "sigignore=", "-p", &std::process::id().to_string()]);
        let out = cmd.stdin(std::process::Stdio::null()).output().ok();
        out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    #[cfg(windows)]
    let mask: Option<String> = None;
    mask.is_some_and(|mask| has_hangup(&mask))
}

/// SIGHUP is signal 1, the lowest bit.
fn has_hangup(mask: &str) -> bool {
    let digits = mask.trim_start_matches("0x");
    u128::from_str_radix(digits, 16).is_ok_and(|bits| bits & 1 == 1)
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
    let mut cmd = crate::proc::command("ps");
    cmd.args(["-ww", "-o", "stat=,ppid=,command=", "-p", &id.to_string()]);
    let said = cmd.stdin(std::process::Stdio::null()).output().ok()?.stdout;
    let said = String::from_utf8_lossy(&said);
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
    fn reads_the_mask_of_ignored_signals() {
        assert!(has_hangup("0000000000000001") && has_hangup("0x1001"));
        assert!(!has_hangup("0000000000001006") && !has_hangup("") && !has_hangup("-"));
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
