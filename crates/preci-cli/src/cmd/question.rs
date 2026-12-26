//! What a person is asked before something they have to agree to, in the words of preci alone.
//!
//! The same [`Question`] is shown at a terminal ([`super::approve`]) and in a harness
//! ([`super::in_harness`]). Everything that decides what a yes means is in its text or its hash.

use preci_core::git::Repo;
use preci_core::hash::canonical_hash;
use preci_core::repo_name::RepoName;
use preci_core::report::{GuardFlag, count_of};

use super::secrets;
use super::store::Store;
use crate::approvals::rule_name;
use crate::contacts::Held;
use crate::given::{Via, harmless};
use crate::trust::{Command, Pending, PendingSet};

/// What `preci approve` is given to approve commands instead of a run.
pub(super) const POLICY: &str = "policy";

/// What waits for a person.
pub(super) enum Question {
    /// Addresses that only the default branch names, so preci has not contacted them yet.
    Addresses(Vec<Held>),
    /// The shared checks have another history than before.
    Replaced {
        name: RepoName,
        change: crate::shared::Replaced,
    },
    /// With the commit of the default branch whose checks are shown.
    Commands(Pending, Option<String>),
    Flags {
        run: String,
        input_hash: String,
        flags: Vec<GuardFlag>,
    },
}

/// A piece of the text that must not be torn apart.
pub(super) struct Piece {
    /// The first one names the item.
    pub lines: Vec<String>,
    /// What a yes to this piece approves, as in [`Question::items`].
    pub item: Option<String>,
}

fn words(lines: Vec<String>) -> Piece {
    Piece { lines, item: None }
}

fn item_of(shared: Option<&RepoName>, command: &Command) -> String {
    canonical_hash(&(shared.map(ToString::to_string), command))
}

impl Question {
    /// Whether a yes to it is one that a person may leave to agents. Anything else is the person's.
    pub fn agent_may_answer(&self) -> bool {
        match self {
            Question::Commands(..) => true,
            Question::Addresses(_) | Question::Replaced { .. } | Question::Flags { .. } => false,
        }
    }

    /// What waits in `repo` for `preci approve policy`, first things first.
    pub fn of_policy(repo: &Repo) -> anyhow::Result<Option<Question>> {
        let held = crate::resolve::held_addresses(repo)?;
        if !held.is_empty() {
            return Ok(Some(Question::Addresses(held)));
        }
        if let Ok(Some(name)) = crate::resolve::shared_of(repo) {
            crate::shared::current_now(&name, repo);
            if let Some(change) = crate::shared::replaced(&name) {
                return Ok(Some(Question::Replaced { name, change }));
            }
        }
        let resolved = crate::resolve::resolve(repo)?;
        match crate::trust::pending(repo, &resolved)? {
            Some(waiting) => {
                let commit = crate::resolve::main_commits(repo)?.0;
                Ok(Some(Question::Commands(waiting, commit)))
            }
            // Commands of the policy may wait, but there is no policy to look in.
            None => resolved.no_policy.map_or(Ok(None), |e| Err(e.into())),
        }
    }

    /// The hash of all that a yes covers. The text can't stand for it, because it hides secrets.
    pub fn hash(&self) -> String {
        let all = match self {
            Question::Addresses(held) => {
                serde_json::json!(held.iter().map(Held::asks).collect::<Vec<_>>())
            }
            Question::Replaced { name, change } => {
                serde_json::json!([name.to_string(), change.from, change.to])
            }
            Question::Commands(pending, _) => {
                let set = |s: &PendingSet| {
                    let shared = s.shared.as_ref().map(ToString::to_string);
                    serde_json::json!([s.from, shared, s.commands, s.gone])
                };
                serde_json::json!([pending.sets.iter().map(set).collect::<Vec<_>>()])
            }
            Question::Flags {
                run,
                input_hash,
                flags,
            } => serde_json::json!([run, input_hash, flags]),
        };
        canonical_hash(&all)
    }

