//! `gh`, as far as preci uses it: `gh auth status` and `gh pr create`, against the stub at
//! `PRECI_STUB_GITHUB`. Anything else fails and names itself.

use std::io::Read;
use std::path::Path;
use std::process::{Command, ExitCode};

use serde_json::{Value, json};

/// Must match `StubGithub::user_token`.
const TOKEN: &str = "stub-user-token";
const LOGGED_OUT: &str = "You are not logged into any GitHub hosts. To log in, run: gh auth login";

/// `gh api` answered from the files in `STUB_GH_DIR`. The file name is the API path with every
/// other character as `_`. `<name>.<n>` answers only the n-th call, `<name>.err` is printed as
/// the error. Calls are listed in `calls.log`, and a file `logged-out` refuses them all.
///
/// `gh variable set` writes `<name>.var`, unless there is a `variable_set.err`. With a file `slow`,
/// a change takes that many milliseconds, and so does a question for `git/ref`. With a file `late`,
/// `gh variable set` writes and then doesn't come back for that long.
///
/// A branch has no open pull request, unless there is a file that says so.
///
/// `gh workflow enable` and `disable` change the state of the workflow in the canned list, unless
/// there is a file `workflow_<verb>_<id>.err`.
fn canned(dir: &Path, words: &[&str]) -> Result<String, String> {
    if let ["workflow", verb @ ("enable" | "disable"), id, "-R", repo] = words {
        return switch(dir, verb, id, repo);
    }
    if let ["variable", verb @ ("set" | "delete"), name, rest @ ..] = words {
        return variable(dir, verb, name, rest);
    }
    let path = match words {
        ["api", "--hostname", _, path] | ["api", path] => path,
        _ => {
            return Err(format!(
                "stub-gh: unsupported command: gh {}",
                words.join(" ")
            ));
        }
    };
    let name: String = path
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if path.contains("/git/ref/") {
        be_slow(dir, "slow");
    }
    let log = dir.join("calls.log");
    let mut calls = std::fs::read_to_string(&log).unwrap_or_default();
    let nth = calls.lines().filter(|l| l == path).count() + 1;
    calls.push_str(path);
    calls.push('\n');
    std::fs::write(&log, calls).map_err(|e| e.to_string())?;
    if dir.join("logged-out").exists() {
        return Err(LOGGED_OUT.into());
    }
    if let Ok(why) = std::fs::read_to_string(dir.join(format!("{name}.err"))) {
        return Err(why);
    }
    // What was set before, unless a test says something else.
    let set = || {
        let (_, variable) = path.split_once("/actions/variables/")?;
        let value = std::fs::read_to_string(dir.join(format!("{variable}.var"))).ok()?;
        Some(json!({"name": variable, "value": value}).to_string())
    };
    let no_pulls = || {
        path.contains("/pulls?state=open&head=")
            .then(|| "[]".to_string())
    };
    std::fs::read_to_string(dir.join(format!("{name}.{nth}")))
        .or_else(|_| std::fs::read_to_string(dir.join(&name)))
        .or_else(|e| set().or_else(no_pulls).ok_or(e))
        .map_err(|_| format!("gh: Not Found (HTTP 404) {path}"))
}

fn be_slow(dir: &Path, how: &str) {
    let ms = std::fs::read_to_string(dir.join(how)).ok();
    if let Some(ms) = ms.and_then(|ms| ms.trim().parse().ok()) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

fn variable(dir: &Path, verb: &str, name: &str, rest: &[&str]) -> Result<String, String> {
    use std::io::Write;
    let failed = |e: std::io::Error| e.to_string();
    let read = |file: &str| std::fs::read_to_string(dir.join(file));
    be_slow(dir, "slow");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("calls.log"));
    let (body, repo) = match rest {
        ["--body", body, "-R", repo] if verb == "set" => (*body, *repo),
        ["-R", repo] if verb == "delete" => ("", *repo),
        _ => return Err(format!("stub-gh: unsupported: gh variable {verb} {rest:?}")),
    };
    writeln!(log.map_err(failed)?, "variable {verb} {name} -R {repo}").map_err(failed)?;
    if dir.join("logged-out").exists() {
        return Err(LOGGED_OUT.into());
    }
    if let Ok(why) = read(&format!("variable_{verb}.err")) {
        return Err(why);
    }
    let file = dir.join(format!("{name}.var"));
    match verb {
        "set" => {
            std::fs::write(file, body).map_err(failed)?;
            be_slow(dir, "late");
        }
        _ => std::fs::remove_file(file).map_err(|_| "HTTP 404: Not Found".to_string())?,
    }
    Ok(String::new())
}

fn switch(dir: &Path, verb: &str, id: &str, repo: &str) -> Result<String, String> {
    use std::io::Write;
    let failed = |e: std::io::Error| e.to_string();
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("calls.log"));
    writeln!(log.map_err(failed)?, "workflow {verb} {id} -R {repo}").map_err(failed)?;
    if let Ok(why) = std::fs::read_to_string(dir.join(format!("workflow_{verb}_{id}.err"))) {
        return Err(why);
    }
    let slug = repo.replace('/', "_");
    let list = dir.join(format!(
        "repos_{slug}_actions_workflows_per_page_100_page_1"
    ));
    let text = std::fs::read(&list).map_err(failed)?;
    let mut all: Value = serde_json::from_slice(&text).map_err(|e| e.to_string())?;
    for one in all["workflows"].as_array_mut().into_iter().flatten() {
        if one["id"].as_u64() == id.parse().ok() {
            one["state"] = match verb {
                "enable" => "active".into(),
                _ => "disabled_manually".into(),
            };
        }
    }
    std::fs::write(&list, all.to_string()).map_err(failed)?;
    Ok(String::new())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(file) = std::env::var_os("PRECI_STUB_GH_ANSWERS") {
        return from_file(file.as_ref(), &args);
    }
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Some(dir) = std::env::var_os("STUB_GH_DIR") {
        return finish(canned(Path::new(&dir), &words));
    }
    let done = match words.as_slice() {
        ["auth", "status", ..] => auth_status(),
        ["pr", "create", rest @ ..] => pr_create(rest),
        _ => Err(format!(
            "stub-gh: unsupported command: gh {}",
            args.join(" ")
        )),
    };
    finish(done)
}

