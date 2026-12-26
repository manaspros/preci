//! One file per subcommand. A new command adds a variant to [`Commands`], an arm to
//! [`dispatch`], and its own module here.

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use preci_core::git::Repo;

pub mod add;
mod agent_approve;
mod agent_setup;
mod answering_hooks;
pub mod approve;
pub mod ci;
pub mod ci_only;
pub mod clean;
pub mod cores;
pub mod digest;
pub mod doctor;
pub mod explain;
pub mod fix;
pub mod history;
pub mod hook;
pub mod host;
pub mod hosted;
mod in_harness;
pub mod init;
pub mod log;
pub mod login;
pub mod mcp;
pub mod optional;
mod pattern;
mod policies;
pub mod policy;
pub mod policy_workflows;
pub mod propose;
pub mod quarantine;
mod question;
mod refused;
mod rules;
pub mod run;
mod run_command;
pub mod search;
mod secrets;
pub mod setup;
pub mod signoff;
pub mod stats;
pub mod status;
mod store;
pub mod verify;
pub mod wait;
mod words;
mod wsl;

#[derive(Parser, Debug)]
#[command(
    name = "preci",
    version,
    about = "Local CI for coding agents: run your checks before you push."
)]
pub struct Cli {
    /// With no command, preci opens a guided setup.
    #[command(subcommand)]
    pub command: Option<Commands>,
    /// Run one command of your own, and keep it from running the computer out of memory:
    /// `preci -- npm test`. Its output and exit code stay as they are. Exit code 3 means that there is
    /// no result, for example because there was not enough memory.
    // Not behind `preci run`: a permission rule for `preci run` allows the checks of the repo, and must
    // not allow every command.
    #[arg(last = true, value_name = "COMMAND")]
    pub typed: Vec<String>,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Run the checks for this repo.
    Run(run::RunArgs),
    /// Wait for a run to finish and print its digest.
    Wait(wait::WaitArgs),
    /// Serve preci to coding agents over MCP (stdio). Started by the agent, not by hand.
    Mcp,
    /// Show why a hosted GitHub Actions run failed (the part `ci`).
    Ci(ci::CiArgs),
    /// Leave a check that takes too long to hosted CI.
    CiOnly(ci_only::CiOnlyArgs),
    /// Show what preci stopped and skipped (the part `stats`).
    Stats(stats::StatsArgs),
    /// Repair what a formatter or linter found, and run the check again (the part `fix`).
    Fix(fix::FixArgs),
    /// Show the digest of a finished run.
    Digest(digest::DigestArgs),
    /// Find text in the logs of past runs.
    Search(search::SearchArgs),
    /// Show a bounded slice of one check's log.
    Log(log::LogArgs),
    /// Show how one test has done across runs.
    History(history::HistoryArgs),
    /// Show what is wired where and how the last run went.
    Status(status::StatusArgs),
    /// Explain a run, a check or a guard rule in plain language.
    Explain(explain::ExplainArgs),
    /// Approve commands or a run's guard flags. A person does that; where a person allowed it, an
    /// agent approves commands.
    Approve(approve::ApproveArgs),
    /// Detect this repo's checks and save them as `.preci.yml`.
    Init(init::InitArgs),
    /// Choose what preci sets up (the same as running `preci` with no command).
    Setup(setup::SetupArgs),
    /// Limit the cores that checks may use on this computer.
    Cores(cores::CoresArgs),
    /// Check the install and fix what is wrong.
    Doctor(doctor::DoctorArgs),
    /// Add a part of preci: a coding agent, a git hook, shared checks and more.
    Add(add::AddArgs),
    /// Undo `preci add`.
    Remove(add::RemoveArgs),
    /// Entry points that coding agents call.
    #[command(hide = true)]
    Hook(hook::HookArgs),
    /// Show what GitHub Actions does for this repo, and turn the workflows that only check off or on.
    Hosted(hosted::HostedArgs),
    /// Say what the commit status `preci` is, or post it for HEAD.
    Signoff(signoff::SignoffArgs),
    /// Connect this computer to your org's preci server.
    Login(login::LoginArgs),
    /// Disconnect this computer from your org's preci server.
    Logout,
    /// Run the approved checks on a clean copy of a commit and send the signed result.
    Verify(verify::VerifyArgs),
    /// Remove the clean checkouts that `preci verify` keeps for this repo, and copies of shared
    /// checks that no repo here used for 30 days.
    Clean,
    /// Turn your local edit of the checks into a pull request.
    Propose(propose::ProposeArgs),
    /// Work on an org's policy repo.
    Policy(policy::PolicyArgs),
    /// Run checks for other computers of your org.
    Host(host::HostArgs),
    /// Excuse a flaky test in the org's policy, for at most 30 days.
    Quarantine(quarantine::QuarantineArgs),
    /// Fail with a message. preci starts this in place of a check it could not set up.
    #[command(hide = true)]
    InternalFail { message: String },
    /// Ask the remote for its default branch, however long it takes. preci starts this in the
    /// background when a push could not wait for the answer.
    #[command(hide = true)]
    InternalLook,
}

/// Run what the command line asked for and return the process exit code. No command means the
/// guided setup.
pub fn run_cli(cli: Cli) -> i32 {
    #[cfg(debug_assertions)]
    crate::test_root::check();
    crate::machine::enable();
    match cli.command {
        Some(command) => dispatch(command),
        None if !cli.typed.is_empty() => run_command::run_command(cli.typed),
        None => setup::setup(),
    }
}

