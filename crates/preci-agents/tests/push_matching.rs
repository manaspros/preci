//! Pushes in long commands: a missed one goes out unchecked without a word.

use preci_agents::claude::hook::{EITHER_SHELL, match_pre_tool_use};
use preci_agents::claude::{Sends, Shell, TriggerMatch, find_in_either, find_trigger};

fn missed(command: &str) -> bool {
    let payload = serde_json::json!({
        "tool_name": "Bash",
        "tool_input": {"command": command},
        "cwd": "/work/app",
    });
    match_pre_tool_use(&payload.to_string()).is_none()
}

#[test]
fn an_apostrophe_in_a_comment_hides_no_push() {
    assert!(!missed("# Let's push it\ngit push origin main"));
}

#[test]
fn an_apostrophe_in_a_here_document_hides_no_push() {
    assert!(!missed(
        "git commit -F - <<'EOF'\nfix: don't crash on empty input\nEOF\ngit push"
    ));
}

#[test]
fn an_apostrophe_in_the_usual_commit_command_hides_no_push() {
    assert!(!missed(
        "git commit -m \"$(cat <<'EOF'\nfix: don't crash on empty input\nEOF\n)\" && git push"
    ));
}

#[test]
fn a_line_that_goes_on_hides_no_push() {
    assert!(!missed("git -C app \\\n  push origin main"));
}

#[test]
fn a_push_after_cd_is_one_of_that_folder() {
    let payload = serde_json::json!({
        "tool_name": "Bash",
        "tool_input": {"command": "cd ../other && git push"},
        "cwd": "/work/app",
    });
    let found = match_pre_tool_use(&payload.to_string()).unwrap();
    let cwd = found.cwd.unwrap();
    assert!(cwd.ends_with("other"), "checked in {}", cwd.display());
}

fn posix(command: &str) -> TriggerMatch {
    find_trigger(command, Shell::Posix).unwrap_or_else(|| panic!("missed: {command}"))
}

#[test]
fn a_push_behind_odd_text_is_seen() {
    for command in [
        "cat <<-EOF\n\tdon't\n\tEOF\ngit push",
        "cat <<A <<B\ndon't\nA\nwon't\nB\ngit push",
        "bash <<'EOF'\ngit push\nEOF",
        "cat <<EOF | sh\ngit push\nEOF",
        "cat <<EOF\n$(git push)\nEOF",
        "echo $'don\\'t' && git push",
        "echo \"$(echo \"it's :)\")\" && git push",
        "echo $((1 << 2))\ngit push",
        "ls # don't\r\ngit push",
        "git commit -m \"$(cat <<'EOF'\nfix: a :) and \"b\nEOF\n)\"\ngit push",
        // Cut off or misread: in doubt it is one.
        "echo \"don't\ngit push",
        "cat <<EOF\ndon't\ngit push",
        "echo 'open && git push origin main",
    ] {
        posix(command);
    }
    for command in [
        "# don't\ngit push",
        "<# don't #> git push",
        "git commit -m @'\ndon't\n'@\ngit push",
        "git `\n push",
    ] {
        assert!(
            find_trigger(command, Shell::PowerShell).is_some(),
            "{command}"
        );
    }
}

#[test]
fn a_push_that_is_only_text_is_none() {
    for command in [
        "# git push",
        "ls # git push",
        "cat <<'EOF'\ngit push\nEOF",
        "git commit -F - <<EOF\ndon't\ngit push\nEOF",
        "echo 'git push'",
    ] {
        assert!(find_trigger(command, Shell::Posix).is_none(), "{command}");
    }
}

#[test]
fn the_folder_of_a_push_is_followed() {
    for (command, dir) in [
        ("cd ../other && git push", Some("../other")),
        ("cd a; cd b; git push", Some("a/b")),
        ("cd a && git -C b push", Some("a/b")),
        ("git -C a -C b push", Some("a/b")),
        ("cd a && cd /b && git push", Some("/b")),
        ("cd \"$X\" && cd /b && git push", Some("/b")),
        ("(cd a && make); git push", None),
        ("(cd a && git push)", Some("a")),
        ("pushd a && make && popd && git push", None),
        ("pushd a >/dev/null; git push", Some("a")),
        ("cd a 2>/dev/null || exit 1; git push", Some("a")),
        ("cd -- a && git push", Some("a")),
        ("bash -c 'cd a && git push'", Some("a")),
        ("cd a && bash -c 'git push'", Some("a")),
        ("cd ~/a && git push", Some("~/a")),
        (
            "cd \"$(git rev-parse --show-toplevel)\" && git push",
            Some("."),
        ),
        ("cd a && gh pr create", Some("a")),
    ] {
        let found = posix(command);
        assert_eq!(
            (found.dir.as_deref(), found.elsewhere),
            (dir, false),
            "{command}"
        );
    }
    for command in [
        "Set-Location a; git push",
        "sl -Path a; git push",
        "cd a; git push",
        "Push-Location a\ngit push",
    ] {
        let found = find_trigger(command, Shell::PowerShell).unwrap();
        assert_eq!(
            (found.dir.as_deref(), found.elsewhere),
            (Some("a"), false),
            "{command}"
        );
    }
}

