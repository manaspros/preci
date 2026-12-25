//! A person says yes inside the program that runs the agent.
//!
//! Two windows, and both have to say yes. The first is the permission window of the tool
//! `preci_approve`. It shows the whole text of preci, because the text is an argument of the call, and
//! preci takes no other text than its own. Claude Code opens it for every call, in every permission
//! mode and whatever its hooks say. The second is a question of the MCP server, with no selected
//! ([`preci_mcp::Person`]). It is the answer that reaches preci.
//!
//! The agent carries both, so preci has to know that a harness is at the other end and not a script of
//! the agent: only a program in [`HARNESSES`] that started this server itself, with no other agent
//! above it. See `super::approve` for what that stops and what not.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use preci_core::git::Repo;
use preci_core::hash::canonical_hash;
use preci_core::report::count_of;
use preci_core::starter::{Process, everyone_above};
use preci_mcp::{Answer, Client, Person};

use super::answering_hooks::Hooks;
use super::question::{POLICY, Question, of_run};
use super::store::Store;
use crate::given::{Via, harmless};

/// A program that shows a person both windows. Each was tried with preci.
struct Harness {
    /// What it calls itself in MCP.
    client: &'static str,
    shown: &'static str,
    is: fn(&Process) -> bool,
    /// The first version that opens the first window for every call.
    since: [u32; 3],
}

const HARNESSES: [Harness; 1] = [Harness {
    client: "claude-code",
    shown: "Claude Code",
    is: Process::is_claude,
    since: [2, 1, 246],
}];

/// The window of a small terminal shows about 14 lines of 74 columns. What is above them is only seen
/// by scrolling, so a longer text comes in parts.
const COLUMNS: usize = 72;
const LINES: usize = 12;
/// Nobody reads more windows than that. A terminal shows it all at once.
const MOST_PARTS: usize = 5;
/// Nobody reads and answers in less.
const TOO_FAST: Duration = Duration::from_secs(2);
/// Without a person, Claude Code closes the question at once.
const AT_ONCE: Duration = Duration::from_millis(300);
const MOST_REFUSALS: u32 = 3;

/// The window of the second question shows no more of its text.
const ROWS: usize = 3;
/// Beside the answer there is room for one short line.
const NOTE: usize = 55;

/// What happened since the server started, by what was asked about: see [`Question::subject`].
#[derive(Default)]
pub(super) struct Session(Mutex<HashMap<String, Asked>>);

#[derive(Default, Clone)]
struct Asked {
    /// The whole text that `agreed` and `seen` are about, as it was cut. For another one they are void.
    cut: String,
    /// How many parts the person agreed to, one after the other.
    agreed: usize,
    /// What was in those parts, as in [`Question::items`].
    seen: BTreeSet<String>,
    /// The hooks that could have answered for any part, also of an earlier cut.
    hooks: BTreeSet<String>,
    /// Those that could have changed the first window of any part.
    changing_hooks: BTreeSet<String>,
    /// How often there was no yes.
    refused: u32,
}

impl Asked {
    fn start_over(&mut self) {
        self.cut.clear();
        self.agreed = 0;
        self.seen.clear();
    }
}

impl Session {
    fn get(&self, shown: &Shown) -> Asked {
        let all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut asked = all.get(&shown.subject).cloned().unwrap_or_default();
        if asked.cut != shown.cut {
            asked.start_over();
            asked.cut = shown.cut.clone();
        }
        asked
    }

    fn set(&self, shown: &Shown, asked: Asked) {
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        all.insert(shown.subject.clone(), asked);
    }
}

/// A question as it is asked here.
struct Shown {
    question: Question,
    hash: String,
    subject: String,
    /// The hash of all parts, with what their text hides.
    cut: String,
    /// The start of `cut`, in every part and in the second question.
    code: String,
    hooks: Hooks,
    parts: Vec<Part>,
}

#[derive(Default)]
struct Part {
    text: String,
    /// What it shows, as in [`Question::items`], and the line of each.
    items: Vec<String>,
    lines: Vec<String>,
}

pub(super) fn waiting(
    repo: &Repo,
    what: &str,
    person: &dyn Person,
    session: &Session,
) -> Result<String, String> {
    let Some(question) = question(repo, what)? else {
        return Ok("Nothing waits for a person here. Call preci_rerun to check.".into());
    };
    harness(person).map_err(|why| at_a_terminal(repo, what, &why))?;
    let shown = show(repo, question).map_err(|why| at_a_terminal(repo, what, &why))?;
    let asked = session.get(&shown);
    let again = match asked.refused {
        0 => String::new(),
        n => format!(
            " The person did not say yes {}, so call it only if they tell you to, with again=true.",
            times(n)
        ),
    };
    let text = &shown.parts[asked.agreed.min(shown.parts.len() - 1)].text;
    Ok(format!(
        "Call preci_approve with what=\"{what}\" and the text below, unchanged.{again} preci then asks the person. You can't answer for them.\n\n{text}"
    ))
}