    /// What it is about, whatever it is called now: the same findings have a new id in each run.
    pub fn subject(&self) -> String {
        match self {
            Question::Addresses(_) | Question::Replaced { .. } => self.hash(),
            Question::Commands(..) => canonical_hash(&self.items()),
            Question::Flags {
                input_hash, flags, ..
            } => canonical_hash(&(input_hash, flags)),
        }
    }

    /// What a no counts for: each command or finding, whatever it is asked about with.
    pub fn refusable(&self) -> Vec<String> {
        match self {
            Question::Commands(pending, _) => {
                let commands = pending.sets.iter().flat_map(|set| &set.commands);
                commands.map(canonical_hash).collect()
            }
            _ => self.items(),
        }
    }

    /// The commands that are asked about, none for another kind of question.
    pub fn commands(&self) -> Vec<crate::trust::Command> {
        let Question::Commands(pending, _) = self else {
            return Vec::new();
        };
        let all = pending.sets.iter().flat_map(|set| &set.commands);
        all.cloned().collect()
    }

    /// How much is asked about, in words.
    pub fn count(&self) -> String {
        match self {
            Question::Addresses(_) | Question::Replaced { .. } => "this".into(),
            Question::Commands(p, _) => count_of(p.count(), "command"),
            Question::Flags { flags, .. } => count_of(flags.len(), "guard finding"),
        }
    }

    /// Everything that a yes approves, one by one.
    pub fn items(&self) -> Vec<String> {
        match self {
            Question::Addresses(_) | Question::Replaced { .. } => vec![self.hash()],
            Question::Commands(pending, _) => {
                let of = |set: &PendingSet| -> Vec<String> {
                    let item = |c| item_of(set.shared.as_ref(), c);
                    set.commands.iter().map(item).collect()
                };
                pending.sets.iter().flat_map(of).collect()
            }
            Question::Flags { flags, .. } => flags.iter().map(canonical_hash).collect(),
        }
    }

    /// The question in one line.
    pub fn title(&self) -> String {
        match self {
            Question::Replaced { name, .. } => format!(
                "Use the new history of the shared checks {}?",
                crate::shared::shown(name)
            ),
            Question::Addresses(_) => "Let preci contact these addresses?".into(),
            Question::Commands(..) => {
                format!("Let {} run on this computer?", self.count())
            }
            Question::Flags { run, .. } => format!("Let {} of run {run} pass?", self.count()),
        }
    }

    /// Where it comes from and what it is, new things first.
    pub fn body(&self, repo: &Repo) -> Vec<Piece> {
        match self {
            Question::Replaced { name, change } => {
                let by = |commit: &str| {
                    crate::shared::author(name, commit)
                        .map_or_else(String::new, |by| format!(", by {by}"))
                };
                vec![
                    words(vec![
                        format!(
                            "The history of {} is not the one this computer knows.",
                            crate::shared::shown(name)
                        ),
                        "Someone rewrote it, or another owner now has that name.".into(),
                        "Look at that repo before you go on.".into(),
                        format!("  in use: {}{}", change.from, by(&change.from)),
                    ]),
                    Piece {
                        lines: vec![format!("  new:    {}{}", change.to, by(&change.to))],
                        item: Some(self.hash()),
                    },
                ]
            }
            Question::Addresses(held) => {
                let asks = held.iter().map(|h| format!("  {}", harmless(&h.asks())));
                vec![
                    words(vec![
                        "The default branch names addresses that preci has not contacted from here:"
                            .into(),
                    ]),
                    Piece {
                        lines: asks.collect(),
                        item: Some(self.hash()),
                    },
                ]
            }
            Question::Commands(p, _) => p.sets.iter().flat_map(|set| of_set(repo, set)).collect(),
            Question::Flags { flags, .. } => flags
                .iter()
                .map(|f| {
                    let message = harmless(&secrets::in_text(&f.message, &|word| {
                        secrets::is_name(repo, word)
                    }));
                    Piece {
                        lines: vec![format!("  {}: {message}", rule_name(f.rule))],
                        item: Some(canonical_hash(f)),
                    }
                })
                .collect(),
        }
    }

