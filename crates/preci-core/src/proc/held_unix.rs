//! The shell that ends preci's programs when preci is gone, and what Unix says about processes.

use std::io::Write;
use std::process::{ChildStdin, Stdio};
use std::sync::{Mutex, OnceLock, PoisonError};

use super::Process;

/// It keeps the ids of what runs. The end of the pipe means that preci is gone, by whatever way.
const GUARD: &str = r#"live=' '
while read -r op id; do
  case $op in
    +) live="$live$id " ;;
    -) case $live in *" $id "*) live="${live%%" $id "*} ${live#*" $id "}" ;; esac ;;
  esac
done
[ "$live" = ' ' ] || kill -9 $live"#;

fn tell(op: char, id: u32) {
    static PIPE: OnceLock<Option<Mutex<ChildStdin>>> = OnceLock::new();
    let pipe = PIPE.get_or_init(|| {
        use std::os::unix::process::CommandExt;
        let mut cmd = crate::proc::command("/bin/sh");
        cmd.args(["-c", GUARD, "preci-guard"])
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // Ctrl C in the terminal reaches preci, and must not reach this.
            .process_group(0);
        cmd.spawn().ok()?.stdin.take().map(Mutex::new)
    });
    if let Some(pipe) = pipe {
        let mut pipe = pipe.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = pipe.write_all(format!("{op} {id}\n").as_bytes());
    }
}

pub(super) fn tie(id: u32) {
    tell('+', id);
}

pub(super) fn untie(id: u32) {
    tell('-', id);
}

pub(super) fn end(id: u32) {
    if let Some(id) = i32::try_from(id)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process(id, rustix::process::Signal::KILL);
    }
}

#[cfg(target_os = "linux")]
pub(super) fn processes() -> Vec<Process> {
    let Ok(all) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    all.filter_map(|entry| {
        let entry = entry.ok()?;
        let id: u32 = entry.file_name().to_str()?.parse().ok()?;
        let text = std::fs::read_to_string(entry.path().join("stat")).ok()?;
        // `<id> (<name>) <state> <parent> …`. The name can hold spaces and `)`.
        let fields: Vec<&str> = text.rsplit_once(')')?.1.split_whitespace().collect();
        let number = |at: usize| fields.get(at)?.parse::<u64>().ok();
        Some(Process {
            id,
            parent: u32::try_from(number(1)?).ok()?,
            started: number(19)?,
            // Stopped, and at most one clock tick in the program and the system together.
            frozen: fields.first() == Some(&"T") && number(11)? + number(12)? <= 1,
        })
    })
    .collect()
}

#[cfg(not(target_os = "linux"))]
pub(super) fn processes() -> Vec<Process> {
    let mut cmd = crate::proc::command("ps");
    cmd.args(["-A", "-o", "pid=,ppid=,state=,time="])
        .env("LC_ALL", "C");
    let Ok(out) = cmd.output() else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let id = fields.next()?.parse().ok()?;
            let parent = fields.next()?.parse().ok()?;
            let (state, time) = (fields.next()?, fields.next()?);
            Some(Process {
                id,
                parent,
                // Not told here.
                started: 0,
                frozen: state.starts_with('T') && matches!(time, "0:00.00" | "0:00.01"),
            })
        })
        .collect()
}