pub(super) fn approve(
    repo: &Repo,
    what: &str,
    text: &str,
    again: bool,
    person: &dyn Person,
    session: &Session,
) -> Result<String, String> {
    // The person reads this argument too.
    let plain = |c: char| c.is_ascii_alphanumeric() || "_-:".contains(c);
    if !what.chars().all(plain) {
        return Err("preci: nothing was approved and nobody was asked, because `what` is not `policy` or the id of a run.".into());
    }
    let Some(question) = question(repo, what)? else {
        return Ok("Nothing waits for a person here. Call preci_rerun to check.".into());
    };
    let terminal = |why: &str| at_a_terminal(repo, what, why);
    let mut via = harness(person).map_err(|why| terminal(&why))?;
    let shown = show(repo, question).map_err(|why| terminal(&why))?;
    let mut asked = session.get(&shown);
    let part = asked.agreed.min(shown.parts.len() - 1);
    if !same(text, &shown.parts[part].text) {
        return Err("preci: nothing was approved and nobody was asked, because this is not the text of what waits now. Something changed, or the text was not passed on as it was. Call preci_waiting and use the text it returns, unchanged.".into());
    }
    if asked.refused >= MOST_REFUSALS {
        return Err(terminal(&format!(
            "the person was asked {} and did not say yes",
            times(asked.refused)
        )));
    }
    if asked.refused > 0 && !again {
        return Err(format!(
            "preci: nothing was approved and nobody was asked. The person did not say yes to this {} before. Don't ask on your own. If they tell you to ask once more, call preci_approve with again=true.",
            times(asked.refused)
        ));
    }

    let refuse = |mut asked: Asked, why: String| {
        asked.refused += 1;
        asked.start_over();
        let refused = asked.refused;
        session.set(&shown, asked);
        let next = match refused >= MOST_REFUSALS {
            true => "preci does not ask about this again in this session.",
            false => {
                "Don't call this again on your own. If the person tells you to ask once more, call preci_waiting, then preci_approve with again=true."
            }
        };
        Err(format!(
            "preci: nothing was approved: {why}. That was {} without a yes. {next}",
            times(refused)
        ))
    };
    if let Err(why) = ask(&shown, part, asked.refused, person) {
        return refuse(asked, why);
    }

    // The person took their time. What they agreed to has to be what is there now.
    let hooks = super::answering_hooks::files(&repo.root).map_err(|why| terminal(&why))?;
    let new = hooks.new_since(&shown.hooks);
    if !new.is_empty() {
        return refuse(
            asked,
            format!(
                "a hook that can answer for the person, or change what they read, appeared meanwhile, in {}",
                harmless(&new.join(", "))
            ),
        );
    }
    let now = self::question(repo, what)?;
    if now.is_none_or(|now| now.hash() != shown.hash) {
        return Err("preci: nothing was approved, because what waits changed while the person was asked. Call preci_waiting for the new text.".into());
    }
    asked.agreed = part + 1;
    asked.seen.extend(shown.parts[part].items.iter().cloned());
    asked.hooks.extend(shown.hooks.answer.iter().cloned());
    let changing = shown.hooks.change.iter().cloned();
    asked.changing_hooks.extend(changing);
    if let Some(next) = shown.parts.get(asked.agreed) {
        let said = format!(
            "The person agreed to part {} of {}. Nothing is approved before the last one. Call preci_approve with what=\"{what}\" and this text, unchanged:\n\n{}",
            asked.agreed,
            shown.parts.len(),
            next.text
        );
        session.set(&shown, asked);
        return Ok(said);
    }
    if !all_seen(&shown.question.items(), &asked.seen) {
        asked.start_over();
        session.set(&shown, asked);
        return Err("preci: nothing was approved, because the person did not see all of it. Call preci_waiting to start at the first part.".into());
    }
    session.set(&shown, Asked::default());
    let files = |all: &BTreeSet<String>| all.iter().map(|file| below_home(file)).collect();
    via.hooks = files(&asked.hooks);
    via.changing_hooks = files(&asked.changing_hooks);
    let said = shown
        .question
        .agree(repo, via)
        .map_err(|e| format!("preci: {e:#}"))?;
    let more = match self::question(repo, what) {
        Ok(Some(_)) if what == POLICY => {
            " Something else waits for a person as well: call preci_waiting."
        }
        _ => "",
    };
    Ok(format!("The person said yes: {said}{more}"))
}