    /// What a yes covers, for how long.
    pub fn covers(&self) -> Vec<String> {
        match self {
            Question::Replaced { .. } => {
                vec!["Its commands are asked about on their own if they changed.".into()]
            }
            Question::Addresses(_) => {
                vec!["preci would fetch their checks and, for a server, send it results.".into()]
            }
            Question::Commands(p, _) => {
                let mut lines: Vec<String> = Vec::new();
                for set in &p.sets {
                    let line = match &set.shared {
                        None => "It covers exactly these, in this repo.".to_string(),
                        Some(name) => format!(
                            "It covers exactly these, in all repos here that share the checks of {}.",
                            crate::shared::shown(name)
                        ),
                    };
                    if !lines.contains(&line) {
                        lines.push(line);
                    }
                }
                lines
            }
            Question::Flags { .. } => {
                vec!["It covers this state of the repo. Any further change cancels it.".into()]
            }
        }
    }

    /// What a yes does, as the last line.
    pub fn yes(&self) -> &'static str {
        match self {
            Question::Addresses(_) => "Yes lets preci contact them from this repo.",
            Question::Replaced { .. } => "Yes uses the new history on this computer.",
            Question::Commands(..) => "Yes approves these commands on this computer.",
            Question::Flags { .. } => "Yes approves these guard findings.",
        }
    }

    /// Record a person's yes. The text says what counts now.
    pub fn agree(self, repo: &Repo, via: Via) -> anyhow::Result<String> {
        Ok(match self {
            Question::Addresses(held) => {
                crate::contacts::approved(repo, &held, via)?;
                "preci may contact them now. Run `preci run` to check.".into()
            }
            Question::Replaced { name, change } => {
                crate::shared::accept(&name, &change.to, via)?;
                format!(
                    "the shared checks of {} are now those of {}.",
                    crate::shared::shown(&name),
                    change.to
                )
            }
            Question::Commands(pending, commit) => {
                let n = pending.count();
                for set in pending.sets {
                    let how = crate::trust::How::Person;
                    let commit = commit.clone().filter(|_| set.shared.is_none());
                    let shared = set.shared.as_ref();
                    let via = Some(via.clone());
                    let said = set.commands.clone();
                    crate::trust::record(repo, shared, set.commands, how, commit, via)?;
                    // With their yes, which is saved, an earlier no to these is over.
                    crate::agent_yes::agreed(repo, &said);
                }
                format!(
                    "approved {} for this repo. Run `preci run` to check.",
                    count_of(n, "command")
                )
            }
            Question::Flags {
                run,
                input_hash,
                flags,
            } => {
                let paths = preci_core::paths::PreciPaths::for_repo(repo);
                crate::approvals::save(&paths, &input_hash, &run, &flags, via)?;
                format!(
                    "approved {} for run {run}. Run `preci run` to check.",
                    count_of(flags.len(), "flag")
                )
            }
        })
    }
}

/// The guard flags of `spec`, `r_1a2b3c4d` or `r_1a2b3c4d:rule`. `Err` says what is wrong with it.
pub(super) fn of_run(spec: &str, store: &Store) -> Result<Question, String> {
    let (run, rule) = super::approve::split_spec(spec)?;
    let report = store.find_report(&run)?;
    let picked = |f: &&GuardFlag| rule.is_none_or(|r| f.rule == r);
    let flags: Vec<GuardFlag> = report.guard.iter().filter(picked).cloned().collect();
    if flags.is_empty() {
        return Err(match rule {
            Some(r) => format!(
                "run {run} has no `{}` guard flag, so there is nothing to approve. Run `preci explain {run}` to see what it flagged.",
                rule_name(r)
            ),
            None => format!(
                "run {run} has no guard flags, so there is nothing to approve. Run `preci digest {run}` to see how it went."
            ),
        });
    }
    let input_hash = store
        .meta(&run)
        .and_then(|m| m.get("input_hash")?.as_str().map(String::from))
        .ok_or_else(|| {
            format!(
                "run {run} did not record its inputs, so an approval cannot be tied to it. Run `preci run` to make a fresh run, then approve that one."
            )
        })?;
    Ok(Question::Flags {
        run,
        input_hash,
        flags,
    })
}

