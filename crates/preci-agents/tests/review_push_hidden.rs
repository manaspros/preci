//! Second look at the agent hook: pushes in commands an agent really writes, in both shells. A missed
//! one goes out unchecked.

use preci_agents::claude::{Shell, find_trigger};

fn missed<'a>(shell: Shell, commands: &[&'a str]) -> Vec<&'a str> {
    let hidden = |c: &&&str| find_trigger(c, shell).is_none();
    commands.iter().filter(hidden).copied().collect()
}

#[test]
fn control_pushes_in_ordinary_places_are_seen() {
    let posix = [
        "if true; then git push; fi",
        "for b in a b; do git push origin $b; done",
        "! git push",
        "timeout 60 git push",
        "nohup git push &",
        "command git push",
        "\"git\" push",
        "g'it' push",
        "echo a#b; git push",
        "echo $# && git push",
        "/usr/bin/git push",
        "'C:/Program Files/Git/cmd/git.exe' push",
        "eval 'git push'",
        "cat <<A >x <<'B'\n'\nA\n\"\nB\ngit push",
        "git commit -F- <<'E' && git push\ndon't\nE",
        "echo ${x:-\"a b\"}; git push",
        "echo x | xargs -n 1 git push origin",
        "diff <(git show a) <(git show b)\ngit push",
        "sudo -u me git push",
        "cat <<\"E F\"\ndon't\nE F\ngit push",
        "git $'push'",
        "git pus\\\nh",
    ];
    assert_eq!(missed(Shell::Posix, &posix), Vec::<&str>::new());
}

#[test]
fn a_push_in_a_text_that_a_shell_reads_is_seen() {
    let posix = [
        "bash <<< 'git push'",
        "echo 'git push' | bash",
        "bash -c \"$(cat <<'EOF'\ngit push\nEOF\n)\"",
        "echo -e 'git pull\\ngit push' | tee log | bash -e",
        "printf 'git push\\n' |\n  sh",
        "eval \"$(cat <<EOF\ngit push\nEOF\n)\"",
        "echo $(git push)",
        "cat <<'EOF' > p.sh && bash p.sh\ngit push\nEOF",
        "xargs -I{} sh -c 'git push' < x",
        "find . -name x -exec git push \\;",
        "cmd /c git push",
        "cmd //c 'git push'",
        "bash <<'EOF' | tee log\ngit push\nEOF",
        "bash -s \\\n  <<'EOF'\ngit push\nEOF",
    ];
    assert_eq!(missed(Shell::Posix, &posix), Vec::<&str>::new());
}

/// Stated in docs/concepts.md: the git hook sees these, the agent hook doesn't.
#[test]
fn limits_pushes_that_only_the_git_hook_sees() {
    let posix = [
        "cat > p.sh <<'EOF'\ngit push\nEOF\nbash p.sh",
        "trap 'git push' EXIT",
        "git -c alias.p=push p",
        "GIT=git; $GIT push",
        "git send-pack origin feat",
        "git subtree push --prefix a origin b",
    ];
    assert_eq!(missed(Shell::Posix, &posix), posix);
}

#[test]
fn a_push_through_a_name_for_git_is_seen() {
    let posix = [
        "$(which git) push",
        "\"$(command -v git)\" push",
        "`which git` push",
        "\\git push",
    ];
    assert_eq!(missed(Shell::Posix, &posix), Vec::<&str>::new());
}

#[test]
fn pushes_in_powershell_are_seen() {
    let power = [
        "& git push",
        "& 'C:\\Program Files\\Git\\cmd\\git.exe' push",
        "if ($?) { git push }",
        "echo 'it''s'; git push",
        "echo \"a `\" b\"; git push",
        "$x = git push 2>&1",
        "$out = (git push)",
        "Invoke-Expression 'git push'",
        "iex 'git push'",
        "Start-Process git -ArgumentList push",
        "cmd /c git push",
        "cmd /c \"git push\"",
        "'git push' | iex",
        "echo 'git push' | Invoke-Expression",
        "\"git push\" | powershell -NoProfile",
        "echo \u{201c}it's\u{201d}\ngit push",
        "Start-Job { git push }",
        "try { git push } catch { 'don''t' }",
        "powershell -Command \"git push\"",
        "pwsh -c 'git push'",
    ];
    assert_eq!(missed(Shell::PowerShell, &power), Vec::<&str>::new());
}

