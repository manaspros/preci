//! The guided setup: what `preci` does when run with no arguments (also `preci setup`).
//!
//! On a terminal it shows a checklist of the parts to wire in and applies the ones chosen,
//! through the part registry ([`crate::parts`]), the same code `preci add` runs. Anywhere else (an
//! agent, CI, a pipe) it prints the same plan as commands to copy and exits 0.

use std::io::IsTerminal;

use clap::Args;
use dialoguer::MultiSelect;
use preci_agents::Part as _;
use preci_agents::claude::ClaudePart;
use preci_agents::claude_like;
use preci_agents::codex::CodexPart;
use preci_agents::copilot::CopilotPart;
use preci_agents::cursor::CursorPart;
use preci_core::config::{CheckKind, Where};

use crate::install_state::{Installed, PartState, look};
use crate::parts::{self, AddOpts, PartDef, PartOutcome, Status};
use crate::ux::{copy, theme};

/// The parts the setup screen offers, in the order it shows them. (`flaky` is on by default and
/// has no checkbox; `preci remove flaky` turns it off.)
pub const SCREEN_PARTS: [&str; 12] = [
    "claude", "mcp", "guard", "codex", "git-hook", "signoff", "copilot", "cursor", "ci", "stats",
    "fix", "memory",
];

/// The parts that are only a setting of preci's own.
const SWITCHES: [&str; 5] = ["guard", "signoff", "ci", "stats", "fix"];

/// What setup learned about this folder and machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detection {
    /// Whether the current folder is inside a git repository.
    pub in_repo: bool,
    /// The kind of project, for example `Node`.
    pub project: Option<&'static str>,
    /// The names of the checks that run on this computer, in order.
    pub checks: Vec<String>,
    /// The names of the others that preci found, which only hosted CI runs.
    pub hosted_only: Vec<String>,
    /// All that preci found, also the steps that are no checks.
    pub found: Vec<preci_discover::DiscoveredCheck>,
    /// Whether the `claude` command is installed.
    pub claude: bool,
    /// Whether Codex is installed.
    pub codex: bool,
    /// Whether the Copilot CLI is installed.
    pub copilot: bool,
    /// Whether Cursor is installed.
    pub cursor: bool,
    /// The other agents that preci knows, as (name, title).
    pub others: Vec<(&'static str, &'static str)>,
}

impl Detection {
    /// Whether an agent is here that reads the skill of the part `skill`.
    pub fn reads_skill(&self) -> bool {
        self.codex || self.copilot || self.cursor || !self.others.is_empty()
    }
}

/// Look at the current folder and the machine.
pub fn detect() -> Detection {
    let repo = super::open_repo().ok().flatten();
    let mut checks = Vec::new();
    let mut hosted_only = Vec::new();
    let mut all = Vec::new();
    let mut project = None;
    if let Some(repo) = &repo {
        project = project_kind(&repo.root);
        match preci_discover::discover(repo) {
            Ok(mut found) => {
                all.clone_from(&found);
                found.retain(|c| c.is_check());
                // Name them in the order a person thinks of them: lint, types, tests, build.
                found.sort_by_key(|c| match c.def.kind {
                    CheckKind::Lint => 0,
                    CheckKind::Typecheck => 1,
                    CheckKind::Test => 2,
                    CheckKind::Eval => 3,
                    CheckKind::Build => 4,
                    CheckKind::Other => 5,
                });
                for c in found {
                    match c.def.r#where {
                        Where::Remote => hosted_only.push(c.name),
                        _ => checks.push(c.name),
                    }
                }
            }
            Err(e) => eprintln!("preci: {e} Run `preci doctor` for details."),
        }
    }
    Detection {
        in_repo: repo.is_some(),
        project,
        checks,
        hosted_only,
        found: all,
        claude: ClaudePart::new(false).cli_found(),
        codex: CodexPart::new().detect(),
        copilot: CopilotPart::new().detect(),
        cursor: CursorPart::new().detect(),
        others: {
            let like = claude_like::ALL.iter().filter(|like| like.found());
            let like = like.map(|like| (like.name, like.title));
            like.chain(preci_agents::skill::readers()).collect()
        },
    }
}

/// The kind of project a folder holds, judged by its marker files.
pub fn project_kind(root: &std::path::Path) -> Option<&'static str> {
    const MARKERS: [(&str, &str); 9] = [
        ("package.json", "Node"),
        ("Cargo.toml", "Rust"),
        ("go.mod", "Go"),
        ("pyproject.toml", "Python"),
        ("requirements.txt", "Python"),
        ("setup.py", "Python"),
        ("Gemfile", "Ruby"),
        ("pom.xml", "Java"),
        ("build.gradle", "Java"),
    ];
    MARKERS
        .iter()
        .find(|(file, _)| root.join(file).is_file())
        .map(|(_, kind)| *kind)
}

/// How many check names the `Found:` line lists before it says "+N more".
const NAMES_SHOWN: usize = 5;