/// Where a set comes from, then its commands: changed and new ones, those that are gone, the rest.
fn of_set(repo: &Repo, set: &PendingSet) -> Vec<Piece> {
    let by = match &set.shared {
        Some(name) => crate::shared::in_use(name).and_then(|c| crate::shared::author(name, &c)),
        None => own_author(repo).filter(|_| set.from.contains(".preci.yml")),
    };
    let by = by.map_or_else(String::new, |by| format!(", last changed by {by}"));
    let from = format!("From {}{}:", harmless(&set.from), harmless(&by));
    let mut pieces = vec![words(vec![from])];
    // No person has said yes to these: that stands wherever one of them does.
    let agents = |c: &Command| set.agents_only.contains(c);
    let mark = |c: &Command| match agents(c) {
        true => "  (approved by an agent only)",
        false => "",
    };
    let is_name = |word: &str| secrets::is_name(repo, word);
    let shown = |command: &Command| secrets::hide(command, &is_name).describe();
    let mut gone: Vec<&Command> = set.gone.iter().collect();
    let any_known = set.known.contains(&true) || !gone.is_empty();
    let (known, new): (Vec<_>, Vec<_>) =
        set.commands.iter().zip(&set.known).partition(|(_, k)| **k);
    for (command, _) in new {
        let old = gone.iter().position(|old| is_like(old, command));
        let lines = match old.map(|i| gone.remove(i)) {
            Some(old) => vec![
                format!("  (changed) {}", shown(command)),
                match agents(old) {
                    true => format!("     before (approved by an agent only): {}", shown(old)),
                    false => format!("     before: {}", shown(old)),
                },
            ],
            None if any_known => vec![format!("  (new) {}", shown(command))],
            None => vec![format!("  {}", shown(command))],
        };
        let item = Some(item_of(set.shared.as_ref(), command));
        pieces.push(Piece { lines, item });
    }
    pieces.extend(
        gone.iter()
            .map(|c| words(vec![format!("  (gone) {}{}", shown(c), mark(c))])),
    );
    pieces.extend(known.iter().map(|(c, _)| Piece {
        lines: vec![format!("  {}{}", shown(c), mark(c))],
        item: Some(item_of(set.shared.as_ref(), c)),
    }));
    pieces
}

/// Who changed `.preci.yml` last on the default branch.
fn own_author(repo: &Repo) -> Option<String> {
    let branch = repo.default_branch().ok()??;
    crate::shared::author_of(repo.command(), &branch, Some(".preci.yml"))
}