/// The checks of this folder say nothing about the one that is pushed.
#[test]
fn the_folder_is_right_or_not_known() {
    let mut wrong = Vec::new();
    for (command, dir) in [
        ("mkdir -p a && cd a && git push", Some("a")),
        ("cd a || cd b; git push", None),
        ("if x; then cd a; fi; git push", None),
        ("cd a & git push", None),
        ("cd a | cat; git push", None),
        ("CDPATH=.. cd a && git push", None),
        ("export GIT_DIR=../x/.git; git push", None),
        ("cd ../{a,b} && git push", None),
        ("for d in a b; do cd $d; git push; done", None),
        ("for d in a b; do (cd $d && git push); done", None),
        ("git worktree add ../w && cd ../w && git push", Some("../w")),
        ("cd a; { cd ..; }; git push", Some("a/..")),
        ("sh -c 'cd a'; git push", Some("")),
        ("cd a && npm run dev & sleep 2; git push", None),
        ("GIT_DIR=../x/.git git -C /b push", None),
        ("export GIT_DIR=../x/.git; cd /b; git push", None),
        ("if x; then cd a; else cd a; fi; git push", None),
        // Known all the same.
        ("if [ -d a ]; then cd a && git push; fi", Some("a")),
        ("if x; then cd a; else git push; fi", Some("")),
        ("if x; then make; fi; cd a && git push", Some("a")),
        ("cd a && make 2>&1 | tail -5; git push", Some("a")),
        ("cd a; npm start & git push", Some("a")),
        ("cd a || exit 1; git push", Some("a")),
        ("cd \"$X\" || exit; cd /b; git push", Some("/b")),
        ("cd a && echo ${X} && git push", Some("a")),
        ("export A=b; cd a && git push", Some("a")),
        ("if x; then cd /b; fi; cd /c; git push", Some("/c")),
    ] {
        let Some(found) = find_trigger(command, Shell::Posix) else {
            wrong.push(format!("missed: {command}"));
            continue;
        };
        let right = match dir {
            // Not known: it has to say so.
            None => found.elsewhere || found.more,
            Some("") => found.dir.is_none() && !found.elsewhere,
            Some(dir) => found.dir.as_deref() == Some(dir) && !found.elsewhere,
        };
        if !right {
            wrong.push(format!("{command}: {:?} {}", found.dir, found.elsewhere));
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
}

#[test]
fn the_folder_in_powershell_is_right_or_not_known() {
    let mut wrong = Vec::new();
    for (command, dir) in [
        ("if (Test-Path a) { cd a }; git push", None),
        ("$env:GIT_DIR = '../x/.git'; git push", None),
        ("cd a | Out-Null; git push", Some("a")),
        ("cd a; if ($?) { git push }", Some("a")),
        ("if ($x) { cd a; git push }", Some("a")),
        ("cd a; & git push", Some("a")),
        ("$env:A = 'b'; cd a; git push", Some("a")),
    ] {
        let found = find_trigger(command, Shell::PowerShell).unwrap();
        if (
            found.dir.as_deref().filter(|_| dir.is_some()),
            found.elsewhere,
        ) != (dir, dir.is_none())
        {
            wrong.push(format!("{command}: {:?} {}", found.dir, found.elsewhere));
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
}

/// Text that only talks about a push must not start the checks.
#[test]
fn text_about_a_push_is_none() {
    let text = [
        "git commit -m 'run git push later'",
        "git commit -m \"$(cat <<'EOF'\nfix: don't git push\ngit push is bad\nEOF\n)\"",
        "cat > notes.md <<'EOF'\ngit push\nEOF",
        "grep -rn 'git push' docs",
        "gh pr comment 1 --body 'git push'",
        "python - <<'EOF'\nprint(\"git push\")\nEOF",
        "git stash push -m x",
        "echo 'git push' | grep push",
        "echo 'git push' | tee notes.md; bash build.sh",
        "echo 'git push' | bash build.sh",
        "bash -c \"$(cat build.sh)\" # git push",
        "gh pr comment 1 --body \"$(cat <<'EOF'\ngit push\nEOF\n)\"",
        "cat <<< 'git push'",
        "echo done # don't git push",
    ];
    let seen: Vec<&str> = text
        .into_iter()
        .filter(|c| find_trigger(c, Shell::Posix).is_some())
        .collect();
    assert_eq!(seen, Vec::<&str>::new());
}