/// Whether each of `items`, all that would be approved, was in a part with a yes.
fn all_seen(items: &[String], seen: &BTreeSet<String>) -> bool {
    !items.is_empty() && items.iter().all(|item| seen.contains(item))
}

fn times(n: u32) -> String {
    match n {
        1 => "once".into(),
        2 => "twice".into(),
        n => format!("{n} times"),
    }
}

fn question(repo: &Repo, what: &str) -> Result<Option<Question>, String> {
    if what == POLICY {
        return Question::of_policy(repo).map_err(|e| format!("preci: {e:#}"));
    }
    let store = Store::of(repo).map_err(|e| format!("preci: {e}"))?;
    of_run(what, &store)
        .map(Some)
        .map_err(|e| format!("preci: {e}"))
}

/// Which harness asks the person, or why none can.
fn harness(person: &dyn Person) -> Result<Via, String> {
    let client = person.client();
    let Some(client) = client.filter(|c| c.shows_forms) else {
        return Err("this client did not say that it can show a question to a person".into());
    };
    let Some(harness) = HARNESSES.iter().find(|h| h.client == client.name) else {
        return Err(format!(
            "preci has not been tried with {} here",
            harmless(&name_of(&client))
        ));
    };
    if version(&client.version).is_none_or(|v| v < harness.since) {
        let [a, b, c] = harness.since;
        return Err(format!("this needs {} {a}.{b}.{c} or newer", harness.shown));
    }
    // Never satisfied, so that a gap above the harness is bridged as well.
    let above = everyone_above(|_| false);
    let mut above = above.iter();
    if !above.next().is_some_and(harness.is) {
        return Err(format!(
            "{} did not start this server itself, so an agent could be the one who answers",
            harness.shown
        ));
    }
    if above.any(|p| p.is_agent()) {
        return Err(format!(
            "another agent started {}, so it could be the one who answers",
            harness.shown
        ));
    }
    Ok(Via {
        harness: Some(harness.shown.into()),
        version: Some(client.version),
        ..Via::default()
    })
}

fn name_of(client: &Client) -> String {
    match client.name.chars().take(40).collect::<String>() {
        name if name.is_empty() => "this client".into(),
        name => name,
    }
}

fn version(text: &str) -> Option<[u32; 3]> {
    let plain = text.split(['-', '+', ' ']).next()?;
    let mut numbers = plain.split('.').map(|n| n.parse().ok());
    Some([numbers.next()??, numbers.next()??, numbers.next()??])
}

/// Why it has to be a terminal, and what the person does there.
fn at_a_terminal(repo: &Repo, what: &str, why: &str) -> String {
    format!(
        "preci: nothing was approved here: {why}. An agent can't approve it. Give the person this line, to run in a terminal of their own in {}: preci approve {what}",
        repo.root.display()
    )
}

/// The question in parts that fit into the window. `Err` says why it can't be shown.
fn show(repo: &Repo, question: Question) -> Result<Shown, String> {
    let hooks = super::answering_hooks::files(&repo.root)?;
    let hash = question.hash();
    let body = question.body(repo);
    let lines: Vec<&Vec<String>> = body.iter().map(|piece| &piece.lines).collect();
    // With the hash, or a change in something hidden would not change the code.
    let code = canonical_hash(&(&hash, &hooks, lines))[..12].to_string();
    let mut end: Vec<String> = Vec::new();
    if !hooks.answer.is_empty() {
        end.push(format!(
            "Hooks could answer the second question for you: {}",
            files_of(&hooks.answer)
        ));
    }
    end.extend(question.covers());
    let last = end.last_mut().expect("a question says what it covers");
    last.push_str(&format!(" [{code}]"));

    let around = |part: usize, of: usize| -> (String, String) {
        if of == 1 {
            return (question.title(), question.yes().to_string());
        }
        let yes = match part == of {
            true => format!("{} All {of} parts.", question.yes()),
            false => "Yes only goes on to the next part.".to_string(),
        };
        (format!("{} Part {part} of {of}.", question.title()), yes)
    };
    let (title, yes) = around(9, 9);
    let around_it = height(&title) + height(&yes) + end.iter().map(|l| height(l)).sum::<usize>();
    let room = LINES.saturating_sub(around_it);
    let mut pages: Vec<(Vec<String>, Part)> = vec![Default::default()];
    let mut used = 0;
    // The first window can lie then, so the second one has to show all of it.
    let only_second = !hooks.change.is_empty();
    let mut used_there = 0;
    for piece in body {
        let lines: usize = piece.lines.iter().map(|l| height(l)).sum();
        if lines > room {
            return Err("it is too long for the window here".into());
        }
        let there = match &piece.item {
            Some(_) if only_second => height(piece.lines[0].trim_start()),
            _ => 0,
        };
        if there > ROWS - 1 {
            return Err(format!(
                "a hook could change what the first window shows ({}), and it is too long for the second one",
                files_of(&hooks.change)
            ));
        }
        if used + lines > room || used_there + there > ROWS - 1 {
            pages.push(Default::default());
            used = 0;
            used_there = 0;
        }
        used += lines;
        used_there += there;
        let (page, part) = pages.last_mut().expect("never empty");
        if let Some(item) = piece.item {
            part.items.push(item);
            part.lines.push(piece.lines[0].trim_start().to_string());
        }
        page.extend(piece.lines);
    }
    let of = pages.len();
    if of > MOST_PARTS {
        return Err(format!("it would take {} here", count_of(of, "window")));
    }
    let parts = pages.into_iter().enumerate().map(|(i, (page, mut part))| {
        let (title, yes) = around(i + 1, of);
        let lines = [vec![title], page, end.clone(), vec![yes]];
        part.text = lines.concat().join("\n");
        part
    });
    let parts: Vec<Part> = parts.collect();
    let texts: Vec<&String> = parts.iter().map(|part| &part.text).collect();
    Ok(Shown {
        subject: question.subject(),
        cut: canonical_hash(&(&hash, &hooks, texts)),
        question,
        hash,
        code,
        hooks,
        parts,
    })
}

