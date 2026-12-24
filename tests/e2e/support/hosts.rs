//! A second computer that serves the org as its build host, the gate that holds its check, and what
//! makes sure that no process outlives the test.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use preci_testkit::fake_tool_path;

use crate::machine::Machine;
use crate::org::{Org, Repo, text, until};
use preci_testkit::install_program;

/// How the host calls itself. The laptop is this very computer, so the real name would be the same.
pub const HOST_NAME: &str = "big-build-host";
/// The program that only the host has.
pub const HEAVY: &str = "heavy-tool";

/// No window of its own on Windows, also when the test has no console.
fn quiet(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

pub fn slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Puts a program into the `bin` of one computer.
pub fn install(machine: &Machine, program: &Path, name: &str) {
    let name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    install_program(program, machine.root.path().join("bin").join(name));
}

// ---- the gate -----------------------------------------------------------------------------------

/// The two files between the test and the heavy check: it makes one and waits for the other.
pub struct Gate {
    dir: tempfile::TempDir,
}

impl Gate {
    /// An open gate: the check goes straight through.
    pub fn open() -> Gate {
        let gate = Gate {
            dir: tempfile::tempdir().expect("temp dir"),
        };
        gate.release();
        gate
    }

    pub fn started(&self) -> PathBuf {
        self.dir.path().join("started")
    }

    pub fn released(&self) -> PathBuf {
        self.dir.path().join("released")
    }

    pub fn release(&self) {
        fs::write(self.released(), "").expect("open the gate");
    }

    /// The next heavy check stays inside until the guard is dropped, also by a panic.
    pub fn hold(&self) -> Held<'_> {
        for file in [self.started(), self.released()] {
            if file.exists() {
                fs::remove_file(file).expect("close the gate");
            }
        }
        Held(self)
    }
}

pub struct Held<'a>(&'a Gate);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let _ = fs::write(self.0.released(), "");
    }
}

// ---- the host -----------------------------------------------------------------------------------

/// A computer with preci, git and the heavy program, logged in with a token of the admin.
pub struct BuildHost {
    pub machine: Machine,
    server: String,
    running: Option<Child>,
}

impl BuildHost {
    /// Enrolls the host for `repos` (`host/owner/name`) with the label `big`.
    pub fn enroll(org: &Org, repos: &[&str]) -> BuildHost {
        let (mut machine, _) = Machine::install();
        install(&machine, &fake_tool_path(), HEAVY);
        machine.env.push(("COMPUTERNAME", HOST_NAME.into()));
        machine.env.push(("PRECI_TEST_POLL_MS", "200".into()));
        let host = BuildHost {
            machine,
            server: org.server.url.clone(),
            running: None,
        };
        let token = org.server_admin(&["hosts", "token"]);
        let token = token.lines().next().expect("a token");
        host.machine
            .preci(&["login", &host.server, "--enroll-token", token]);

        let listed = org.server_admin(&["hosts", "list"]);
        let line = listed.lines().find(|line| line.contains(HOST_NAME));
        let id = line.and_then(|line| line.split_whitespace().next());
        let id = id.unwrap_or_else(|| panic!("the host isn't listed: {listed}"));
        let mut assign = vec!["hosts", "assign", id, "--label", "big"];
        for repo in repos {
            assign.extend(["--repo", repo]);
        }
        org.server_admin(&assign);

        // The operator agrees at a terminal, for each repo by name.
        let mut trust = host.machine.command(&host.machine.preci);
        trust.args(["host", "trust", &host.server]);
        for repo in repos {
            trust.args(["--repo", repo]);
        }
        let out = trust
            .current_dir(host.machine.root.path())
            .env("PRECI_TEST_APPROVE_CODE", "amber-fern")
            .stdin(Stdio::null())
            .output()
            .expect("run preci host trust");
        assert!(out.status.success(), "{}", text(&out));
        host
    }

    /// Lets git on this computer find the remote, as on the laptop.
    pub fn can_fetch(&self, repo: &Repo, address: &str) {
        let instead = format!("url.{}.insteadOf", slashes(&repo.bare));
        let root = self.machine.root.path();
        self.machine
            .git_ok(root, &["config", "--global", &instead, address]);
    }

    pub fn runs(&self) -> bool {
        self.running.is_some()
    }

    fn stop_file(&self) -> PathBuf {
        self.machine.root.path().join("stop")
    }

    pub fn log(&self) -> String {
        fs::read_to_string(self.machine.root.path().join("host.log")).unwrap_or_default()
    }

    /// `preci host run`, until [`stop`](Self::stop) or [`kill`](Self::kill).
    pub fn start(&mut self) {
        assert!(self.running.is_none(), "the host runs already");
        let _ = fs::remove_file(self.stop_file());
        let log = fs::File::create(self.machine.root.path().join("host.log")).expect("a log");
        let mut run = self.machine.command(&self.machine.preci);
        run.args(["host", "run", &self.server])
            .current_dir(self.machine.root.path())
            .env("PRECI_TEST_STOP_FILE", self.stop_file())
            .stdin(Stdio::null())
            .stdout(log.try_clone().expect("the log"))
            .stderr(log);
        self.running = Some(quiet(&mut run).spawn().expect("start the build host"));
    }

