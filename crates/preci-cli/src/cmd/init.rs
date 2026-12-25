//! `preci init`: show the checks preci detected and offer to save them as `.preci.yml`.

use clap::Args;
use dialoguer::{Confirm, Input, MultiSelect};
use preci_core::config::{CheckDef, CheckKind, Config, Trigger, Where, parse_config};
use preci_discover::{
    DiscoveredCheck, NotHere, Note, Offer, Source, Why, grouped, leave_out, offers, pick, refused,
};
use serde::Serialize;

use super::setup::cannot_ask_now;
use super::store::fail;
use crate::resolve::{DEFAULT_GUARD, DEFAULT_MODE};
use crate::shared::shown;
use crate::ux::{copy, theme};
use crate::{repo_file, repo_parts};

#[derive(Args, Debug)]
pub struct InitArgs {
    /// Save the detected checks as `.preci.yml` without asking.
    #[arg(long, short = 'y')]
    pub yes: bool,
    /// Replace an existing `.preci.yml` with the detected checks.
    #[arg(long)]
    pub force: bool,
    /// Also run this check on this computer. preci lists those that it found but does not run by
    /// itself, each with the number of its text. The pick only counts for the text that was shown.
    /// Can be given several times.
    #[arg(long, value_name = "NAME@NUMBER")]
    pub pick: Vec<String>,
    /// Also use the shared checks of this repo, given as `owner/name` or `host/owner/name`.
    #[arg(long, value_name = "REPO")]
    pub shared: Option<String>,
}