/// Whether `new` looks like a changed `old`: the same program and half of its words.
fn is_like(old: &Command, new: &Command) -> bool {
    if old.passes.is_some() || new.passes.is_some() {
        return false;
    }
    let words = |c: &Command| -> Vec<String> {
        let all = c.run.iter().flat_map(|w| w.split_whitespace());
        all.map(String::from).collect()
    };
    let (old, new) = (words(old), words(new));
    let same = old.iter().filter(|w| new.contains(w)).count();
    old.first() == new.first() && same * 2 >= old.len().max(new.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use preci_core::config::parse_config;

    fn set(old: &str, new: &str) -> PendingSet {
        let commands = |yaml: &str| crate::trust::commands_of(&parse_config(yaml).unwrap());
        let (old, new) = (commands(old), commands(new));
        PendingSet {
            from: "the shared checks of acme/checks (version abc1234)".into(),
            shared: None,
            known: new.iter().map(|c| old.contains(c)).collect(),
            gone: old.iter().filter(|c| !new.contains(c)).cloned().collect(),
            agents_only: Vec::new(),
            said_no: false,
            commands: new,
        }
    }

    fn lines(set: &PendingSet) -> Vec<String> {
        let fx = preci_testkit::fixture("empty");
        let question = Question::Commands(
            Pending {
                sets: vec![set.clone()],
            },
            None,
        );
        let body = question.body(&fx.repo);
        body.into_iter().flat_map(|piece| piece.lines).collect()
    }

    #[test]
    fn a_new_variable_of_the_person_is_shown_by_its_name() {
        let checks = "checks: { a: { run: [x] } }";
        let one = format!("pass_env: [NPM_TOKEN]\n{checks}");
        let other = format!("pass_env: [AWS_SECRET]\n{checks}");
        let said = lines(&set(&one, &other)).join("\n");
        let new = "(new) your variable AWS_SECRET, for `setup` and every check";
        assert!(said.contains(new), "{said}");
        assert!(said.contains("(gone) your variable NPM_TOKEN"), "{said}");
    }

    #[test]
    fn what_changed_comes_first_with_what_it_was() {
        let old =
            "checks: { a: { run: [npm, test] }, b: { run: [cargo, fmt] }, c: { run: [aa, x] } }";
        let new =
            "checks: { a: { run: [npm, test, --ci] }, c: { run: [aa, x] }, d: { run: [curl, x] } }";
        assert_eq!(
            lines(&set(old, new))[1..],
            [
                "  (new) curl x",
                "  (changed) npm test --ci",
                "     before: npm test",
                "  (gone) cargo fmt",
                "  aa x",
            ]
        );
        // Nobody approved anything here before, so there is nothing to tell apart.
        assert_eq!(
            lines(&set("checks: {}", old))[1..],
            ["  aa x", "  cargo fmt", "  npm test"]
        );
    }

    #[test]
    fn no_character_moves_the_text_and_no_secret_is_in_it() {
        let new = "checks: { a: { run: [\"x\\u202Etset\\u001b[2J\\nYes\", ghp_abcdefghijklmnopqrstuvwxyz0123456789], env: { API_TOKEN: AKIAABCDEFGHIJKLMNOP } } }";
        let set = set("checks: {}", new);
        let text = lines(&set).join("\n");
        assert_eq!(text.lines().count(), 2, "{text}");
        let bad = |c: char| c.is_control() && c != '\n' || ('\u{202a}'..='\u{202e}').contains(&c);
        assert!(!text.contains(bad), "{text:?}");
        assert!(!text.contains("ghp_a") && !text.contains("AKIAA"), "{text}");
        assert_eq!(harmless("a\u{2067}\u{200b}\tb"), r"a\u{2067}\u{200b}\tb");
        for blank in [
            '\u{3164}',
            '\u{13441}',
            '\u{13442}',
            '\u{13430}',
            '\u{2800}',
            '\u{ffa0}',
            '\u{a0}',
            '\u{2003}',
        ] {
            let shown = crate::trust::quoted(&format!("a{blank}b"));
            assert!(!shown.contains(blank), "{shown}");
            assert!(!harmless(&format!("a{blank}b")).contains(blank));
        }

        // What is hidden still counts.
        let hash = |set: &PendingSet| {
            Question::Commands(
                Pending {
                    sets: vec![set.clone()],
                },
                None,
            )
            .hash()
        };
        let mut other = set.clone();
        other.commands[0]
            .env
            .insert("API_TOKEN".into(), "AKIAPONMLKJIHGFEDCBA".into());
        assert_eq!(lines(&other).join("\n"), text);
        assert_ne!(hash(&other), hash(&set));
    }
}