/// The `Found:` line, for example
/// `Found: Node project · 3 checks (lint, typecheck, test) · Claude Code installed`.
pub fn found_line(d: &Detection) -> String {
    let mut segments: Vec<String> = Vec::new();
    if !d.in_repo {
        segments.push("not inside a git repository".into());
    } else {
        if let Some(kind) = d.project {
            segments.push(format!("{kind} project"));
        }
        let hosted = d.hosted_only.len();
        let here = match d.checks.len() {
            0 if hosted > 0 => "no checks for this computer".into(),
            0 => "no checks found yet, so pushes are not checked".into(),
            n => {
                let mut names = d
                    .checks
                    .iter()
                    .take(NAMES_SHOWN)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                if n > NAMES_SHOWN {
                    names.push_str(&format!(", +{} more", n - NAMES_SHOWN));
                }
                let word = if n == 1 { "check" } else { "checks" };
                format!("{n} {word} ({names})")
            }
        };
        segments.push(match hosted {
            0 => here,
            n if d.checks.is_empty() => {
                format!("{here}, {n} more only in hosted CI, so pushes are not checked yet")
            }
            n => format!("{here}, {n} more only in hosted CI"),
        });
    }
    let agents: Vec<&str> = [
        (d.claude, "Claude Code"),
        (d.codex, "Codex"),
        (d.copilot, "Copilot CLI"),
        (d.cursor, "Cursor"),
    ]
    .into_iter()
    .filter_map(|(found, name)| found.then_some(name))
    .chain(d.others.iter().map(|(_, title)| *title))
    .collect();
    segments.push(match agents.split_last() {
        None => "no coding agent found".into(),
        Some((only, [])) => format!("{only} installed"),
        Some((last, rest)) => format!("{} and {last} installed", rest.join(", ")),
    });
    format!("Found: {}", segments.join(" · "))
}

/// Which checkboxes start ticked, one per [`SCREEN_PARTS`] entry. A part already set up is ticked
/// too. Claude Code is ticked when its command is found; Codex only when it is found and Claude
/// Code is not; Test guard always; Search tools when either agent is found; the git hook in a repo,
/// so that every push is checked, whoever makes it. The beta agents are never ticked for the person.
pub fn screen_defaults(d: &Detection, installed: &[&str]) -> Vec<bool> {
    SCREEN_PARTS
        .iter()
        .map(|name| {
            installed.contains(name)
                || match *name {
                    "claude" => d.claude,
                    // The search tools need an agent to register in.
                    "mcp" => d.claude || d.codex,
                    "guard" => true,
                    "codex" => d.codex && !d.claude,
                    "git-hook" => d.in_repo,
                    _ => false,
                }
        })
        .collect()
}

fn screen_part(name: &str) -> &'static PartDef {
    parts::by_name(name).expect("every screen part is in the registry")
}

/// The top of the screen: the tagline and the `Found:` line, each followed by a blank line.
pub fn render_header(d: &Detection) -> String {
    format!("{}\n\n{}\n\n", copy::TAGLINE, found_line(d))
}

/// The screen from the question down, as it stands once the choice is made: the question, the
/// rows with `checked` ticked, one blank line, `✓ Done` and the undo line. That is all when every
/// chosen part is installed and none needs more from the person. When a part failed, a
/// `Could not set up:` line for each (with its snippet, when it has one) and what is set up all
/// the same take the place of `✓ Done`. Otherwise one blank line and then, as needed:
/// `One more step:` with each step still to do; a line per part left as it is. `✓ Done` is left
/// out, too, when nothing chosen works now, or only switches that were already on. No trailing
/// newline. The terminal path prints this after Enter.
pub fn render_tail(checked: &[bool], outcome: &Outcome) -> String {
    let mut lines: Vec<String> = vec![copy::QUESTION.to_string()];
    for (name, on) in SCREEN_PARTS.iter().zip(checked) {
        let part = screen_part(name);
        lines.push(copy::item_line(*on, part.title, part.description));
    }
    lines.push(String::new());
    for f in &outcome.failed {
        // Only then is the name free, or the like. The part itself is still to be added.
        let then = if f.fix.starts_with("preci ") {
            String::new()
        } else {
            format!(", then: preci add {}", f.part)
        };
        lines.push(format!(
            "Could not set up: {} — {}. Run: {}{then}",
            f.part, f.reason, f.fix
        ));
        lines.extend(f.detail.lines().map(str::to_string));
    }
    if !outcome.failed.is_empty() {
        let works = outcome.working(checked);
        if !works.is_empty() {
            lines.push(format!("These are set up: {}.", works.join(", ")));
        }
    } else if outcome.something_installed(checked) {
        lines.push(copy::DONE.to_string());
    } else {
        lines.push("Nothing new to set up: what you ticked was already on.".to_string());
    }
    lines.push(copy::UNDO.to_string());
    let mut extra: Vec<String> = Vec::new();
    if !outcome.steps.is_empty() {
        extra.push("One more step:".to_string());
        extra.extend(outcome.steps.iter().map(|s| format!("  {s}")));
    }
    for part in &outcome.left {
        extra.push(format!(
            "Left as it is: {part} is already set up. Remove it with `preci remove {part}`."
        ));
    }
    if !extra.is_empty() {
        lines.push(String::new());
        lines.extend(extra);
    }
    lines.join("\n")
}

/// The whole screen as text: [`render_header`] and [`render_tail`].
pub fn render_screen(d: &Detection, checked: &[bool]) -> String {
    format!(
        "{}{}",
        render_header(d),
        render_tail(checked, &Outcome::default())
    )
}

