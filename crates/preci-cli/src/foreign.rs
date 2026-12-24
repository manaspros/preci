//! git on repos that hold other people's commits: a build host's mirrors and the shared checks.
//! It gets no way to run anything of theirs.

use std::path::Path;
use std::process::Command;

use preci_core::proc::command;

/// Settings for every git command on such a repo, whatever the user's own config says.
const SETTINGS: &[&str] = &[
    "core.hooksPath=/dev/null",
    "core.fsmonitor=false",
    "core.protectHFS=true",
    "core.protectNTFS=true",
    "submodule.recurse=false",
    "fetch.recurseSubmodules=false",
    "fetch.writeCommitGraph=false",
    "gc.auto=0",
    "maintenance.auto=false",
    // A remote must not send git to another kind of address.
    "protocol.allow=never",
    "protocol.https.allow=always",
    "protocol.http.allow=always",
    "protocol.ssh.allow=always",
    "protocol.file.allow=always",
    "protocol.ext.allow=never",
    "http.followRedirects=initial",
];

pub(crate) fn with_settings(mut cmd: Command) -> Command {
    // Such a ref shows other content under the id of a commit.
    cmd.arg("--no-replace-objects");
    for setting in SETTINGS {
        cmd.args(["-c", setting]);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0").env("LC_ALL", "C");
    // It would outrank the list above.
    cmd.env_remove("GIT_ALLOW_PROTOCOL");
    cmd
}

/// git on the bare repo `dir`.
pub(crate) fn git(dir: &Path) -> Command {
    let mut cmd = with_settings(command("git"));
    cmd.arg("--git-dir").arg(dir);
    cmd
}

/// `text` without the part of an address that can hold a password.
pub(crate) fn hidden(text: &str) -> String {
    match (text.split_once("://"), text.rsplit_once('@')) {
        (Some((scheme, _)), Some((_, rest))) => format!("{scheme}://***@{rest}"),
        _ => text.to_string(),
    }
}

/// What git said, on one line. git can repeat an address, and one from a config file can hold a
/// password.
pub(crate) fn hidden_in(text: &str) -> String {
    let words: Vec<String> = text.split_whitespace().map(hidden).collect();
    let text: String = words
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    text.chars().take(400).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_in_what_git_says_are_hidden() {
        let said = hidden_in("fatal: could not read https://me:hunter2@x.test/y.git now");
        assert_eq!(said, "fatal: could not read https://***@x.test/y.git now");
    }
}
