//! How a person gave each approval, and the news about it.
//!
//! An approval that nobody expected has to be seen: `preci status` lists them, and the next run in a
//! repo names each new one once.

use std::collections::BTreeSet;
use std::path::PathBuf;

use preci_core::git::Repo;
use preci_core::paths::PreciPaths;
use preci_core::repo_name::RepoName;
use preci_core::report::count_of;
use serde::{Deserialize, Serialize};

/// On one line, with nothing in it that could move a cursor or turn the reading direction.
pub(crate) fn harmless(text: &str) -> String {
    let show = |c: char| match c {
        ' ' | '"' | '\'' | '\\' => c.to_string(),
        c if looks_blank(c) => c.escape_unicode().to_string(),
        c => c.escape_debug().to_string(),
    };
    text.chars().map(show).collect()
}

/// Letters and signs that show nothing, and that Rust prints as they are.
fn looks_blank(c: char) -> bool {
    matches!(
        c,
        '\u{115f}' | '\u{1160}' | '\u{2800}' | '\u{3164}' | '\u{ffa0}' | '\u{fffc}' | '\u{1d159}'
            // Signs that only place hieroglyphs.
            | '\u{13430}'..='\u{1345f}'
    )
}

/// Where the person said yes. It says what preci was told, and is as good as that.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Via {
    /// `None` is a terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Files with hooks that could have given the second answer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hooks: Vec<String>,
    /// Files with hooks that could have changed the text of the first window.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changing_hooks: Vec<String>,
}

impl std::fmt::Display for Via {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Some(harness) = &self.harness else {
            return write!(f, "at a terminal");
        };
        write!(f, "in {}", harness.escape_debug())?;
        if let Some(version) = &self.version {
            write!(f, " {}", version.escape_debug())?;
        }
        for (files, what) in [
            (&self.hooks, "given the second answer"),
            (&self.changing_hooks, "changed the first window"),
        ] {
            if !files.is_empty() {
                let files = harmless(&files.join(", "));
                write!(f, ", with a hook that could have {what} ({files})")?;
            }
        }
        Ok(())
    }
}

/// One approval that counts here.
#[derive(Debug, Clone)]
pub struct Given {
    pub at: String,
    pub what: String,
    pub how: String,
    /// Not at a terminal, so an agent had a hand in it.
    in_harness: bool,
    /// Set when an agent approved it and no person was asked.
    pub agent: Option<crate::agent_yes::Yes>,
}

impl std::fmt::Display for Given {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let at = minute(&self.at);
        write!(f, "{} approved {}, {at} UTC", self.what, self.how)?;
        let back = self
            .agent
            .as_ref()
            .and_then(|yes| yes.taken_back.as_deref());
        match back {
            Some(back) => write!(f, ", taken back {} UTC", minute(back)),
            None => Ok(()),
        }
    }
}

/// 2026-12-25T10:36:16Z to the minute, for a person.
fn minute(at: &str) -> String {
    at.get(..16).unwrap_or(at).replace('T', " ")
}

/// Whether a person probably reads what this run says: no agent started it, and it writes to a
/// terminal. The hook of a test stands in for that in a debug build.
fn a_person_reads() -> bool {
    let stands_in = cfg!(debug_assertions) && std::env::var_os("PRECI_TEST_APPROVE_CODE").is_some();
    preci_core::agent::variable_now().is_none()
        && (stands_in || std::io::IsTerminal::is_terminal(&std::io::stderr()))
}