    /// Ends it the way Ctrl+C does.
    pub fn stop(&mut self) {
        let mut child = self.running.take().expect("the host runs");
        fs::write(self.stop_file(), "").expect("ask the host to stop");
        let ended = until("the build host stops", || {
            child.try_wait().expect("the build host")
        });
        assert!(ended.success(), "{ended}: {}", self.log());
    }

    /// Takes the plug out: neither the host nor its check gets to say anything.
    pub fn kill(&mut self) {
        let mut child = self.running.take().expect("the host runs");
        child.kill().expect("kill the build host");
        child.wait().expect("the build host");
        end_all(&self.machine);
    }
}

impl Drop for BuildHost {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("--- the build host's log ---\n{}", self.log());
        }
        if let Some(child) = &mut self.running {
            let _ = child.kill();
            let _ = child.wait();
        }
        end_all(&self.machine);
    }
}

// ---- processes ----------------------------------------------------------------------------------

/// The processes of one computer of the test: every one whose program or arguments are in its
/// folder, whose name is random. (pid, command line)
pub fn processes(machine: &Machine) -> Vec<(u32, String)> {
    let folder = machine.root.path().file_name().expect("a folder");
    let folder = folder.to_string_lossy();
    #[cfg(windows)]
    let mut list = {
        let mut list = Command::new("powershell");
        // The folder isn't an argument, or this process would find itself.
        list.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-CimInstance Win32_Process | ForEach-Object { \"$($_.ProcessId) $($_.ExecutablePath) $($_.CommandLine)\" }",
        ]);
        list
    };
    #[cfg(unix)]
    let mut list = {
        let mut list = Command::new("ps");
        list.args(["-axww", "-o", "pid=,args="]);
        list
    };
    let out = quiet(&mut list)
        .stdin(Stdio::null())
        .output()
        .expect("list the processes");
    assert!(out.status.success(), "{}", text(&out));
    let found = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = found.lines().collect();
    assert!(lines.len() > 5, "no list of processes: {found}");
    // After the list, so that a process in it that still runs has an entry here.
    #[cfg(unix)]
    let programs = programs();
    lines
        .iter()
        .filter_map(|line| {
            let (pid, command) = line.trim().split_once(' ')?;
            let pid = pid.parse().ok()?;
            let command = command.trim().to_string();
            // `ps` only tells the name a program was started by, such as `heavy-tool`.
            #[cfg(unix)]
            let command = match programs.get(&pid) {
                Some(program) => format!("{program} {command}"),
                None => command,
            };
            Some((pid, command))
        })
        .filter(|(_, command)| command.contains(&*folder))
        .collect()
}

/// Where the program of each process is. Those of other users are left out.
#[cfg(target_os = "linux")]
fn programs() -> std::collections::HashMap<u32, String> {
    let all = fs::read_dir("/proc").expect("the processes").flatten();
    all.filter_map(|entry| {
        let pid = entry.file_name().to_str()?.parse().ok()?;
        let program = fs::read_link(entry.path().join("exe")).ok()?;
        Some((pid, program.to_string_lossy().into_owned()))
    })
    .collect()
}

/// Where the program of each process is. Those of other users are left out.
#[cfg(all(unix, not(target_os = "linux")))]
fn programs() -> std::collections::HashMap<u32, String> {
    // The program and then its libraries. It exits with 1 when it may not look at some process.
    let out = Command::new("lsof")
        .args(["-w", "-n", "-P", "-d", "txt", "-F", "pn"])
        .stdin(Stdio::null())
        .output()
        .expect("list the programs");
    let mut found = std::collections::HashMap::new();
    let mut pid = None;
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some(id) = line.strip_prefix('p') {
            pid = id.parse().ok();
        } else if let (Some(id), Some(name)) = (pid, line.strip_prefix('n')) {
            found.entry(id).or_insert_with(|| name.to_string());
        }
    }
    assert!(!found.is_empty(), "no programs: {}", text(&out));
    found
}

/// Ends every process of a computer. Never panics: it also cleans up after a failed test.
pub fn end_all(machine: &Machine) {
    let started = Instant::now();
    loop {
        let left = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| processes(machine)));
        let Ok(left) = left else { return };
        if left.is_empty() {
            return;
        }
        if started.elapsed() > Duration::from_secs(30) {
            eprintln!("still running: {left:#?}");
            return;
        }
        for (pid, _) in left {
            let pid = pid.to_string();
            #[cfg(windows)]
            let mut kill = {
                let mut kill = Command::new("taskkill");
                kill.args(["/F", "/PID", &pid]);
                kill
            };
            #[cfg(unix)]
            let mut kill = {
                let mut kill = Command::new("kill");
                kill.args(["-9", &pid]);
                kill
            };
            // It may have ended by itself since.
            let _ = quiet(&mut kill).stdin(Stdio::null()).output();
        }
    }
}

/// Waits until a computer has no process left by itself.
#[track_caller]
pub fn all_ended(machine: &Machine) {
    let mut left = Vec::new();
    let started = Instant::now();
    loop {
        left.clear();
        left.extend(processes(machine));
        if left.is_empty() {
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "these processes outlive the test: {left:#?}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}