fn finish(done: Result<String, String>) -> ExitCode {
    match done {
        Ok(out) => {
            println!("{out}");
            ExitCode::SUCCESS
        }
        Err(why) => {
            eprintln!("{why}");
            ExitCode::FAILURE
        }
    }
}

/// Answer from a JSON file that maps the beginning of a command to its output, the longest one
/// first, and add the command to `<file>.calls`. For answers that `StubGithub` doesn't have.
fn from_file(file: &std::path::Path, args: &[String]) -> ExitCode {
    use std::io::Write;
    let said = args.join(" ");
    let mut calls = file.as_os_str().to_owned();
    calls.push(".calls");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(calls);
    let line = Value::from(args.to_vec()).to_string();
    if log.and_then(|mut log| writeln!(log, "{line}")).is_err() {
        return ExitCode::FAILURE;
    }
    let answers: Value = std::fs::read(file)
        .ok()
        .and_then(|text| serde_json::from_slice(&text).ok())
        .unwrap_or_default();
    let found = answers.as_object().into_iter().flatten();
    let found = found.filter(|(start, _)| said.starts_with(start.as_str()));
    match found.max_by_key(|(start, _)| start.len()) {
        Some((_, answer)) => {
            println!(
                "{}",
                answer
                    .as_str()
                    .map_or_else(|| answer.to_string(), str::to_string)
            );
            ExitCode::SUCCESS
        }
        None => {
            eprintln!("stub-gh: no answer for: gh {said}");
            ExitCode::FAILURE
        }
    }
}

/// One API call as the signed-in person.
fn api(path: &str, body: Option<Value>) -> Result<Value, String> {
    let base = std::env::var("PRECI_STUB_GITHUB").map_err(|_| LOGGED_OUT.to_string())?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .proxy(None)
        .build()
        .into();
    let url = format!("{base}{path}");
    let auth = format!("Bearer {TOKEN}");
    let sent = match body {
        Some(body) => agent
            .post(&url)
            .header("user-agent", "stub-gh")
            .header("authorization", &auth)
            .send_json(body),
        None => agent
            .get(&url)
            .header("user-agent", "stub-gh")
            .header("authorization", &auth)
            .call(),
    };
    let mut response = sent.map_err(|e| format!("error connecting to GitHub: {e}"))?;
    let status = response.status().as_u16();
    let text = response
        .body_mut()
        .read_to_string()
        .map_err(|e| e.to_string())?;
    let value: Value = serde_json::from_str(&text).unwrap_or_default();
    match status {
        200..=299 => Ok(value),
        401 => Err(LOGGED_OUT.into()),
        _ => Err(format!(
            "HTTP {status}: {} ({url})",
            value["message"].as_str().unwrap_or(&text)
        )),
    }
}

fn auth_status() -> Result<String, String> {
    let user = api("/user", None)?;
    Ok(format!(
        "Logged in to github.com account {}",
        user["login"].as_str().unwrap_or_default()
    ))
}

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn pr_create(args: &[&str]) -> Result<String, String> {
    let (mut title, mut body, mut base, mut head, mut repo) = (None, None, None, None, None);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => (*arg, None),
        };
        let slot = match flag {
            "--title" | "-t" => &mut title,
            "--body" | "-b" | "--body-file" | "-F" => &mut body,
            "--base" | "-B" => &mut base,
            "--head" | "-H" => &mut head,
            "--repo" | "-R" => &mut repo,
            other => return Err(format!("stub-gh: unsupported flag: gh pr create {other}")),
        };
        let mut value = inline
            .or_else(|| args.next().map(|v| v.to_string()))
            .ok_or_else(|| format!("flag needs an argument: {flag}"))?;
        if matches!(flag, "--body-file" | "-F") {
            value = if value == "-" {
                let mut text = String::new();
                std::io::stdin()
                    .read_to_string(&mut text)
                    .map_err(|e| e.to_string())?;
                text
            } else {
                std::fs::read_to_string(&value).map_err(|e| format!("{value}: {e}"))?
            };
        }
        *slot = Some(value);
    }
    let title = title.ok_or("must provide `--title` when not running interactively")?;
    let found = match &repo {
        Some(slug) => api(&format!("/repos/{slug}"), None)?,
        None => {
            let remote = git(&["remote", "get-url", "origin"]).ok_or("no git remote found")?;
            let remote: String = remote.bytes().map(|b| format!("%{b:02X}")).collect();
            api(&format!("/_stub/repo?remote={remote}"), None)?
        }
    };
    let slug = found["full_name"].as_str().ok_or("unknown repository")?;
    let base = base.unwrap_or_else(|| {
        found["default_branch"]
            .as_str()
            .unwrap_or("main")
            .to_string()
    });
    let head = head
        .or_else(|| git(&["symbolic-ref", "--short", "HEAD"]))
        .ok_or("could not determine the current branch")?;
    let pr = api(
        &format!("/repos/{slug}/pulls"),
        Some(json!({"title": title, "body": body.unwrap_or_default(),
                    "base": base, "head": head})),
    )?;
    Ok(pr["html_url"].as_str().unwrap_or_default().to_string())
}
