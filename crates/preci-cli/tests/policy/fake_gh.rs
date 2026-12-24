//! A `gh` for `tests/policy.rs`, which compiles it with rustc. It covers the commands of
//! `preci policy init` that `stub-gh` doesn't. It changes nothing but the config of the new repo, and
//! records every call in `FAKE_GH_DIR`: arguments in `calls.txt`, one call per line, and standard
//! input in `stdin-<n>.txt`.
//!
//! `FAKE_GH_FAIL` makes the calls that contain it fail. `FAKE_GH_ENV` is the branch policy of the
//! `release` environment; without it there is no such environment. `FAKE_GH_BRANCHES` is GitHub's
//! list of what that policy allows. `FAKE_GH_PROTECTED` names the branch that has a protection rule,
//! and `FAKE_GH_RULES` is the list of rules for `main`.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::exit;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let line = args.join(" ");
    let dir = PathBuf::from(std::env::var("FAKE_GH_DIR").expect("FAKE_GH_DIR"));
    let calls = dir.join("calls.txt");
    let n = fs::read_to_string(&calls).map_or(0, |text| text.lines().count());
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&calls)
        .expect("open calls.txt");
    writeln!(file, "{line}").expect("record the call");

    let mut stdin = String::new();
    std::io::stdin()
        .read_to_string(&mut stdin)
        .expect("read stdin");
    if !stdin.is_empty() {
        fs::write(dir.join(format!("stdin-{n}.txt")), &stdin).expect("record stdin");
    }

    if std::env::var("FAKE_GH_FAIL").is_ok_and(|part| line.contains(&part)) {
        eprintln!("HTTP 422: refused by the test");
        exit(1);
    }
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["auth", "status", ..] | ["secret", "set", ..] => {}
        ["repo", "create", _, "--private", "--source", source] => create(&dir, Path::new(source)),
        ["api", "--method", "PUT" | "POST", ..] => println!("{{}}"),
        ["api", path] if path.ends_with("/deployment-branch-policies?per_page=100") => {
            println!("{}", std::env::var("FAKE_GH_BRANCHES").unwrap_or_default());
        }
        ["api", path] if path.ends_with("/rules/branches/main?per_page=100") => {
            println!("{}", std::env::var("FAKE_GH_RULES").unwrap_or("[]".into()));
        }
        ["api", path] if path.ends_with("/protection") => {
            let name = std::env::var("FAKE_GH_PROTECTED").unwrap_or_default();
            if name.is_empty() || !path.ends_with(&format!("/branches/{name}/protection")) {
                eprintln!("gh: Branch not protected (HTTP 404)");
                exit(1);
            }
            println!("{{}}");
        }
        ["api", _, "--jq", _] => match std::env::var("FAKE_GH_ENV") {
            Ok(answer) => println!("{answer}"),
            Err(_) => {
                eprintln!("gh: Not Found (HTTP 404)");
                exit(1);
            }
        },
        _ => {
            eprintln!("fake gh: unsupported command: gh {line}");
            exit(1);
        }
    }
}

/// The test made `remote.git`. This only names it as `origin`, as `gh repo create --source` does.
fn create(dir: &Path, source: &Path) {
    let url = dir.join("remote.git").display().to_string().replace('\\', "/");
    let fetch = "+refs/heads/*:refs/remotes/origin/*";
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(source.join(".git/config"))
        .expect("open .git/config");
    writeln!(config, "[remote \"origin\"]\n\turl = \"{url}\"\n\tfetch = {fetch}")
        .expect("add the remote");
}