/// The plan as commands, for when there is nobody to ask. Each command can be pasted as is: the
/// description after it is a shell comment. What is `installed` is named apart from them.
pub fn plan_text(d: &Detection, installed: &[&str], why: CannotAsk) -> String {
    let ticked = screen_defaults(d, &[]);
    let lines = |want: bool| -> String {
        let parts = SCREEN_PARTS.iter().zip(&ticked);
        parts
            .filter(|(name, on)| **on == want && !installed.contains(*name))
            .map(|(name, _)| {
                let what = screen_part(name).description;
                format!("  {:<22}# {what}\n", format!("preci add {name}"))
            })
            .collect()
    };
    let mut out = String::new();
    out.push_str(copy::TAGLINE);
    out.push_str("\n\n");
    out.push_str(&found_line(d));
    out.push_str("\n\n");
    out.push_str(&match why.way_out("preci setup") {
        None => "There is no terminal to ask in, so here is the setup as commands.\n".to_string(),
        Some(way_out) => {
            format!("Here is the setup as commands, because {why}. {way_out}\n")
        }
    });
    let on = parts::ALL.iter().map(|p| p.name);
    let on: Vec<&str> = on.filter(|name| installed.contains(name)).collect();
    if !on.is_empty() {
        out.push_str(&format!("\nAlready on: {}.\n", on.join(", ")));
    }
    let recommended = lines(true);
    if !recommended.is_empty() {
        out.push_str(&format!("\nRecommended:\n\n{recommended}"));
    }
    out.push_str("\nOptional:\n\n");
    out.push_str(&lines(false));
    out.push_str(&more_parts(installed));
    out.push_str(
        "\nA coding agent can do all of this: `preci setup --agent` prints the choices as JSON.\n",
    );
    out.push_str(
        "Save the checks preci found with `preci init`, and check the setup any time with `preci doctor`.\n",
    );
    out.push_str(copy::UNDO);
    out.push('\n');
    out
}

/// The parts that have no checkbox, as commands.
fn more_parts(on: &[&str]) -> String {
    let others = parts::ALL
        .iter()
        .filter(|p| !SCREEN_PARTS.contains(&p.name) && !on.contains(&p.name));
    others
        .map(|part| {
            let note = match part.name {
                "shared" => "; put its name behind, as in acme/ci-checks",
                _ => "",
            };
            let command = format!("preci add {}", part.name);
            format!("  {command:<22}# {}{note}\n", part.description)
        })
        .collect()
}

/// Why preci can't ask a person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CannotAsk {
    /// Stdin or stdout is not a terminal.
    NoTerminal,
    /// This variable says that a coding agent started preci.
    Agent(&'static str),
}

impl CannotAsk {
    /// What to say to a person who sits at a terminal all the same. `command` is what they ran.
    pub fn way_out(self, command: &str) -> Option<String> {
        let CannotAsk::Agent(name) = self else {
            return None;
        };
        Some(format!(
            "To be asked, open a terminal that no agent started, or unset {name} in yours, and run `{command}` there."
        ))
    }
}

/// The reason as in "because ...".
impl std::fmt::Display for CannotAsk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CannotAsk::NoTerminal => write!(f, "there is no terminal to ask in"),
            CannotAsk::Agent(name) => {
                write!(f, "{name} is set, so a coding agent may have started it")
            }
        }
    }
}

/// `None` when a person can answer prompts: stdin and stdout are terminals and no coding agent's
/// environment variable is set.
pub fn cannot_ask(
    stdin_tty: bool,
    stdout_tty: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<CannotAsk> {
    if !(stdin_tty && stdout_tty) {
        return Some(CannotAsk::NoTerminal);
    }
    preci_core::agent::variable(env).map(CannotAsk::Agent)
}

/// [`cannot_ask`] for this process.
pub fn cannot_ask_now() -> Option<CannotAsk> {
    cannot_ask(
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
        &|n| std::env::var(n).ok(),
    )
}

/// A part that did not get installed (or turned off).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub part: &'static str,
    /// Why, in one line.
    pub reason: String,
    /// The command to run once it is dealt with.
    pub fix: String,
    /// Text that goes under the line, such as the snippet for another hook manager.
    pub detail: String,
}

/// What applying a selection did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Parts that were set up (or turned off, for the guard) now.
    pub changed: Vec<&'static str>,
    /// Ticked parts that were already set up.
    pub already: Vec<&'static str>,
    /// Parts that did not get installed.
    pub failed: Vec<Failure>,
    /// Parts that are set up but were unticked: preci leaves them, and says how to remove them.
    pub left: Vec<&'static str>,
    /// What still has to be done by hand for the installed parts to work.
    pub steps: Vec<String>,
}

impl Outcome {
    /// Whether something ticked works now. A switch that was already on does not count, and a
    /// part turned off (the unticked guard) installs nothing. The empty outcome is the screen
    /// before anything was applied, which shows how it will end.
    pub fn something_installed(&self, checked: &[bool]) -> bool {
        let new = |name: &&str| !self.already.contains(name) || !SWITCHES.contains(name);
        *self == Outcome::default() || self.working(checked).iter().any(new)
    }

    /// The ticked parts that work now.
    fn working(&self, checked: &[bool]) -> Vec<&'static str> {
        let ticked = |name: &&str| {
            let mut rows = SCREEN_PARTS.iter().zip(checked);
            rows.any(|(n, on)| *on && n == name)
        };
        let all = self.already.iter().chain(&self.changed);
        all.copied().filter(ticked).collect()
    }
}