/// The approvals that count in `repo`, the newest first. Those from before preci wrote down how they
/// were given are left out.
pub fn all(repo: &Repo, shared: Option<&RepoName>) -> Vec<Given> {
    let mut found = Vec::new();
    for (at, commands, via) in crate::trust::given(repo, shared) {
        found.push(Given {
            at,
            what: count_of(commands, "command"),
            in_harness: via.harness.is_some(),
            how: via.to_string(),
            agent: None,
        });
    }
    // One entry for each approval, with the sets of all places together.
    let mut by_agent: Vec<crate::agent_yes::Yes> = Vec::new();
    for yes in crate::agent_yes::to_tell(repo) {
        match by_agent.iter_mut().find(|y| y.id == yes.id) {
            Some(known) => known.commands.extend(yes.commands),
            None => by_agent.push(yes),
        }
    }
    for yes in by_agent {
        found.push(Given {
            at: yes.at.clone(),
            what: count_of(yes.commands.len(), "command"),
            // Also an agent hears of what another one did.
            in_harness: true,
            how: format!(
                "by an agent, not by a person, with the reason \"{}\" ({})",
                harmless(&yes.reason),
                yes.id
            ),
            agent: Some(yes),
        });
    }
    for (at, address, via) in crate::contacts::given(repo) {
        found.push(Given {
            at,
            what: format!("the address {}", harmless(&address)),
            in_harness: via.harness.is_some(),
            how: via.to_string(),
            agent: None,
        });
    }
    if let Some((at, commit, via)) = shared.and_then(crate::shared::accepted) {
        found.push(Given {
            at,
            what: format!(
                "the new history of {} ({})",
                shared.map(crate::shared::shown).unwrap_or_default(),
                commit.get(..7).unwrap_or(&commit)
            ),
            in_harness: via.harness.is_some(),
            how: via.to_string(),
            agent: None,
        });
    }
    for approval in crate::approvals::all(&PreciPaths::for_repo(repo)) {
        if let Some(via) = approval.via {
            found.push(Given {
                at: approval.approved_at,
                what: format!(
                    "{} of run {}",
                    count_of(approval.flags.len(), "guard finding"),
                    approval.run
                ),
                in_harness: via.harness.is_some(),
                how: via.to_string(),
                agent: None,
            });
        }
    }
    found.sort_by(|a, b| (&b.at, &b.what, &b.how).cmp(&(&a.at, &a.what, &a.how)));
    found
}

fn told_file(paths: &PreciPaths, agent: bool) -> PathBuf {
    // Not in `approvals`: a change in there starts a run anew.
    paths.state.join(match agent {
        true => "approvals-told-agent",
        false => "approvals-told",
    })
}

/// The approvals that no run in `repo` has named yet, to a person or to an `agent`. After this they
/// count as named. An agent that hears of one doesn't keep it from the person. It hears only of those
/// from a harness, so that a good push after an approval at a terminal stays silent.
pub fn news(repo: &Repo, shared: Option<&RepoName>, agent: bool) -> Vec<String> {
    let file = told_file(&PreciPaths::for_repo(repo), agent);
    let told = std::fs::read_to_string(&file).unwrap_or_default();
    let told: BTreeSet<&str> = told.lines().collect();
    let mut now = all(repo, shared);
    now.retain(|given| given.in_harness || !agent);
    let lines: Vec<String> = now.iter().map(Given::to_string).collect();
    let new: Vec<(&Given, &String)> = now
        .iter()
        .zip(&lines)
        .filter(|(_, line)| !told.contains(line.as_str()))
        .collect();
    if new.is_empty() {
        return Vec::new();
    }
    // What an agent approved counts as told to the person only where one probably reads it. Until
    // then, each run says it again.
    let reads = !agent && a_person_reads();
    let keep: Vec<&str> = now
        .iter()
        .zip(&lines)
        .filter(|(given, _)| agent || reads || given.agent.is_none())
        .map(|(_, line)| line.as_str())
        .collect();
    // When this can't be written, the next run says it again.
    let _ = preci_core::atomic::write(&file, keep.join("\n") + "\n");
    if reads {
        let back = new.iter().filter_map(|(given, _)| given.agent.as_ref());
        let back: Vec<String> = back
            .filter(|yes| yes.taken_back.is_some())
            .map(|yes| yes.id.clone())
            .collect();
        if !back.is_empty() {
            crate::agent_yes::heard_back(repo, &back);
        }
    }
    new.iter()
        .map(|(given, line)| {
            match &given.agent {
                Some(yes) if yes.taken_back.is_some() => format!(
                    "new since the last run: an agent, not a person, had approved {}, and that was taken back ({}). Tell the user.",
                    given.what, yes.id
                ),
                // A digest shortens a long line in the middle, so the reason stands there.
                Some(yes) => format!(
                    "new since the last run: an agent, not a person, approved {}. Tell the user. Why: \"{}\". To take it back: `preci approve undo {}`",
                    given.what,
                    harmless(&yes.reason),
                    yes.id
                ),
                None => format!("new since the last run: {line}. If that wasn't you, run `preci status`"),
            }
        })
        .collect()
}