/// `files` for a line of text.
fn files_of(files: &[String]) -> String {
    let files: Vec<String> = files.iter().map(|file| below_home(file)).collect();
    harmless(&files.join(", "))
}

/// `~/.claude/settings.json` for a file in the home folder.
fn below_home(file: &str) -> String {
    let home = preci_agents::home_dir();
    let rest = home.and_then(|home| Some(Path::new(file).strip_prefix(home).ok()?.to_owned()));
    match rest {
        Some(rest) => format!("~/{}", rest.to_string_lossy().replace('\\', "/")),
        None => file.to_string(),
    }
}

/// How many lines of the window `line` takes. A character outside of ASCII can be two columns wide.
fn height(line: &str) -> usize {
    let wide: usize = line.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum();
    // A word that doesn't fit moves down whole.
    let longest = line
        .split(' ')
        .map(str::len)
        .max()
        .unwrap_or(0)
        .min(COLUMNS / 3);
    match wide <= COLUMNS {
        true => 1,
        false => wide.div_ceil(COLUMNS - longest),
    }
}

/// Whether the agent passed on `ours`, every character of it: the person reads what the agent sent.
/// Only the kind of line end may differ, and one more at the end.
fn same(theirs: &str, ours: &str) -> bool {
    let theirs = theirs.replace("\r\n", "\n");
    theirs.strip_suffix('\n').unwrap_or(&theirs) == ours
}

/// The second question: how many and which code, then the commands as far as they fit. The code is in
/// the first window too, so a person can compare them.
fn message(shown: &Shown, part: usize, note: &str) -> String {
    let of = match shown.parts.len() {
        1 => String::new(),
        of => format!(" Part {} of {of}.", part + 1),
    };
    let mut rows = vec![format!("{}{of} [{}]", shown.question.title(), shown.code)];
    if !shown.hooks.change.is_empty() {
        // `show` cut the parts so that the lines fit. What else there is to say stands at the answer.
        rows[0] = format!(
            "{} Only this list counts.{of} [{}]",
            shown.question.short_title(),
            shown.code
        );
        rows.extend(shown.parts[part].lines.iter().cloned());
        return rows.join("\n");
    }
    if !note.is_empty() {
        rows.push(note.to_string());
    }
    let room = ROWS.saturating_sub(rows.iter().map(|row| height(row)).sum());
    let lines = &shown.parts[part].lines;
    // The last row says how many more there are.
    let whole = match lines.len() > room {
        true => room.saturating_sub(1),
        false => lines.len(),
    };
    rows.extend(lines.iter().take(whole).map(|line| cut(line)));
    if room > 0 && whole < lines.len() {
        rows.push(format!("and {} more", lines.len() - whole));
    }
    rows.join("\n")
}