/// A command's error as one line: lines joined, spaces collapsed, no trailing full stop, at most
/// 200 characters. The screen ends the line with its own `Run:`, so a last sentence that only
/// says what to run is dropped. A longer text loses whole sentences from the end first.
pub fn one_line(reason: &str) -> String {
    let joined = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut joined = joined.trim_end_matches('.');
    if let Some((rest, last)) = joined.rsplit_once(". ")
        && ["Run ", "Then run ", "Fix ", "Remove "]
            .iter()
            .any(|w| last.starts_with(w))
    {
        joined = rest;
    }
    while joined.chars().count() > 200
        && let Some((rest, _)) = joined.rsplit_once(". ")
    {
        joined = rest;
    }
    if joined.chars().count() > 200 {
        let cut: String = joined.chars().take(199).collect();
        format!("{cut}…")
    } else {
        joined.to_string()
    }
}

/// Apply the ticked parts. A part already set up is skipped; one that fails does not stop the
/// rest. The guard is on by default, so unticking it turns it off. Any other part that is set up
/// and unticked stays (removing is `preci remove`, on purpose).
///
/// `add` and `remove` install or remove one part and return what happened.
pub fn apply_selection(
    checked: &[bool],
    installed: &[&str],
    add: &mut dyn FnMut(&'static PartDef) -> PartOutcome,
    remove: &mut dyn FnMut(&'static PartDef) -> PartOutcome,
) -> Outcome {
    let mut out = Outcome::default();
    let record = |out: &mut Outcome, part: &'static PartDef, o: PartOutcome, fix: String| {
        let fix = o.fix.unwrap_or(fix);
        match o.status {
            Status::Installed | Status::Removed => {
                out.changed.push(part.name);
                out.steps.extend(o.next_steps);
            }
            Status::AlreadyInstalled => out.already.push(part.name),
            Status::NotInstalled { reason, fix } => out.failed.push(Failure {
                part: part.name,
                reason: one_line(&reason),
                fix,
                detail: o.detail,
            }),
            Status::Failed { reason } => out.failed.push(Failure {
                part: part.name,
                reason: one_line(&reason),
                fix,
                detail: String::new(),
            }),
        }
    };
    for (name, on) in SCREEN_PARTS.iter().zip(checked) {
        let part = screen_part(name);
        let is_on = installed.contains(name);
        match (*on, is_on) {
            (true, false) => {
                let o = add(part);
                record(&mut out, part, o, format!("preci add {}", part.name));
            }
            (false, true) if part.name == "guard" => {
                let o = remove(part);
                record(&mut out, part, o, format!("preci remove {}", part.name));
            }
            (false, true) => out.left.push(part.name),
            (true, true) => out.already.push(part.name),
            _ => {}
        }
    }
    out
}

/// Stands in for the menu choice (part names, comma separated) so tests can run the whole setup
/// without a terminal. Debug builds only.
fn test_selection() -> Option<Vec<bool>> {
    if !cfg!(debug_assertions) {
        return None;
    }
    let names = std::env::var("PRECI_TEST_SETUP_SELECTION").ok()?;
    Some(
        SCREEN_PARTS
            .iter()
            .map(|p| names.split(',').any(|n| n == *p))
            .collect(),
    )
}

#[derive(Args, Debug)]
pub struct SetupArgs {
    /// For coding agents: print what was found and which parts exist as JSON, and never ask.
    #[arg(long)]
    pub agent: bool,
    /// With `--agent`: the parts to install, comma-separated. Without `--yes` nothing changes.
    #[arg(long, value_delimiter = ',', requires = "agent")]
    pub parts: Vec<String>,
    /// With `--agent --parts`: install them.
    #[arg(long, requires = "agent")]
    pub yes: bool,
}

pub fn setup_cmd(args: SetupArgs) -> i32 {
    if args.agent {
        super::agent_setup::setup(&args.parts, args.yes)
    } else {
        setup()
    }
}

/// `preci` with no arguments.
pub fn setup() -> i32 {
    let now = match super::add::install_ctx().and_then(|ctx| Ok(look(&ctx)?)) {
        Ok(now) => now,
        Err(e) => {
            eprintln!("preci: {e:#}");
            return 1;
        }
    };
    let installed: Vec<&str> = now
        .parts
        .iter()
        .filter(|p| p.on)
        .map(|p| p.def.name)
        .collect();
    let d = detect();

    if let Some(checked) = test_selection() {
        print!("{}", render_header(&d));
        return apply_and_ask(&checked, &now);
    }
    if let Some(why) = cannot_ask_now() {
        // A part that is on but broken is worth adding again.
        let fine = now.parts.iter().filter(|p| p.on && p.problems.is_empty());
        let fine: Vec<&str> = fine.map(|p| p.def.name).collect();
        print!("{}", plan_text(&d, &fine, why));
        print_likely(&d);
        return 0;
    }

    theme::init();
    print!("{}", render_header(&d));
    print_likely(&d);
    let defaults = screen_defaults(&d, &installed);
    let term = console::Term::stdout();
    let width = usize::from(term.size().1);
    let items: Vec<String> = SCREEN_PARTS
        .iter()
        .map(|name| {
            let p = screen_part(name);
            fit(&copy::item_text(p.title, p.description), width, 5)
        })
        .collect();
    let picked = MultiSelect::with_theme(&theme::theme())
        .with_prompt(fit(copy::QUESTION, width, 0))
        .items(&items)
        .defaults(&defaults)
        .report(false)
        .interact_on_opt(&term);
    let picked = match picked {
        Ok(Some(p)) => p,
        Ok(None) => return cancelled(),
        Err(dialoguer::Error::IO(e)) if e.kind() == std::io::ErrorKind::Interrupted => {
            return cancelled();
        }
        Err(e) => {
            eprintln!(
                "preci: could not show the setup menu ({e}). Run `preci` in a normal terminal, or use the commands from `preci | cat`."
            );
            return 1;
        }
    };
    let checked: Vec<bool> = (0..SCREEN_PARTS.len())
        .map(|i| picked.contains(&i))
        .collect();
    let any_on = installed.iter().any(|name| SCREEN_PARTS.contains(name));
    if !checked.iter().any(|c| *c) && !any_on {
        println!("\nNothing ticked, so nothing changed. Run `preci` again any time.");
        return 0;
    }

    // The menu is cleared when Enter is pressed.
    apply_and_ask(&checked, &now)
}

/// Names the checks that are likely heavy. `preci init` offers to leave them to hosted CI.
fn print_likely(d: &Detection) {
    let Ok(Some(repo)) = super::open_repo() else {
        return;
    };
    let likely = crate::heavy::likely(&repo.root, &d.found);
    if !likely.is_empty() {
        println!("\n{}", crate::heavy::likely_text(&likely).trim_end());
    }
}

/// The parts first, then where CI should run. The answer to that changes nothing about the parts.
fn apply_and_ask(checked: &[bool], now: &Installed) -> i32 {
    let code = apply_and_show(checked, now);
    super::hosted::ask_where();
    code
}

/// Apply the choice and print what stands from the question down. Parts are applied without
/// their own output, so the final screen is exactly [`render_tail`].
///
/// A part that is there but does not work as it should (its entries are gone, the MCP server is
/// not registered) is installed again when it is ticked, so the job is finished or the reason is
/// shown again. Files the user changed are left alone. In the end each ticked part has to work,
/// whatever its add said.
///
/// On a terminal each part is named as it starts, because `claude` alone takes seconds.
fn apply_and_show(checked: &[bool], now: &Installed) -> i32 {
    let ticked = |name: &str| {
        let mut parts = SCREEN_PARTS.iter().zip(checked);
        parts.any(|(n, on)| *n == name && *on)
    };
    let installed: Vec<&str> = now
        .parts
        .iter()
        .filter(|p| p.on && (p.problems.is_empty() || !ticked(p.def.name)))
        .map(|p| p.def.name)
        .collect();
    let opts = AddOpts {
        keep_changed: true,
        ..AddOpts::default()
    };
    let live = std::io::stdout().is_terminal();
    let say = |doing: &str, part: &PartDef| {
        if live {
            println!("{doing} {}…", part.title);
        }
    };
    let mut outcome = apply_selection(
        checked,
        &installed,
        &mut |p| {
            say("Setting up", p);
            p.add(opts)
        },
        &mut |p| {
            say("Turning off", p);
            p.remove(false)
        },
    );
    if live && !(outcome.changed.is_empty() && outcome.failed.is_empty()) {
        println!();
    }
    if let Ok(after) = super::add::install_ctx().and_then(|ctx| Ok(look(&ctx)?)) {
        for part in &after.parts {
            let name = part.def.name;
            let claimed = outcome.changed.contains(&name) || outcome.already.contains(&name);
            if !claimed || !ticked(name) || part.works {
                continue;
            }
            outcome.changed.retain(|n| *n != name);
            outcome.already.retain(|n| *n != name);
            let (reason, fix) = why_not_working(part);
            outcome.failed.push(Failure {
                part: name,
                reason,
                fix,
                detail: String::new(),
            });
        }
    }
    println!("{}", render_tail(checked, &outcome));
    println!("{}", copy::MORE);
    exit_code(&outcome)
}

/// What to say of a part that was set up and doesn't work: the reason in one line, and the fix.
pub(super) fn why_not_working(part: &PartState) -> (String, String) {
    let name = part.def.name;
    match part.problems.first() {
        None => (
            "it was set up, but it is not there afterwards".to_string(),
            "preci doctor".to_string(),
        ),
        Some(p) => (
            one_line(p.message.trim_start_matches(&format!("{name}: "))),
            p.fix.clone(),
        ),
    }
}

/// Setup exits 1 when any part did not get installed (or turned off), else 0.
pub fn exit_code(outcome: &Outcome) -> i32 {
    i32::from(!outcome.failed.is_empty())
}

/// `text` cut to one line of a terminal `width` columns wide, after `lead` columns. The menu
/// redraws itself by moving up one line per row, so a row that wraps garbles it.
fn fit(text: &str, width: usize, lead: usize) -> String {
    // Some terminals wrap as soon as the last column is filled.
    let room = width.saturating_sub(lead + 1).max(1);
    console::truncate_str(text, room, "…").into_owned()
}

fn cancelled() -> i32 {
    println!("\nNothing changed. Run `preci` again whenever you are ready.");
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn det(claude: bool, codex: bool) -> Detection {
        Detection {
            in_repo: true,
            project: Some("Node"),
            checks: vec!["lint".into(), "typecheck".into(), "test".into()],
            hosted_only: vec![],
            found: vec![],
            claude,
            codex,
            copilot: false,
            cursor: false,
            others: vec![],
        }
    }

    fn ticked(d: &Detection) -> Vec<&'static str> {
        SCREEN_PARTS
            .iter()
            .zip(screen_defaults(d, &[]))
            .filter(|(_, on)| *on)
            .map(|(n, _)| *n)
            .collect()
    }

    #[test]
    fn found_line_lists_project_checks_and_agents() {
        assert_eq!(
            found_line(&det(true, false)),
            "Found: Node project · 3 checks (lint, typecheck, test) · Claude Code installed"
        );
        assert_eq!(
            found_line(&det(true, true)),
            "Found: Node project · 3 checks (lint, typecheck, test) · Claude Code and Codex installed"
        );
        let mut d = det(false, false);
        d.project = None;
        d.checks = vec!["test".into()];
        assert_eq!(
            found_line(&d),
            "Found: 1 check (test) · no coding agent found"
        );
        d.checks.clear();
        assert!(found_line(&d).contains("no checks found yet"));
        d.checks = (1..=8).map(|i| format!("c{i}")).collect();
        assert!(
            found_line(&d).contains("8 checks (c1, c2, c3, c4, c5, +3 more)"),
            "{}",
            found_line(&d)
        );
        d.hosted_only = vec!["ship".into(), "sign".into()];
        assert!(found_line(&d).contains("+3 more), 2 more only in hosted CI ·"));
        d.checks.clear();
        assert!(found_line(&d).contains(": no checks for this computer, 2 more only in hosted CI"));
        d.in_repo = false;
        assert_eq!(
            found_line(&d),
            "Found: not inside a git repository · no coding agent found"
        );
    }

    #[test]
    fn defaults_follow_what_is_installed() {
        assert_eq!(
            ticked(&det(true, false)),
            ["claude", "mcp", "guard", "git-hook"]
        );
        assert_eq!(
            ticked(&det(false, true)),
            ["mcp", "guard", "codex", "git-hook"]
        );
        // Codex is the default only when Claude Code is missing.
        assert_eq!(
            ticked(&det(true, true)),
            ["claude", "mcp", "guard", "git-hook"]
        );
        // Search tools need an agent to register in.
        assert_eq!(ticked(&det(false, false)), ["guard", "git-hook"]);
        // The hook belongs to a repo.
        let mut outside = det(true, false);
        outside.in_repo = false;
        assert_eq!(ticked(&outside), ["claude", "mcp", "guard"]);
        // Parts that are already set up start ticked.
        let on = screen_defaults(&det(false, false), &["signoff", "git-hook"]);
        assert_eq!(
            on,
            [
                false, false, true, false, true, true, false, false, false, false, false, false
            ]
        );
    }

    fn installed_ok() -> PartOutcome {
        PartOutcome::new(Status::Installed)
    }

    fn not_installed(reason: &str, fix: &str) -> PartOutcome {
        PartOutcome::new(Status::NotInstalled {
            reason: reason.into(),
            fix: fix.into(),
        })
    }

    /// Apply `checked` with `results` standing in for each part's add (by name; Installed when
    /// not listed).
    fn run(checked: &[bool], installed: &[&str], results: Vec<(&str, PartOutcome)>) -> Outcome {
        let mut add = |p: &'static PartDef| {
            results
                .iter()
                .find(|(n, _)| *n == p.name)
                .map_or_else(installed_ok, |(_, o)| o.clone())
        };
        let mut remove = |p: &'static PartDef| {
            results
                .iter()
                .find(|(n, _)| *n == format!("remove {}", p.name))
                .map_or_else(|| PartOutcome::new(Status::Removed), |(_, o)| o.clone())
        };
        apply_selection(checked, installed, &mut add, &mut remove)
    }

    #[test]
    fn a_failing_part_does_not_stop_the_rest() {
        let checked = [true, true, true, false, false, true];
        let mut tried = Vec::new();
        let out = apply_selection(
            &checked,
            &[],
            &mut |p| {
                tried.push(p.name);
                if p.name == "mcp" {
                    PartOutcome::failed("it broke.\nsecond line".to_string())
                } else {
                    installed_ok()
                }
            },
            &mut |_| PartOutcome::new(Status::Removed),
        );
        assert_eq!(tried, ["claude", "mcp", "guard", "signoff"]);
        assert_eq!(out.failed.len(), 1);
        assert_eq!(out.failed[0].part, "mcp");
        assert_eq!(out.failed[0].reason, "it broke. second line");
        assert_eq!(out.failed[0].fix, "preci add mcp");
        assert_eq!(out.changed, ["claude", "guard", "signoff"]);
    }

    #[test]
    fn installed_parts_are_skipped_unticked_guard_turns_off_others_stay() {
        let checked = [false, true, false, false, true, false];
        let mut added = Vec::new();
        let mut removed = Vec::new();
        let out = apply_selection(
            &checked,
            &["claude", "mcp", "guard"],
            &mut |p| {
                added.push(p.name);
                installed_ok()
            },
            &mut |p| {
                removed.push(p.name);
                PartOutcome::new(Status::Removed)
            },
        );
        assert_eq!(added, ["git-hook"], "mcp was already installed");
        assert_eq!(removed, ["guard"]);
        assert_eq!(out.left, ["claude"]);
        assert_eq!(out.changed, ["guard", "git-hook"]);
        assert_eq!(out.already, ["mcp"]);
    }

    #[test]
    fn one_line_joins_and_caps_an_error() {
        assert_eq!(one_line("a\n  b   c."), "a b c");
        let long = "x".repeat(500);
        let cut = one_line(&long);
        assert_eq!(cut.chars().count(), 200);
        assert!(cut.ends_with('…'));
    }

    const BRIEF_TAIL: &str = "What should preci set up?  (space to toggle, enter to confirm)
 [x] Claude Code   run checks when Claude pushes or opens a PR
 [x] Search tools  let agents search full logs instead of reading them
 [x] Test guard    warn when tests are skipped or deleted
 [ ] Codex         same, for Codex
 [x] Git hook      run checks on every git push (humans too)
 [ ] Signoff       show reviewers on GitHub that the checks passed
 [ ] Copilot CLI   same, for Copilot CLI (beta)
 [ ] Cursor        same, for Cursor (beta)
 [ ] CI failures   a short digest of a failed GitHub Actions run, through gh
 [ ] Savings       count what preci stopped and skipped, on this computer only
 [ ] Fixes         repair what a formatter or linter found, with a way back
 [ ] Safe builds   keep Claude's own builds and tests from filling the memory