#[test]
fn a_folder_that_cannot_be_known_is_said() {
    for command in [
        "cd \"$DIR\" && git push",
        "cd $(mktemp -d) && git push",
        "cd \"$(cat dir)/a\" && git push",
        "cd - && git push",
        "git -C \"$DIR\" push",
        "git --git-dir=../x/.git push",
        "GIT_DIR=../x/.git git push",
        "env -C ../x git push",
        "popd; git push",
    ] {
        assert!(posix(command).elsewhere, "{command}");
    }
}

#[test]
fn what_comes_before_a_push_can_change_the_commit() {
    for (command, settled) in [
        ("git push", true),
        ("rtk git push", true),
        ("cd a && git status && git push", true),
        ("git fetch origin; git push 2>&1 | tail -5", true),
        ("git commit --amend --no-edit && git push", false),
        ("npm test && git push", false),
        ("bash -c 'git rebase x && git push'", false),
    ] {
        assert_eq!(posix(command).settled, settled, "{command}");
    }
}

#[test]
fn a_second_push_from_another_folder_is_said() {
    assert!(posix("git push && cd ../b && git push").more);
    assert!(posix("git -C a push; git -C b push").more);
    assert!(!posix("git push origin a && git push origin b").more);
}

/// The way a commit message with several lines is written for PowerShell.
#[test]
fn an_apostrophe_in_a_powershell_here_string_hides_no_push() {
    let payload = serde_json::json!({
        "tool_name": "PowerShell",
        "tool_input": {"command": "git commit -m @'\nfix: don't crash on empty input\n'@\ngit push"},
        "cwd": "/work/app",
    });
    assert!(match_pre_tool_use(&payload.to_string()).is_some());
}

#[test]
fn what_a_push_sends() {
    for (command, sends) in [
        ("git push", Sends::Named),
        ("git push origin feat # not --delete", Sends::Named),
        ("git push -o '--delete' origin feat", Sends::Named),
        ("echo push --delete; git push origin feat", Sends::Named),
        ("git add --all && git push origin feat", Sends::Named),
        ("git push --tags origin feat", Sends::Named),
        ("git push origin :old feat", Sends::Named),
        ("git push --all origin", Sends::Every),
        ("git push --mirror", Sends::Every),
        ("git push origin :", Sends::Every),
        ("git push origin 'refs/heads/*'", Sends::Every),
        ("git push origin +refs/heads/*:refs/heads/*", Sends::Every),
        ("git push --delete origin old; git push", Sends::Named),
        ("git push origin a && git push origin b", Sends::Named),
        ("git push origin a && git push --all origin", Sends::Every),
        ("git push --repo --all feat", Sends::Named),
        ("git push || git push", Sends::Named),
        ("git push origin --delete old", Sends::Nothing),
        ("git push origin :old", Sends::Nothing),
        ("git push --tags", Sends::Nothing),
        ("git push -n origin feat", Sends::Nothing),
    ] {
        assert_eq!(posix(command).sends, sends, "{command}");
    }
}

#[test]
fn the_refs_of_all_pushes_are_known() {
    for (command, sources) in [
        ("git push origin a && git push origin b", &["a", "b"][..]),
        ("git push origin a; git push", &["a", "HEAD"]),
        ("git push || git push", &[]),
        ("git push --delete origin old; git push origin a", &["a"]),
        ("git push origin a; git push origin :old", &["a"]),
        ("git push origin a && cd b && git push origin c", &["a"]),
    ] {
        assert_eq!(posix(command).sources, sources, "{command}");
    }
}