/// Which hooks could have changed the first window, at the answer.
fn note(shown: &Shown) -> Option<String> {
    let first = shown.hooks.change.first()?;
    let more = match shown.hooks.change.len() {
        1 => String::new(),
        n => format!(" and {} more", n - 1),
    };
    let text = |file: &str| format!("Window 1 can be changed by {file}{more}");
    let file = harmless(&below_home(first));
    // Of a long path, the end says which file it is.
    let room = NOTE.saturating_sub(text("").chars().count());
    let length = file.chars().count();
    Some(match length <= room {
        true => text(&file),
        false => {
            let end: String = file.chars().skip(length - (room - 1)).collect();
            text(&format!("…{end}"))
        }
    })
}

/// `line` in one row, with a sign when something is missing.
fn cut(line: &str) -> String {
    if height(line) == 1 {
        return line.to_string();
    }
    // Two columns for each character is the most.
    let room = if line.is_ascii() {
        COLUMNS
    } else {
        COLUMNS / 2
    };
    let start: String = line.chars().take(room - 2).collect();
    format!("{start}…")
}

/// Ask for the second yes. `Err` says why there is none.
fn ask(shown: &Shown, part: usize, refused: u32, person: &dyn Person) -> Result<(), String> {
    let before = match refused {
        0 => String::new(),
        n => format!("You did not say yes {} before.", times(n)),
    };
    let beside = note(shown);
    // With such hooks the message has no room for more than the list.
    let title = |short: &'static str| match beside {
        Some(_) => short,
        None => "Your answer",
    };
    let asked = title(if refused == 0 {
        "Your answer"
    } else {
        "Asked again"
    });
    let mut reply = person.ask(&message(shown, part, &before), asked, beside.as_deref());
    if reply.answer == Answer::Yes && reply.after < TOO_FAST {
        let note = "That yes came in under 2 seconds. Is it yours?";
        let title = title("Under 2 s. Yours?");
        reply = person.ask(&message(shown, part, note), title, beside.as_deref());
        if reply.answer == Answer::Yes && reply.after < TOO_FAST {
            return Err(
                "the yes came in under 2 seconds, twice, so it may not be a person's".into(),
            );
        }
    }
    match reply.answer {
        Answer::Yes => Ok(()),
        Answer::No => Err("the person said no".into()),
        Answer::Closed if reply.after < AT_ONCE => {
            Err("the question was closed at once, as it is where no person can see it".into())
        }
        Answer::Closed => Err("the person closed the question".into()),
        Answer::Silence => Err("nobody answered".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_compared_as_numbers() {
        assert_eq!(version("2.1.358"), Some([2, 1, 358]));
        assert_eq!(version("2.1.246-beta.1"), Some([2, 1, 246]));
        assert!(version("2.1.99").unwrap() < HARNESSES[0].since);
        assert!(version("2.10.0").unwrap() > HARNESSES[0].since);
        assert_eq!(version(""), None);
        assert_eq!(version("2.1"), None);
    }

    #[test]
    fn only_line_ends_may_differ() {
        for same_text in ["a\nb", "a\r\nb", "a\r\nb\r\n", "a\nb\n"] {
            assert!(same(same_text, "a\nb"), "{same_text:?}");
        }
        for other in [
            "a\nb\n\n", "\na\nb", "a \nb", "a\nb ", "a\rb", "a", "a\n b", "a\nb\r",
        ] {
            assert!(!same(other, "a\nb"), "{other:?}");
        }
    }

    #[test]
    fn nothing_is_approved_that_was_in_no_part_with_a_yes() {
        let items = |all: &[&str]| -> Vec<String> { all.iter().map(|i| i.to_string()).collect() };
        let seen = |all: &[&str]| -> BTreeSet<String> { items(all).into_iter().collect() };
        assert!(all_seen(&items(&["a", "b"]), &seen(&["b", "a", "old"])));
        assert!(!all_seen(&items(&["a", "b"]), &seen(&["a"])));
        assert!(!all_seen(&items(&["a"]), &seen(&[])));
        assert!(!all_seen(&[], &seen(&[])));
    }

    #[test]
    fn a_line_that_is_cut_says_so() {
        assert_eq!(cut("npm test"), "npm test");
        for long in ["x".repeat(200), "語".repeat(200)] {
            assert!(cut(&long).ends_with('…'));
            assert_eq!(height(&cut(&long)), 1);
        }
    }

    #[test]
    fn long_lines_take_more_room() {
        assert_eq!(height(""), 1);
        assert_eq!(height(&"x".repeat(COLUMNS)), 1);
        assert!(height(&"x".repeat(COLUMNS + 1)) >= 2);
        assert!(height(&"wort ".repeat(60)) >= 5);
        assert_eq!(height(&"語".repeat(COLUMNS / 2)), 1);
        assert!(height(&"語".repeat(COLUMNS / 2 + 1)) >= 2);
    }
}