✓ Done. Try it: ask Claude to push a change — or run `preci run` now.
Undo anything with `preci remove <part>`.";

    #[test]
    fn the_screen_after_enter_is_the_brief_line_for_line() {
        let d = det(true, false);
        let checked = screen_defaults(&d, &[]);
        // Nothing to apply: no extra lines, one blank line before Done.
        let tail = render_tail(&checked, &Outcome::default());
        assert_eq!(tail, BRIEF_TAIL);
        // The whole screen is the header plus that tail.
        let full = render_screen(&d, &checked);
        assert!(full.starts_with(
            "preci — checks your code before CI does\n\nFound: Node project · 3 checks (lint, typecheck, test) · Claude Code installed\n\n"
        ));
        assert!(full.ends_with(BRIEF_TAIL));
        // Parts that applied fine change nothing on screen.
        let applied = Outcome {
            changed: vec!["claude", "mcp", "guard"],
            ..Outcome::default()
        };
        assert_eq!(render_tail(&checked, &applied), BRIEF_TAIL);
    }

    fn tail_of(checked: &[bool], out: &Outcome) -> String {
        render_tail(checked, out)
    }

    #[test]
    fn default_success_is_the_brief_and_exits_zero() {
        let checked = screen_defaults(&det(true, false), &["guard"]);
        let out = run(&checked, &["guard"], vec![]);
        assert_eq!(tail_of(&checked, &out), BRIEF_TAIL);
        assert_eq!(exit_code(&out), 0);
    }

    #[test]
    fn codex_adds_its_trust_step() {
        let mut checked = vec![false; 6];
        checked[3] = true;
        let mut codex = installed_ok();
        codex.next_steps.push(crate::cmd::add::CODEX_STEP.into());
        let out = run(&checked, &[], vec![("codex", codex)]);
        let tail = tail_of(&checked, &out);
        assert!(tail.contains("✓ Done."), "{tail}");
        assert!(
            tail.ends_with(&format!(
                "Undo anything with `preci remove <part>`.\n\nOne more step:\n  {}",
                crate::cmd::add::CODEX_STEP
            )),
            "{tail}"
        );
        assert!(tail.contains("/hooks"));
        assert_eq!(exit_code(&out), 0, "a step to do is not a failure");
    }

    #[test]
    fn a_missing_claude_cli_is_reported_and_exits_one() {
        let checked = screen_defaults(&det(false, false), &[]);
        let mut checked = checked;
        checked[0] = true; // Claude Code ticked by hand
        let claude = not_installed(
            "the `claude` command was not found, so the MCP server was not registered (the hooks and skill were written)",
            "preci add claude",
        );
        let out = run(&checked, &["guard"], vec![("claude", claude)]);
        let tail = tail_of(&checked, &out);
        assert!(
            tail.contains("Could not set up: claude — the `claude` command was not found, so the MCP server was not registered (the hooks and skill were written). Run: preci add claude"),
            "{tail}"
        );
        assert_eq!(exit_code(&out), 1);
    }

    #[test]
    fn search_tools_with_no_agent_are_reported_and_exit_one() {
        let mut checked = vec![false; 6];
        checked[1] = true;
        let mcp = not_installed(
            "neither Claude Code nor Codex was found, so there is nothing to register the search tools in",
            "preci add mcp",
        );
        let out = run(&checked, &[], vec![("mcp", mcp)]);
        let tail = tail_of(&checked, &out);
        assert!(
            tail.contains("Could not set up: mcp — neither Claude Code nor Codex was found"),
            "{tail}"
        );
        assert!(tail.contains("Run: preci add mcp"), "{tail}");
        assert!(!tail.contains("✓ Done"), "nothing was installed: {tail}");
        assert!(tail.contains("Undo anything"), "{tail}");
        assert_eq!(exit_code(&out), 1);
    }

    #[test]
    fn a_foreign_hook_manager_is_reported_with_its_snippet() {
        let mut checked = screen_defaults(&det(true, false), &[]);
        checked[4] = true;
        let mut hook = not_installed(
            "lefthook owns the pre-push hook, so preci did not write one",
            "preci add git-hook",
        );
        hook.detail = "Add this to lefthook.yml:\n  pre-push:\n    commands:\n      preci: { run: preci run }".into();
        let out = run(&checked, &["guard"], vec![("git-hook", hook)]);
        let tail = tail_of(&checked, &out);
        assert!(
            tail.contains("Could not set up: git-hook — lefthook owns the pre-push hook, so preci did not write one. Run: preci add git-hook\nAdd this to lefthook.yml:\n  pre-push:"),
            "{tail}"
        );
        assert!(!tail.contains('✓'), "{tail}");
        assert!(
            tail.contains("These are set up: guard, claude, mcp."),
            "other parts were installed: {tail}"
        );
        assert_eq!(exit_code(&out), 1);
    }

    #[test]
    fn a_fix_that_only_clears_the_way_names_the_add_after_it() {
        let mut checked = vec![false; 6];
        checked[0] = true;
        let mut claude = PartOutcome::failed("the name is taken".into());
        claude.fix = Some("claude mcp remove preci --scope user".into());
        let out = run(&checked, &[], vec![("claude", claude)]);
        let tail = tail_of(&checked, &out);
        assert!(
            tail.contains("Run: claude mcp remove preci --scope user, then: preci add claude\n"),
            "{tail}"
        );
    }

    #[test]
    fn turning_a_part_off_that_fails_points_at_remove() {
        let mut checked = screen_defaults(&det(true, false), &["guard"]);
        checked[2] = false;
        let out = run(
            &checked,
            &["guard"],
            vec![(
                "remove guard",
                PartOutcome::failed("could not write settings.toml".into()),
            )],
        );
        assert_eq!(out.failed[0].fix, "preci remove guard");
        assert!(tail_of(&checked, &out).contains(
            "Could not set up: guard — could not write settings.toml. Run: preci remove guard"
        ));
        assert_eq!(exit_code(&out), 1);
    }

    #[test]
    fn unticked_installed_parts_are_noted_in_the_trailing_block() {
        let mut checked = screen_defaults(&det(true, false), &["claude", "guard"]);
        checked[0] = false;
        let out = run(&checked, &["claude", "guard"], vec![]);
        let tail = tail_of(&checked, &out);
        assert!(
            tail.ends_with(
                "\n\nLeft as it is: claude is already set up. Remove it with `preci remove claude`."
            ),
            "{tail}"
        );
    }

    #[test]
    fn menu_rows_fit_a_narrow_terminal() {
        for name in SCREEN_PARTS {
            let p = screen_part(name);
            let text = copy::item_text(p.title, p.description);
            let row = copy::row(true, true, &fit(&text, 60, 5));
            assert!(console::measure_text_width(&row) < 60, "{row}");
            assert_eq!(fit(&text, 120, 5), text, "a wide terminal shows it all");
        }
        assert!(console::measure_text_width(&fit(copy::QUESTION, 60, 0)) < 60);
    }

    #[test]
    fn one_line_keeps_whole_sentences_and_drops_the_command_the_screen_adds() {
        assert_eq!(one_line("a is broken. Run `preci add x`."), "a is broken");
        let long = format!("do this first. {}", "y ".repeat(200));
        assert_eq!(one_line(&long), "do this first");
    }

    #[test]
    fn interactive_needs_two_terminals_and_no_agent() {
        let none = |_: &str| None;
        assert_eq!(cannot_ask(true, true, &none), None);
        assert_eq!(cannot_ask(false, true, &none), Some(CannotAsk::NoTerminal));
        assert_eq!(cannot_ask(true, false, &none), Some(CannotAsk::NoTerminal));
        for var in preci_core::agent::variables() {
            let env = move |n: &str| (n == var).then(|| "1".to_string());
            let why = cannot_ask(true, true, &env).unwrap();
            assert_eq!(why, CannotAsk::Agent(var));
            // A person with the variable has a terminal and needs to know what is in the way.
            let plan = plan_text(&det(true, false), &[], why);
            assert!(!plan.contains("no terminal"), "{plan}");
            assert!(plan.contains(&format!("{var} is set")), "{plan}");
            assert!(plan.contains("run `preci setup` there"), "{plan}");
        }
        let empty = |_: &str| Some(String::new());
        assert!(
            cannot_ask(true, true, &empty).is_none(),
            "an empty value is unset"
        );
    }

    #[test]
    fn the_plan_is_copy_pasteable() {
        let plan = plan_text(&det(true, false), &["guard"], CannotAsk::NoTerminal);
        for line in plan
            .lines()
            .filter(|l| l.trim_start().starts_with("preci add"))
        {
            let command = line.split('#').next().unwrap().trim();
            assert!(command.split_whitespace().count() == 3, "{line}");
        }
        assert!(plan.contains("preci add claude"));
        assert!(plan.contains("preci add codex"));
        assert!(plan.contains("\nAlready on: guard.\n"));
        assert!(!plan.contains("preci add guard"));
        assert!(plan.contains("`preci init`") && plan.contains("`preci doctor`"));
    }

    #[test]
    fn project_kind_reads_marker_files() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(project_kind(dir.path()), None);
        std::fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        assert_eq!(project_kind(dir.path()), Some("Rust"));
        std::fs::write(dir.path().join("package.json"), "{}").unwrap();
        assert_eq!(project_kind(dir.path()), Some("Node"));
    }
}