/// In PowerShell a backslash is only a backslash.
#[test]
fn a_backslash_hides_no_push_in_powershell() {
    for (command, dir) in [
        ("git -C C:\\repo\\ push", Some("C:\\repo\\")),
        ("git -C \"C:\\my repo\\\" push", Some("C:\\my repo\\")),
        ("git -C 'C:\\my repo\\' push", Some("C:\\my repo\\")),
        ("cd C:\\x\\; git push", Some("C:\\x\\")),
        ("cd C:\\x\\\ngit push", Some("C:\\x\\")),
        ("cd C:\\x\\\r\ngit push", Some("C:\\x\\")),
        ("cd \"C:\\x\\\"\ngit push", Some("C:\\x\\")),
        ("git push origin main\\", None),
        ("echo C:\\$(git push)", None),
        ("echo @\"\nC:\\$(git push)\n\"@", None),
        ("git `\npush", None),
    ] {
        let found = find_trigger(command, Shell::PowerShell);
        let found = found.unwrap_or_else(|| panic!("missed: {command}"));
        assert_eq!(found.dir.as_deref(), dir, "{command}");
    }
}

/// Codex can start bash on Windows, and its hook doesn't say which shell it is.
#[test]
fn where_the_shell_is_not_known_one_of_the_readings_is_enough() {
    let pushes = |command: &str| {
        let input = serde_json::json!({"tool_name": EITHER_SHELL, "cwd": "/work/app",
                                       "tool_input": {"command": command}});
        match_pre_tool_use(&input.to_string()).is_some()
    };
    assert!(pushes("git \\\npush"));
    assert!(pushes("git `\npush"));
    assert!(pushes("git -C C:\\repo\\ push"));
    assert!(!pushes("git status"));
    assert!(!pushes("echo 'git push'"));
}

fn either(command: &str) -> Option<TriggerMatch> {
    find_in_either(command)
}

/// What is text in PowerShell must not become a push because bash would read it otherwise.
#[test]
fn a_text_for_powershell_is_no_push_in_bash() {
    for command in [
        "git commit -m @'\nRun checks, don't skip them.\n`git push` waits\n'@",
        "git commit -m @'\nIt's late, don't wait.\ngit push comes later\nThat's it, isn't it?\n'@",
        "git commit -m @'\r\nDon't\r\ngit push now\r\nit's early\r\n'@",
        "Write-Host \"C:\\dir\\\"; Write-Host \"run git push\"",
        "git commit -m \"C:\\dir\\\"; Write-Host \"x; git push\"",
        "git commit -m \"a `\"b`\" c; git push; d `\"e`\" f\"",
        "Write-Host 'say `git push`'",
        "git status",
    ] {
        assert_eq!(either(command), None, "{command}");
    }
}

#[test]
fn a_push_in_bash_is_seen_where_the_shell_is_not_known() {
    for command in [
        "git \\\npush",
        "git \\\r\n  push origin main",
        "git add -A && git commit -m \"it's done\" && git \\\n push",
        "FOO=1 git \\\npush",
        "gh pr \\\n create",
    ] {
        assert!(either(command).is_some(), "missed: {command}");
    }
}

#[test]
fn the_folder_is_the_one_of_the_shell_that_the_command_is_written_for() {
    for (command, dir) in [
        ("cd /c/my\\ repo && git push", Some("/c/my repo")),
        ("git -C /c/my\\ repo push", Some("/c/my repo")),
        (
            "cd a; if true; then cd b; cd ..; fi; cd /c/x; git push",
            Some("/c/x"),
        ),
        (
            "cd /c/x && git commit -m \"a \\\"b\" && git push",
            Some("/c/x"),
        ),
        ("cd C:\\x\\ ; git push", Some("C:\\x\\")),
        ("cd C:\\x\\ && git push", Some("C:\\x\\")),
        ("cd C:\\x\\\ngit status; git push", Some("C:\\x\\")),
        ("cd \"C:\\x\\\"; git push", Some("C:\\x\\")),
        ("Set-Location C:\\x; git push", Some("C:\\x")),
        ("Set-Location sub; git push", Some("sub")),
        ("cd sub && git push", Some("sub")),
        ("git push", None),
    ] {
        let found = either(command).unwrap_or_else(|| panic!("missed: {command}"));
        assert_eq!(
            (found.dir.as_deref(), found.elsewhere),
            (dir, false),
            "{command}"
        );
    }
    let long = either("git push origin \\\n  feat").unwrap();
    assert_eq!(long.sources, ["feat"]);
}

/// Bash comes back from the folder in the parentheses, PowerShell doesn't.
#[test]
fn a_folder_that_depends_on_the_shell_is_not_certain() {
    let found = either("(cd sub; git status); git push").unwrap();
    assert!(found.elsewhere);
    assert!(!found.alone && !found.settled);
}