/// Run a command and return the process exit code.
pub fn dispatch(command: Commands) -> i32 {
    match command {
        Commands::Run(args) => run::run(args),
        Commands::Wait(args) => wait::wait(args),
        Commands::Mcp => mcp::run(),
        Commands::Ci(args) => ci::ci(args),
        Commands::CiOnly(args) => ci_only::ci_only(args),
        Commands::Stats(args) => stats::stats(args),
        Commands::Fix(args) => fix::fix(args),
        Commands::Digest(args) => digest::digest(args),
        Commands::Search(args) => search::search(args),
        Commands::Log(args) => log::log(args),
        Commands::History(args) => history::history(args),
        Commands::Status(args) => status::status(args),
        Commands::Explain(args) => explain::explain(args),
        Commands::Approve(args) => approve::approve(args),
        Commands::Init(args) => init::init(args),
        Commands::Setup(args) => setup::setup_cmd(args),
        Commands::Doctor(args) => doctor::doctor(args),
        Commands::Add(args) => add::add(args),
        Commands::Remove(args) => add::remove_cmd(args),
        Commands::Hook(args) => hook::hook(args),
        Commands::Hosted(args) => hosted::hosted(args),
        Commands::Signoff(args) => signoff::signoff(args),
        Commands::Login(args) => login::login(args),
        Commands::Logout => login::logout(),
        Commands::Verify(args) => verify::verify(args),
        Commands::Clean => clean::clean(),
        Commands::Cores(args) => cores::cores(args),
        Commands::Propose(args) => propose::propose(args),
        Commands::Policy(args) => policy::policy(args),
        Commands::Host(args) => host::host(args),
        Commands::Quarantine(args) => quarantine::quarantine(args),
        Commands::InternalLook => {
            if let Ok(Some(repo)) = open_repo() {
                crate::main_branch::look_patiently(&repo);
            }
            0
        }
        Commands::InternalFail { message } => {
            eprintln!("{message}");
            1
        }
    }
}

pub(crate) const NOT_A_REPO: &str = "preci: this folder is not a git repository, so there is nothing to run. Run `git init`, then `preci init`.";

/// The repo around the current directory. `Ok(None)` when there is none.
pub(crate) fn open_repo() -> anyhow::Result<Option<Repo>> {
    let cwd: PathBuf = std::env::current_dir()?;
    Ok(Repo::discover(&cwd)?)
}

pub(crate) fn runtime() -> tokio::runtime::Runtime {
    // A thread for each core of a large host is more than a sandbox with a limit on processes
    // gives, and preci mostly waits.
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(preci_runner::machine::cores().min(8))
        .enable_all()
        .build()
        .expect("the tokio runtime starts")
}

/// A sandbox that allows no more threads makes Rust panic, in words that say little to a person.
pub fn say_when_threads_run_out() {
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Which thread, where and why stays. A panic of a thread beside the main one does not end
        // preci.
        before(info);
        let payload = info.payload();
        let text = payload.downcast_ref::<String>().map(String::as_str);
        let text = text.or_else(|| payload.downcast_ref::<&str>().copied());
        let ends = std::thread::current().name() == Some("main");
        if let Some(say) = no_threads(text, ends) {
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "{say}");
        }
    }));
}

fn no_threads(panic: Option<&str>, ends_preci: bool) -> Option<String> {
    let text = panic?;
    let refused = text.contains("WouldBlock") || text.contains("Resource temporarily unavailable");
    let so = if ends_preci {
        ", so there is no result"
    } else {
        ""
    };
    (refused && text.contains("thread")).then(|| {
        format!(
            "preci: the system refused to start another thread{so}. Raise the limit on processes \
             of this sandbox (`docker run --pids-limit`, `ulimit -u`), then run the same command \
             again"
        )
    })
}

/// What went wrong, and `preci doctor` as the next step when the text has none.
pub(crate) fn with_doctor(e: &anyhow::Error) -> String {
    preci_core::git::with_next_step(&format!("{e:#}"), "Run `preci doctor`.")
}

#[cfg(test)]
mod no_threads_tests {
    use super::no_threads;

    /// What std and tokio say at a limit on processes, and nothing else.
    #[test]
    fn a_panic_for_lack_of_threads_reads_as_one_sentence() {
        for text in [
            "failed to spawn thread: Os { code: 11, kind: WouldBlock, message: \"Resource temporarily unavailable\" }",
            "OS can't spawn worker thread: Resource temporarily unavailable (os error 11)",
        ] {
            let said = no_threads(Some(text), true).unwrap();
            assert!(
                said.contains("no result") && said.contains("then run"),
                "{said}"
            );
            // preci goes on, and may well have a result.
            let said = no_threads(Some(text), false).unwrap();
            assert!(!said.contains("no result"), "{said}");
        }
        assert_eq!(no_threads(Some("index out of bounds"), true), None);
        assert_eq!(no_threads(None, true), None);
    }

    /// The panic itself, with its place, is still printed.
    #[test]
    fn the_first_hook_still_hears_a_panic() {
        static HEARD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        const TEXT: &str = "failed to spawn thread: WouldBlock";
        std::panic::set_hook(Box::new(|info| {
            if info.payload_as_str() == Some(TEXT) {
                HEARD.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }));
        super::say_when_threads_run_out();
        assert!(std::thread::spawn(|| panic!("{}", TEXT)).join().is_err());
        drop(std::panic::take_hook());
        assert!(HEARD.load(std::sync::atomic::Ordering::SeqCst));
    }
}