pub fn init(args: InitArgs) -> i32 {
    let repo = match super::open_repo() {
        Ok(Some(r)) => r,
        Ok(None) => return fail(super::NOT_A_REPO.trim_start_matches("preci: ")),
        Err(e) => return fail(format!("{e:#}. Run `preci doctor`.")),
    };
    let mut shared = match args
        .shared
        .as_deref()
        .map(repo_parts::repo_name)
        .transpose()
    {
        Ok(name) => name,
        Err(e) => {
            return fail(format!(
                "{e:#} With init, write `preci init --shared acme/ci-checks`."
            ));
        }
    };
    let target = repo.root.join(".preci.yml");
    let adds = target.exists() && !args.force && !args.pick.is_empty();
    if target.exists() && !args.force && !adds {
        return fail(
            ".preci.yml already exists in this repo, so preci left it alone. Edit it by hand, or replace it with the checks preci detects by running `preci init --force`.",
        );
    }
    let mut found = match preci_discover::discover_detected(&repo) {
        Ok(f) => f,
        Err(e) => return fail(e),
    };
    if found.is_empty() && shared.is_none() {
        return fail(
            "preci found no checks to run here, so a push from this repo is not checked. It looked for a CI entry point (bin/ci, `make ci`, `npm run ci`), GitHub workflow steps, package.json scripts, Makefile targets, and the usual tools of the language. Add a script such as `npm run test` or a Makefile target, then run `preci init` again.",
        );
    }

    let before = found.clone();
    let in_file = adds
        .then(|| std::fs::read_to_string(&target).ok())
        .flatten();
    let in_file = in_file.and_then(|text| parse_config(&text).ok());
    let mut picked = vec![];
    for wanted in &args.pick {
        let (name, mark) = match wanted.split_once('@') {
            Some((name, mark)) => (name, Some(mark)),
            None => (wanted.as_str(), None),
        };
        let runs = |c: &DiscoveredCheck| c.name == name && runs_here(c);
        let there = in_file.as_ref().and_then(|c| c.checks.get(name));
        let already = match adds {
            true => there.is_some_and(|c| c.r#where != Where::Remote),
            false => found.iter().any(runs),
        };
        if already {
            println!("`{name}` runs here already, so there is nothing to pick.");
            continue;
        }
        // A yes is for a text. Without its number nobody knows which one was read.
        let now = offers(&found).into_iter().find(|o| o.name == name);
        if let Some(now) = now.filter(|now| mark != Some(now.mark.as_str())) {
            let why = match mark {
                Some(_) => "runs something else now than what was shown, so preci did not pick it",
                None => "needs the number of its text behind the name, so preci did not pick it",
            };
            return fail(format!(
                "`{name}` {why}. This is the text now:\n\n{}\nRead it. If it should run before each push: `{}`.",
                text_of_offer(&now, terminal_width()),
                pick_command(&now)
            ));
        }
        if !found.iter().any(runs) && !pick(&mut found, name) {
            return fail(preci_discover::without_keys(&cannot_pick(name, &found)));
        }
        picked.push(name.to_string());
    }

    if adds {
        return match picked.is_empty() {
            true => 0,
            false => add_to(&target, &before, &found, &picked),
        };
    }

    if !found.is_empty() {
        print!("{}", overview(&found, terminal_width()));
        println!();
    }

    if !args.yes {
        if let Some(why) = cannot_ask_now() {
            let way_out = why.way_out("preci init").map(|text| format!(" {text}"));
            println!(
                "preci did not save anything because {why}. Run `preci init --yes` to save these as .preci.yml.{}",
                way_out.unwrap_or_default()
            );
            return 0;
        }
        theme::init();
        if args.pick.is_empty()
            && let Err(e) = ask_which(&repo, &mut found)
        {
            return not_answered(e);
        }
        let answer = Confirm::with_theme(&theme::theme())
            .with_prompt(copy::SAVE_QUESTION)
            .default(true)
            .interact_on(&console::Term::stdout());
        match answer {
            Ok(true) => {}
            Ok(false) => {
                println!("Nothing saved. Run `preci init` again whenever you are ready.");
                return 0;
            }
            Err(e) => return not_answered(e),
        }
        if shared.is_none() {
            let answer: Result<String, _> = Input::with_theme(&theme::theme())
                .with_prompt(copy::SHARED_QUESTION)
                .allow_empty(true)
                .validate_with(|text: &String| match text.trim() {
                    "" => Ok(()),
                    name => repo_parts::repo_name(name).map(|_| ()),
                })
                .interact_text_on(&console::Term::stdout());
            match answer {
                Ok(text) => shared = repo_parts::repo_name(&text).ok(),
                Err(e) => return not_answered(e),
            }
        }
    }

    let mut yml = match found.is_empty() {
        true => "version: 1\n".to_string(),
        false => render_yml(&found),
    };
    let saved = grouped(found.clone());
    if let Some(name) = &shared {
        yml = repo_file::with_shared(&yml, &shown(name));
    }
    // What gets written must read back as exactly the checks that were shown.
    match parse_config(&yml) {
        Ok(config) if same_checks(&config, &saved) && config.shared == shared => {}
        Ok(_) | Err(_) => {
            return fail(
                "preci could not write these checks in a form it reads back exactly, so it saved nothing. This is a preci bug: define the checks by hand in .preci.yml (see schemas/preci.schema.json) and run `preci doctor`.",
            );
        }
    }
    if let Err(e) = preci_core::atomic::write_users(&target, &yml) {
        return fail(format!(
            "could not write {} ({e}). Check that you can write to this folder, then run `preci init --yes` again.",
            preci_core::paths::shown(&target)
        ));
    }
    println!("{}", saved_line(&found));
    if let Some(name) = &shared {
        println!(
            "It also names the shared checks of {}. They count once .preci.yml is on the default branch: `preci propose`.",
            shown(name)
        );
    }
    0
}

/// Adds the checks `names` of `found` to the file that is there, and leaves the rest of it as it is.
/// `before` is what preci found before anything was picked.
fn add_to(
    target: &std::path::Path,
    before: &[DiscoveredCheck],
    found: &[DiscoveredCheck],
    names: &[String],
) -> i32 {
    let path = preci_core::paths::shown(target);
    let old = match std::fs::read_to_string(target) {
        Ok(text) => text,
        Err(e) => return fail(format!("could not read {path} ({e}). Run `preci doctor`.")),
    };
    let mut config = match parse_config(&old) {
        Ok(config) => config,
        Err(e) => return fail(format!("{e}\nNothing was added. Run `preci doctor`.")),
    };
    let mut text = old;
    for check in found.iter().filter(|c| names.contains(&c.name)) {
        let mut def = check.def.clone();
        def.depends_on
            .retain(|name| config.checks.contains_key(name));
        let mut only_where = false;
        if let Some(there) = config.checks.get(&check.name) {
            // The command is the one that preci showed. All else in the entry is the person's.
            let command = |d: &CheckDef| (d.run.clone(), d.shell, d.cwd.clone());
            let hosted = before.iter().find(|c| c.name == check.name);
            let known = hosted.is_some_and(|c| command(&c.def) == command(there));
            if !known && command(there) != command(&def) {
                return fail(format!(
                    "`{}` in {path} has another command than the one that preci found, so preci left it alone. To run it on this computer, delete its `where: remote` line in the file. Then run `preci doctor`.",
                    check.name
                ));
            }
            let mut own = there.clone();
            own.r#where = Where::Local;
            own.env.retain(|_, value| !value.contains("${{"));
            only_where = command(there) == command(&def) && own.env == there.env;
            (own.run, own.shell, own.cwd) = command(&def);
            def = own;
        }
        let mut block = String::new();
        render_check(&mut block, &check.name, &def, None);
        let new = match only_where {
            true => repo_file::without_field(&text, &check.name, "where"),
            false => repo_file::with_check(&text, &check.name, &block),
        };
        let change = |c: &mut Config| {
            c.checks.shift_remove(&check.name);
            c.checks.insert(check.name.clone(), def.clone());
            // `required: true` is what holds without the line, so preci doesn't write it.
            if !only_where && def.required {
                c.required_set.remove(&check.name);
            }
        };
        match repo_file::checked(&text, new, change) {
            Some(new) => text = new,
            None => {
                return fail(format!(
                    "preci can't add to {path}, because the file is laid out in an unusual way. Nothing was changed. Add this below `checks:` yourself, then run `preci doctor`:\n\n{block}"
                ));
            }
        }
        config.checks.insert(check.name.clone(), def);
    }
    if let Err(e) = preci_core::atomic::write_users(target, &text) {
        return fail(format!(
            "could not write {path} ({e}). Check that you can write to this folder, then run `preci doctor`."
        ));
    }
    println!(
        "✓ .preci.yml has {} now. Commit it so your team and CI share it. Try it now: `preci run`.",
        names.join(", ")
    );
    0
}

fn not_answered(e: dialoguer::Error) -> i32 {
    match e {
        dialoguer::Error::IO(e) if e.kind() == std::io::ErrorKind::Interrupted => {
            println!("cancelled — nothing written");
            0
        }
        e => fail(format!(
            "could not ask the question ({e}). Run `preci init --yes` to save without asking."
        )),
    }
}

/// Most commands that are offered on the screen and in the question.
const MOST_CHOICES: usize = 10;
/// Most commands of another kind that are listed.
const MOST_LISTED: usize = 5;

/// Asks which of all checks run before each push. Ticked are those that run unasked, and tests and
/// linters whose whole text is on the screen. An answer is for that text: what differs by the time
/// of the answer is shown again.
fn ask_which(
    repo: &preci_core::git::Repo,
    found: &mut Vec<DiscoveredCheck>,
) -> Result<(), dialoguer::Error> {
    loop {
        let mut choices = offers(found);
        // No other ones than those on the screen.
        choices.truncate(shown_of(choices.len(), MOST_CHOICES));
        // What isn't on the screen whole takes more than one key.
        choices.retain(|o| o.whole);
        if choices.is_empty() {
            return Ok(());
        }
        let here: Vec<&DiscoveredCheck> = found.iter().filter(|c| runs_here(c)).collect();
        let width = terminal_width().saturating_sub(8);
        let own = here
            .iter()
            .map(|c| (cut(&format!("{}: {}", c.name, command_of(c)), width), true));
        let others = choices
            .iter()
            .map(|o| (cut(&offer_line(o), width), o.sensible));
        let items: Vec<(String, bool)> = own.chain(others).collect();
        let answer = MultiSelect::with_theme(&theme::theme())
            .with_prompt(copy::PICK_QUESTION)
            .items_checked(items)
            .interact_on(&console::Term::stdout())?;
        let here: Vec<String> = here.iter().map(|c| c.name.clone()).collect();
        let now = preci_discover::discover_detected(repo).unwrap_or_default();
        let marks = |found: &[DiscoveredCheck]| -> Vec<(String, String)> {
            offers(found)
                .into_iter()
                .map(|o| (o.name, o.mark))
                .collect()
        };
        if marks(&now) != marks(found) {
            println!("The scripts have changed since they were shown. This is what they do now:");
            *found = now;
            print!("{}", overview(found, terminal_width()));
            println!();
            continue;
        }
        for (i, name) in here.iter().enumerate() {
            if !answer.contains(&i) {
                leave_out(found, name);
            }
        }
        for i in answer.into_iter().filter(|i| *i >= here.len()) {
            pick(found, &choices[i - here.len()].name);
        }
        return Ok(());
    }
}

/// `j/test: npm test (needs the database or container of its job)`
fn offer_line(offer: &Offer) -> String {
    let folder = offer.cwd.as_ref();
    let folder = folder.map_or(String::new(), |dir| format!(" in {}", dir.display()));
    let command = cut(&offer.command, usize::MAX);
    format!("{}: {command}{folder} ({})", offer.name, offer.why.text())
}

fn cannot_pick(name: &str, found: &[DiscoveredCheck]) -> String {
    let offers = offers(found);
    if let Some(reason) = refused(found, name)
        && let Some(check) = found.iter().find(|c| c.name == name)
    {
        let mut def = check.def.clone();
        def.r#where = Where::Local;
        def.depends_on.clear();
        let mut block = String::new();
        render_check(&mut block, name, &def, None);
        return format!(
            "`{name}` can't be picked, because it {}: `{}`. As a check it would do that on each push. Better pick or write a script that only checks. If a person wants this one all the same, they can add it below `checks:` in .preci.yml by hand:\n\n{block}\nThen run `preci doctor`.",
            reason.why.text(),
            cut(&reason.line, 300)
        );
    }
    let Some(first) = offers.first() else {
        return format!(
            "`{name}` is no check that preci could run here, and it found no other one to pick. Write your test command into .preci.yml. To make that file, run `preci init --yes`."
        );
    };
    let names: Vec<&str> = offers.iter().map(|o| o.name.as_str()).collect();
    format!(
        "`{name}` is no check that preci could run here. Those to pick from are: {}. Run `{}`.",
        names.join(", "),
        pick_command(first)
    )
}

fn same_checks(config: &Config, found: &[DiscoveredCheck]) -> bool {
    let kept = || found.iter().filter(|c| c.is_check());
    config.checks.len() == kept().count()
        && kept().all(|c| config.checks.get(&c.name) == Some(&c.def))
}

/// A command as a person would type it: arguments with spaces or quotes are quoted.
pub(crate) fn display_command(run: &[String]) -> String {
    run.iter()
        .map(|a| {
            if a.is_empty() || a.contains(|c: char| c.is_whitespace() || c == '"' || c == '\'') {
                format!("\"{}\"", a.replace('"', "\\\""))
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn saved_line(found: &[DiscoveredCheck]) -> String {
    let here = found.iter().filter(|c| runs_here(c)).count();
    let hosted = found
        .iter()
        .filter(|c| !runs_here(c) && c.is_check())
        .count();
    if here == 0 && !found.is_empty() {
        if let Some(offer) = offers(found).first() {
            return format!(
                "✓ Saved .preci.yml. Nothing in it runs on this computer yet. Next: pick a check, and pushes are checked: `{}`.",
                pick_command(offer)
            );
        }
        return "✓ Saved .preci.yml. Nothing in it runs on this computer yet. Next: open it and add your test command. Until then no push is checked. Then try it: `preci run`.".to_string();
    }
    let others = match hosted {
        0 => String::new(),
        n => format!(", {n} more only in hosted CI"),
    };
    format!(
        "✓ Saved .preci.yml with {here} check{}{others}. Commit it so your team and CI share it. Try it now: `preci run`.",
        if here == 1 { "" } else { "s" }
    )
}

fn runs_here(check: &DiscoveredCheck) -> bool {
    check.def.r#where != Where::Remote
}

/// The width that the tables may have. Without a terminal it is 100 columns.
fn terminal_width() -> usize {
    let term = console::Term::stdout();
    let size = term.is_term().then(|| term.size_checked()).flatten();
    size.map_or(100, |(_, columns)| usize::from(columns))
}

/// What preci found: the checks that run here, then the steps that don't and why.
fn overview(found: &[DiscoveredCheck], width: usize) -> String {
    let (here, not_here): (Vec<_>, Vec<_>) = found.iter().partition(|c| runs_here(c));
    let mut out = String::new();
    let offered = offers(found);
    if here.is_empty() {
        let pick = if offered.is_empty() {
            ""
        } else {
            "pick one below, or "
        };
        out.push_str(&format!(
            "preci found no check that it can run on this computer, so a push is not checked yet.\nNext: {pick}save the file and add your test command to it.\n",
        ));
    } else {
        out.push_str("Checks preci found:\n\n");
        let rows = here
            .iter()
            .map(|c| [c.name.clone(), command_of(c), c.origin.clone()]);
        out.push_str(&table(["NAME", "COMMAND", "SOURCE"], rows, width));
        for c in &here {
            if let Some(Note::Without(names)) = &c.note {
                let text = format!(
                    "{} runs without {}: only GitHub has or needs the value.",
                    c.name,
                    names.join(", ")
                );
                out.push_str(&format!("\n{}\n", cut(&text, width)));
            }
        }
    }
    out.push_str(&to_pick(found, width));
    let (out_of_reach, not_here): (Vec<_>, Vec<_>) =
        not_here.into_iter().partition(|c| stays_out(c).is_some());
    if !out_of_reach.is_empty() {
        out.push_str("\nThese stay out, because they do more than check:\n\n");
        let rows = out_of_reach
            .iter()
            .take(shown_of(out_of_reach.len(), MOST_LISTED));
        let rows = rows.filter_map(|c| {
            let reason = stays_out(c)?;
            Some([
                c.name.clone(),
                reason.line.clone(),
                reason.why.text().to_string(),
            ])
        });
        out.push_str(&table(["NAME", "WHAT IT DOES", "WHY"], rows, width));
        match out_of_reach.len() - shown_of(out_of_reach.len(), MOST_LISTED) {
            0 => {}
            n => out.push_str(&format!("  and {n} more\n")),
        }
    }
    let (hosted, steps): (Vec<_>, Vec<_>) = not_here.into_iter().partition(|c| c.is_check());
    let counts = counted(&steps);
    let own: Vec<String> = hosted
        .iter()
        .filter_map(|c| Some((c, own_check(c)?)))
        .filter(|(c, own)| {
            !offered
                .iter()
                .any(|o| o.name == c.name || o.command == *own)
        })
        .map(|(c, own)| format!("  {}: {own}", c.name))
        .collect();
    // What the heads, the empty lines and the counts need is not there for the rows.
    let taken = [hosted.len(), own.len(), counts.len()].map(|n| if n > 0 { 3 } else { 0 });
    let room = LINES.saturating_sub(taken.iter().sum::<usize>() + 3 + counts.len());
    // A table without a row says nothing.
    let for_own = own.len().min(room / 2).max(2);
    let for_hosted = room.saturating_sub(own.len().min(for_own)).max(2);

    if !hosted.is_empty() {
        out.push_str("\nOnly hosted CI runs these:\n\n");
        let rows = hosted.iter().take(shown_of(hosted.len(), for_hosted));
        let rows = rows.map(|c| {
            let (command, why) = match &c.note {
                Some(Note::NotHere(NotHere { why, line, .. })) => match why {
                    Why::Condition | Why::ReleaseJob => (command_of(c), why.text()),
                    _ => (line.clone(), why.text()),
                },
                _ => (command_of(c), "hosted CI only"),
            };
            [c.name.clone(), command, why.to_string()]
        });
        out.push_str(&table(["NAME", "COMMAND", "WHY"], rows, width));
        out.push_str(&and_more(hosted.len(), for_hosted));
    }
    if !own.is_empty() {
        out.push_str("\nOf these, preci can run a part or another form here:\n\n");
        for line in own.iter().take(shown_of(own.len(), for_own)) {
            out.push_str(&format!("{}\n", cut_line(line, width)));
        }
        out.push_str(&and_more(own.len(), for_own));
    }
    let maybe =
        |c: &&DiscoveredCheck| matches!(&c.note, Some(Note::NotHere(n)) if n.why.may_be_a_check());
    let own_entries = grouped(found.to_vec()).len() == found.len();
    if own_entries && hosted.iter().any(maybe) {
        out.push_str(
            "\nIf one of them can run here, delete its `where: remote` line in .preci.yml.\n",
        );
    }
    if !counts.is_empty() {
        out.push_str("\nThe other steps are no checks, so they are not saved:\n\n");
        for line in &counts {
            out.push_str(&format!("{}\n", cut_line(line, width)));
        }
    }
    out
}

/// Why a script of the repo that looks like a check is none.
fn stays_out(check: &DiscoveredCheck) -> Option<&NotHere> {
    match &check.note {
        Some(Note::NotHere(n)) if check.source != Source::Workflow && n.why.does_harm() => Some(n),
        _ => None,
    }
}

/// All that an offer runs, so that nobody picks what they haven't seen.
fn text_of_offer(offer: &Offer, width: usize) -> String {
    let mut out = String::new();
    for line in preci_discover::without_keys(&offer.command).lines() {
        out.push_str(&format!("    {line}\n"));
    }
    out + &scripts_of(offer, width)
}

/// Said about an offer that starts something which isn't on the screen.
pub(super) const CANT_SEE: &str = "preci can't see what this starts";

/// The command that saves an offer with exactly this text.
pub(super) fn pick_command(offer: &Offer) -> String {
    format!("preci init --yes --pick {}@{}", offer.name, offer.mark)
}

/// The scripts that an offer runs, in whole.
fn scripts_of(offer: &Offer, width: usize) -> String {
    let width = width.saturating_sub(6).max(20);
    let mut lines: Vec<String> = vec![];
    for text in offer.script.iter().flat_map(|s| s.lines()) {
        let mut line = String::new();
        for word in text.split(' ') {
            let long = console::measure_text_width(&line) + console::measure_text_width(word);
            if !line.is_empty() && long + 1 > width {
                lines.push(std::mem::take(&mut line));
                line.push_str("  ");
            } else if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
        lines.push(line);
    }
    let mut out = String::new();
    for line in &lines {
        out.push_str(&format!("    {line}\n"));
    }
    if !offer.whole {
        out.push_str(&format!(
            "    {CANT_SEE}. Look into the files first. Then: `{}`\n",
            pick_command(offer)
        ));
    }
    out
}

/// The checks that preci found and runs only when a person says so.
fn to_pick(found: &[DiscoveredCheck], width: usize) -> String {
    let offers = offers(found);
    let Some(first) = offers.first() else {
        return String::new();
    };
    let mut out = String::from("\nThese can run here too, if you pick them:\n\n");
    let rows = offers.iter().take(shown_of(offers.len(), MOST_CHOICES));
    let rows = rows.map(|o| [o.name.clone(), o.command.clone(), o.why.text().to_string()]);
    out.push_str(&table(["NAME", "COMMAND", "WHY NOT YET"], rows, width));
    match offers.len() - shown_of(offers.len(), MOST_CHOICES) {
        0 => {}
        n => out.push_str(&format!("  and {n} more\n")),
    }
    let shown = offers.iter().take(shown_of(offers.len(), MOST_CHOICES));
    let shown: Vec<&Offer> = shown
        .filter(|o| !o.script.is_empty() || o.command.contains('\n') || !o.whole)
        .collect();
    if !shown.is_empty() {
        out.push_str("\nWhat they run:\n\n");
    }
    for offer in shown {
        let why = format!("{} (not yet because of: {})", offer.name, offer.line);
        out.push_str(&format!("  {}\n", cut(&why, width.saturating_sub(2))));
        if offer.command.contains('\n') {
            out.push_str(&text_of_offer(offer, width));
        } else {
            out.push_str(&scripts_of(offer, width));
        }
    }
    out.push_str(&format!(
        "\nTo run one on each push: `{}`.\n",
        pick_command(first)
    ));
    out
}

/// How many lines may follow the table of the checks that run here.
const LINES: usize = 25;

/// How many of `all` rows to show in `room` lines, one of which says how many are missing.
fn shown_of(all: usize, room: usize) -> usize {
    if all <= room { all } else { room - 1 }
}

fn and_more(all: usize, room: usize) -> String {
    match all - shown_of(all, room) {
        0 => String::new(),
        n => format!("  and {n} more, all in the workflows\n"),
    }
}

/// The command in a step that can run here, although the whole step can't.
fn own_check(check: &DiscoveredCheck) -> Option<&str> {
    match &check.note {
        Some(Note::NotHere(n)) if !n.why.may_be_a_check() => n.check.as_deref(),
        _ => None,
    }
}

/// One line for each reason, the most frequent one first. Steps that nobody can tell anything about
/// have their names there, because one of them could be a check after all.
fn counted(steps: &[&DiscoveredCheck]) -> Vec<String> {
    let mut reasons: Vec<(Why, Vec<&str>)> = vec![];
    for step in steps {
        let Some(Note::NotHere(n)) = &step.note else {
            continue;
        };
        match reasons.iter_mut().find(|(why, _)| *why == n.why) {
            Some((_, names)) => names.push(&step.name),
            None => reasons.push((n.why, vec![&step.name])),
        }
    }
    reasons.sort_by_key(|(_, names)| std::cmp::Reverse(names.len()));
    let line = |(why, names): (Why, Vec<&str>)| {
        let named = match why.may_be_a_check() {
            true => format!(": {}", names.join(", ")),
            false => String::new(),
        };
        format!("  {}{named}", why.count(names.len()))
    };
    reasons.into_iter().map(line).collect()
}

/// [`cut`], but the spaces in front stay.
fn cut_line(line: &str, width: usize) -> String {
    format!("  {}", cut(line, width.saturating_sub(2)))
}

fn command_of(check: &DiscoveredCheck) -> String {
    // A shell check is one string the shell reads: show it as written.
    match (check.def.shell, check.def.run.as_slice()) {
        // The first line only says which shell to use.
        (true, [one]) => ["set -eo pipefail\n", "set -e\n"]
            .iter()
            .find_map(|options| one.strip_prefix(options))
            .unwrap_or(one)
            .to_string(),
        _ => display_command(&check.def.run),
    }
}

/// `text` on one line of at most `width` columns. Of a text with several lines it is the first,
/// with `…` for the others.
fn cut(text: &str, width: usize) -> String {
    let text = preci_discover::without_keys(text);
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let mut line: String = lines
        .next()
        .unwrap_or("")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if lines.next().is_some() {
        line.push_str(" …");
    }
    console::truncate_str(&line, width, "…").into_owned()
}

/// Rows under a head. No line is wider than `width`: the first two columns give
/// way before the last one, which says where a check is from or why it does not run.
fn table(head: [&str; 3], rows: impl Iterator<Item = [String; 3]>, width: usize) -> String {
    const LEAST: usize = 8;
    let mut rows: Vec<[String; 3]> = rows.map(|r| r.map(|cell| cut(&cell, usize::MAX))).collect();
    rows.insert(0, head.map(str::to_string));
    let mut widths = [0, 1, 2].map(|col| {
        let cells = rows.iter().map(|r| console::measure_text_width(&r[col]));
        cells.max().unwrap_or(0)
    });
    // Two columns in front of each cell.
    while widths.iter().sum::<usize>() + 6 > width {
        let [name, command, last] = &mut widths;
        let widest = name.max(command);
        let gives = if *widest > LEAST { widest } else { last };
        if *gives <= LEAST {
            break;
        }
        *gives -= 1;
    }
    let mut out = String::new();
    for row in &rows {
        let mut line = String::new();
        for (cell, width) in row.iter().zip(widths) {
            let cell = cut(cell, width);
            let gap = width - console::measure_text_width(&cell);
            line.push_str(&format!("  {cell}{}", " ".repeat(gap)));
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Writing the YAML

/// `value` as a YAML flow value. JSON is valid YAML, so strings, lists and maps are written in
/// their JSON form, which needs no quoting rules of our own.
fn flow<T: Serialize + ?Sized>(value: &T) -> String {
    serde_json::to_string(value).expect("a check value serializes")
}

fn word<T: Serialize + ?Sized>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(s)) => s,
        _ => String::new(),
    }
}

/// A check name as a YAML key: bare when it is plainly a word, quoted otherwise.
fn key(name: &str) -> String {
    let plain = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && !matches!(
            name.to_ascii_lowercase().as_str(),
            "true" | "false" | "null" | "yes" | "no" | "on" | "off" | "y" | "n"
        );
    if plain { name.to_string() } else { flow(name) }
}

fn render_check(out: &mut String, name: &str, def: &CheckDef, note: Option<&Note>) {
    // A new field stops this from compiling: write it out below, or say why not.
    let CheckDef {
        run: _,
        shell: _,
        cwd: _,
        env: _,
        timeout: _,
        depends_on: _,
        paths: _,
        report: _,
        parser: _,
        rerun_failed: _,
        required: _,
        r#where: _,
        os: _,
        kind: _,
        // Detection sets none of these. The first names hosted jobs, which it doesn't list. The
        // others need a budget, an org with build hosts, or a rule or limit that only a person
        // knows.
        replaces: _,
        eval: _,
        host: _,
        when: _,
        fix: _,
        memory: _,
    } = def;
    out.push_str(&format!("  {}:\n", key(name)));
    if let Some(Note::Without(names)) = note {
        let text = format!(
            "GitHub also sets {}. Only GitHub knows the value.",
            names.join(", ")
        );
        out.push_str(&format!("    # {}\n", cut(&text, usize::MAX)));
    }
    if let Some(Note::NotHere(n)) = note
        && let Some(own) = n.check.as_ref().filter(|_| !n.why.may_be_a_check())
    {
        let text = format!("This can run here, as a check of its own: {own}");
        out.push_str(&format!("    # {}\n", cut(&text, usize::MAX)));
    }
    let mut field = |k: &str, v: String| out.push_str(&format!("    {k}: {v}\n"));
    field("run", flow(&def.run));
    if def.shell {
        field("shell", "true".into());
    }
    if let Some(cwd) = &def.cwd {
        field("cwd", flow(cwd));
    }
    if !def.env.is_empty() {
        field("env", flow(&def.env));
    }
    if let Some(t) = def.timeout {
        field("timeout", flow(&humantime::format_duration(t).to_string()));
    }
    if !def.depends_on.is_empty() {
        field("depends_on", flow(&def.depends_on));
    }
    if !def.paths.is_empty() {
        field("paths", flow(&def.paths));
    }
    if let Some(report) = &def.report {
        field("report", flow(report));
    }
    if let Some(parser) = &def.parser {
        field("parser", flow(&word(parser)));
    }
    let default_reruns = u32::from(def.kind == CheckKind::Test);
    if def.rerun_failed != default_reruns {
        field("rerun_failed", def.rerun_failed.to_string());
    }
    if !def.required {
        field("required", "false".into());
    }
    if def.r#where != Where::Local {
        let why = match note {
            Some(Note::NotHere(n)) => format!("   # {}", n.why.text()),
            Some(Note::Steps(n)) => format!("   # {n} steps that only hosted CI runs"),
            _ => String::new(),
        };
        field("where", word(&def.r#where) + &why);
    }
    if !def.os.is_empty() {
        let os: Vec<String> = def.os.iter().map(word).collect();
        field("os", flow(&os));
    }
    if def.kind != CheckKind::Other {
        field("kind", word(&def.kind));
    }
}

/// The text of a `.preci.yml` for these checks. It has the settings preci uses for detected
/// checks, so saving the file changes nothing about what blocks.
pub(crate) fn render_yml(found: &[DiscoveredCheck]) -> String {
    let offers = offers(found);
    let found = grouped(found.to_vec());
    let mut out = String::new();
    out.push_str("# The checks that preci runs on your computer before a push. Edit freely. Get preci: https://github.com/manaspros/preci\n");
    let checks = found.iter().filter(|c| c.is_check());
    out.push_str(match checks.clone().next() {
        Some(_) => "version: 1\nchecks:\n",
        None => "version: 1\nchecks: {}\n",
    });
    for c in checks {
        render_check(&mut out, &c.name, &c.def, c.note.as_ref());
    }
    // Those with an entry of their own say it there.
    let own = |o: &&Offer| !found.iter().any(|c| c.is_check() && c.name == o.name);
    let more: Vec<&Offer> = offers.iter().filter(own).take(MOST_LISTED).collect();
    if let Some(first) = more.first() {
        out.push_str(&format!(
            "  # These can run here too. To pick one: `preci init --yes --pick {}`\n",
            first.name
        ));
        for offer in &more {
            out.push_str(&format!("  #   {}\n", cut(&offer_line(offer), usize::MAX)));
        }
    }
    let triggers: Vec<String> = [Trigger::Push, Trigger::Pr].iter().map(word).collect();
    out.push_str(&format!("triggers: {}\n", flow(&triggers)));
    out.push_str(&format!(
        "mode: {}   # a failing check: block stops the push, warn reports it, async runs in the background\n",
        word(&DEFAULT_MODE)
    ));
    out.push_str(&format!(
        "guard: {}   # a weakened test: warn shows it, block stops the push until a person approves\n",
        word(&DEFAULT_GUARD)
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use preci_core::config::{GuardMode, Mode, Os, ParserKind, ReportFormat, ReportSpec};
    use preci_discover::Source;
    use std::collections::BTreeMap;
    use std::time::Duration;

    fn def(run: &[&str]) -> CheckDef {
        CheckDef {
            run: run.iter().map(|s| s.to_string()).collect(),
            shell: false,
            cwd: None,
            env: BTreeMap::new(),
            timeout: None,
            depends_on: vec![],
            paths: vec![],
            report: None,
            parser: None,
            rerun_failed: 0,
            required: true,
            r#where: Where::Local,
            os: vec![],
            kind: CheckKind::Other,
            replaces: vec![],
            eval: None,
            host: None,
            when: None,
            fix: None,
            memory: None,
        }
    }

    fn found(name: &str, def: CheckDef) -> DiscoveredCheck {
        DiscoveredCheck {
            name: name.into(),
            def,
            source: Source::Scripts,
            note: None,
            origin: format!("package.json#scripts.{name}"),
        }
    }

    #[test]
    fn every_field_round_trips() {
        let mut full = def(&["cargo", "test", "--", "a b", "q\"uote", "ünï"]);
        full.shell = true;
        full.cwd = Some("sub\\dir".into());
        full.env = BTreeMap::from([("A".to_string(), "x: y # z".to_string())]);
        full.timeout = Some(Duration::from_secs(90));
        full.depends_on = vec!["lint".into()];
        full.paths = vec!["src/**".into()];
        full.report = Some(ReportSpec {
            format: ReportFormat::Junit,
            path: "out/junit.xml".into(),
        });
        full.parser = Some(ParserKind::Tsc);
        full.rerun_failed = 3;
        full.required = false;
        full.r#where = Where::Remote;
        full.os = vec![Os::Linux, Os::Windows];
        full.kind = CheckKind::Test;
        let checks = vec![
            found("lint", def(&["npm", "run", "lint"])),
            found("on", def(&["true"])),
            found("odd name!", def(&["x"])),
            found("full", full),
        ];
        let yml = render_yml(&checks);
        let config = parse_config(&yml).unwrap_or_else(|e| panic!("{e}\n{yml}"));
        assert!(same_checks(&config, &checks), "{yml}");
        assert_eq!(config.mode, Mode::Block);
        assert_eq!(config.guard, GuardMode::Warn);
        assert_eq!(config.triggers, [Trigger::Push, Trigger::Pr]);
    }

    #[test]
    fn defaults_are_left_out() {
        let mut test = def(&["npm", "test"]);
        test.kind = CheckKind::Test;
        test.rerun_failed = 1;
        let yml = render_yml(&[found("test", test)]);
        assert!(
            yml.contains("kind: test") && !yml.contains("rerun_failed"),
            "{yml}"
        );
        assert!(!yml.contains("required") && !yml.contains("shell") && !yml.contains("where"));
    }

    fn not_here(name: &str, run: &str, why: Why) -> DiscoveredCheck {
        let mut check = found(name, def(&[run]));
        check.def.r#where = Where::Remote;
        check.def.shell = true;
        check.source = Source::Workflow;
        check.note = Some(Note::NotHere(NotHere {
            is_check: why != Why::Publishes,
            ..NotHere::new(why, run.lines().last().unwrap())
        }));
        check
    }

    #[test]
    fn what_does_not_run_here_is_listed_apart() {
        let text = overview(
            &[
                found("lint", def(&["npm", "run", "lint it"])),
                not_here("ship", "npm ci\nnpm publish", Why::Publishes),
                not_here("odd", "odd-tool", Why::Unclear),
            ],
            100,
        );
        let (here, rest) = text.split_once("Only hosted CI runs these:").unwrap();
        assert!(here.contains("NAME") && here.contains("SOURCE"), "{text}");
        assert!(here.contains("npm run \"lint it\"  package.json#scripts.lint"));
        assert!(!here.contains("odd"), "{text}");
        let (hosted, others) = rest.split_once("The other steps are no checks").unwrap();
        assert!(
            hosted.contains("odd   odd-tool  not clearly a check"),
            "{text}"
        );
        assert!(hosted.contains("delete its `where: remote` line"), "{text}");
        assert!(!hosted.contains("ship"), "{text}");
        assert!(others.contains("  1 step publishes, deploys or sends something\n"));

        let only_harm = [
            found("lint", def(&["x"])),
            not_here("ship", "npm publish", Why::Publishes),
        ];
        // The reason is what the reader needs most.
        let narrow = overview(&[not_here(&"n".repeat(60), "x", Why::EndToEnd)], 80);
        assert!(narrow.contains(Why::EndToEnd.text()), "{narrow}");
        // Nobody is told how to publish from here.
        assert!(!overview(&only_harm, 100).contains("where: remote"));
    }

    /// A check in a step that can't run here is named with its command, on the screen and in the file.
    #[test]
    fn a_part_that_can_run_here_is_named() {
        let mut step = not_here("t", "pip install x\npytest -q", Why::Installs);
        if let Some(Note::NotHere(n)) = &mut step.note {
            n.check = Some("pytest -q".into());
        }
        let step = [step];
        let shown = overview(&step, 100);
        assert!(
            shown.contains("pytest -q ") && shown.contains("--pick t`"),
            "{shown}"
        );
        // Once is enough.
        assert!(!shown.contains("t: pytest -q"), "{shown}");
        let yml = render_yml(&step);
        assert!(
            yml.contains("    # This can run here, as a check of its own: pytest -q\n"),
            "{yml}"
        );
        assert!(same_checks(&parse_config(&yml).unwrap(), &step));
    }

    /// However many there are, about 25 lines follow the first table.
    #[test]
    fn the_rest_is_never_long() {
        let reasons = [
            Why::Publishes,
            Why::Installs,
            Why::Settings,
            Why::Action,
            Why::OnlyOnGitHub,
            Why::Unclear,
            Why::Outside,
            Why::Repo,
            Why::ReleaseJob,
            Why::EndToEnd,
            Why::Condition,
            Why::Shell,
        ];
        for (kinds, most) in [(6, 26), (12, 36)] {
            let mut all = vec![];
            for (i, why) in reasons[..kinds].iter().cycle().take(120).enumerate() {
                let mut step = not_here(&format!("s{i}"), "npm test", *why);
                if let Some(Note::NotHere(n)) = &mut step.note {
                    n.is_check = i % 5 < 3;
                    n.check = (i % 5 == 0).then(|| format!("npx prettier --check {i}"));
                }
                all.push(step);
            }
            let text = overview(&all, 100);
            let (_, rest) = text.split_once("Only hosted CI runs these").unwrap();
            assert!(rest.lines().count() <= most, "{text}");
            // No table is empty.
            assert!(rest.contains("  s0    npm test"), "{text}");
            assert!(rest.contains("  s0: npx prettier"), "{text}");
            assert!(rest.matches(" more, all in the workflows").count() == 2);
        }
    }

    #[test]
    fn no_line_of_a_table_is_wider_than_the_terminal() {
        let long = "x".repeat(32_000);
        let script = format!("\n  echo \u{1b}[31m{long}\n  npm test\n");
        let checks = [
            found(&"n".repeat(90), def(&["npm", "test"])),
            found("wide", def(&["日本語".repeat(80).as_str()])),
            found("long", def(&[&script])),
            not_here("ship", &script, Why::Publishes),
            not_here("ship2", &long, Why::ReleaseJob),
        ];
        for width in [40, 80, 100, 200] {
            let text = overview(&checks, width);
            for line in text.lines().filter(|l| l.starts_with("  ")) {
                assert!(
                    console::measure_text_width(line) <= width,
                    "{width}: {line}"
                );
                assert!(!line.contains('\u{1b}'));
            }
        }
        assert_eq!(cut("\n a\n b\n", 10), "a …");
        assert_eq!(cut("abcdef", 4), "abc…");
    }

    #[test]
    fn without_a_check_for_here_that_comes_first() {
        let ship = [not_here("ship", "npm publish", Why::Publishes)];
        assert!(overview(&ship, 100).starts_with("preci found no check that it can run on this"));
        assert!(saved_line(&ship).contains("Nothing in it runs on this computer yet. Next:"));
        assert!(!saved_line(&ship).contains("0 checks"));
        let both = [found("a", def(&["x"])), ship[0].clone()];
        assert!(saved_line(&both).contains("with 1 check. Commit it"));
        let odd = [both[0].clone(), not_here("odd", "odd-tool", Why::Unclear)];
        assert!(saved_line(&odd).contains("with 1 check, 1 more only in hosted CI."));
    }

    #[test]
    fn notes_are_comments_that_change_nothing() {
        let mut test = found("test", def(&["cargo", "test"]));
        test.note = Some(Note::Without(vec!["A".into(), "B\nmode: warn".into()]));
        let checks = [
            test,
            not_here("odd", "odd-tool", Why::Unclear),
            not_here("ship", "npm publish", Why::Publishes),
        ];
        let yml = render_yml(&checks);
        assert!(yml.contains("where: remote   # not clearly a check\n"));
        assert!(!yml.contains("npm publish"), "{yml}");
        assert!(yml.contains("    # GitHub also sets A, B"), "{yml}");
        assert!(same_checks(&parse_config(&yml).unwrap(), &checks), "{yml}");
    }
}
