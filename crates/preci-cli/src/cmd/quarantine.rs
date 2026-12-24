//! `preci quarantine`: excuse one flaky test for a while, by a reviewed change of the org's policy.

use std::collections::BTreeMap;

use clap::{Args, Subcommand};
use preci_core::policy::{MAX_QUARANTINE_DAYS, PolicySet, Quarantined};
use time::OffsetDateTime;

use super::store::fail;
use super::{open_repo, policy};

const FILE: &str = "quarantine.yml";
const DAY: i64 = 24 * 60 * 60;

#[derive(Args, Debug)]
pub struct QuarantineArgs {
    #[command(subcommand)]
    pub command: QuarantineCommand,
}

#[derive(Subcommand, Debug)]
pub enum QuarantineCommand {
    /// Let one flaky test fail without failing its check, for a while.
    Add {
        /// The test, as the digest names it.
        test: String,
        /// The check that runs the test.
        #[arg(long)]
        check: String,
        /// The repo the test is in.
        #[arg(long, value_name = "OWNER/NAME")]
        repo: String,
        /// For how many days, at most 30.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=MAX_QUARANTINE_DAYS))]
        days: u32,
        /// Why, for the people who review it.
        #[arg(long)]
        reason: String,
    },
}

/// What happened, why, and what next.
type Outcome<T = ()> = Result<T, String>;

pub fn quarantine(args: QuarantineArgs) -> i32 {
    let QuarantineCommand::Add {
        test,
        check,
        repo,
        days,
        reason,
    } = args.command;
    let entry = Quarantined {
        repo,
        check,
        test,
        until: last_day(policy::now(), i64::from(days)),
        reason,
    };
    match add(&entry) {
        Ok(()) => 0,
        Err(message) => fail(message),
    }
}

fn last_day(now: i64, days: i64) -> String {
    let date = OffsetDateTime::from_unix_timestamp(now + days * DAY)
        .unwrap_or(OffsetDateTime::UNIX_EPOCH)
        .date();
    format!(
        "{:04}-{:02}-{:02}",
        date.year(),
        u8::from(date.month()),
        date.day()
    )
}

fn add(entry: &Quarantined) -> Outcome {
    let root = open_repo()
        .ok()
        .flatten()
        .map(|repo| repo.root)
        .filter(|root| root.join("org.yml").is_file());
    let Some(root) = root else {
        check_alone(entry)?;
        println!(
            "Nothing was changed, because this folder isn't your org's policy repo, and only that repo can excuse a test. In your clone of it, add these lines to {FILE}:\n\nquarantine:\n{}\nThen run `preci propose` there.",
            lines(entry, "  ")
        );
        return Ok(());
    };

    let mut files = policy::policy_files(&root).map_err(policy::list)?;
    let set = policy::compile_files(&files).map_err(|problems| {
        format!(
            "nothing was added, because the policy already has {}",
            policy::list(problems)
        )
    })?;
    let old = files.get(FILE).cloned().unwrap_or_default();
    let (text, entry) = extended(&old, &set.quarantine, entry, &files)?;
    let now = policy::now();
    if let Some(same) = set.quarantine.iter().find(|q| {
        (&q.repo, &q.check, &q.test) == (&entry.repo, &entry.check, &entry.test) && q.counts(now)
    }) {
        return Err(format!(
            "nothing was added, because {FILE} already excuses this test until {}. To move that day, edit `until` there, then run `preci propose`.",
            same.until
        ));
    }
    files.insert(FILE.to_string(), text.clone());
    policy::compile_files(&files).map_err(|problems| {
        format!(
            "nothing was added, because the entry gives {}",
            policy::list(problems)
        )
    })?;
    preci_core::atomic::write_users(&root.join(FILE), text).map_err(|e| {
        format!("{FILE} could not be written: {e}. Check its permissions, then run `git status`.")
    })?;
    println!(
        "Added to {FILE}: `{}` may fail in check `{}` of {} until the end of {} (UTC).\nIt counts once it is reviewed, merged and released. Next, run `preci propose`.",
        policy::one_line(&entry.test),
        policy::one_line(&entry.check),
        entry.repo,
        entry.until
    );
    Ok(())
}

/// The entry as YAML. JSON strings are YAML strings, whatever they hold.
fn lines(entry: &Quarantined, indent: &str) -> String {
    let Quarantined {
        repo,
        check,
        test,
        until,
        reason,
    } = entry;
    let quoted = |text: &str| serde_json::Value::from(text).to_string();
    format!(
        "{indent}- repo: {}\n{indent}  check: {}\n{indent}  test: {}\n{indent}  until: {until}\n{indent}  reason: {}\n",
        quoted(repo),
        quoted(check),
        quoted(test),
        quoted(reason)
    )
}

/// What can be checked without the policy.
fn check_alone(entry: &Quarantined) -> Outcome {
    let files = BTreeMap::from([
        ("org.yml".to_string(), "name: org\n".to_string()),
        (
            FILE.to_string(),
            format!("quarantine:\n{}", lines(entry, "  ")),
        ),
    ]);
    PolicySet::from_files(&files)
        .map(drop)
        .map_err(|e| format!("the entry can't be used: {}", policy::list(e.problems)))
}

/// `old` with the entry at its end, and the entry as the policy reads it. The rest of the file,
/// comments included, stays as it is. The result is read again, so a file in another style is
/// never damaged.
fn extended(
    old: &str,
    before: &[Quarantined],
    entry: &Quarantined,
    files: &BTreeMap<String, String>,
) -> Outcome<(String, Quarantined)> {
    check_alone(entry)?;
    let mut text = old.replace("\r\n", "\n");
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    let mut has_key = false;
    let kept: Vec<&str> = text
        .lines()
        .map(|line| {
            let key = line.strip_prefix("quarantine:").map(str::trim);
            has_key |= key.is_some();
            // An empty list in brackets can't be added to.
            if key == Some("[]") {
                "quarantine:"
            } else {
                line
            }
        })
        .collect();
    let mut text = kept
        .iter()
        .map(|line| format!("{line}\n"))
        .collect::<String>();
    if !has_key {
        text.push_str("quarantine:\n");
    }
    let indent = kept
        .iter()
        .rev()
        .find(|line| line.trim_start().starts_with("- "))
        .map_or("  ", |line| &line[..line.len() - line.trim_start().len()]);
    text.push_str(&lines(entry, indent));
    if old.contains("\r\n") {
        text = text.replace('\n', "\r\n");
    }

    let mut files = files.clone();
    files.insert(FILE.to_string(), text.clone());
    let read = PolicySet::from_files(&files).map(|set| set.quarantine);
    match read.as_deref() {
        Ok([rest @ .., added]) if rest == before => Ok((text, added.clone())),
        _ => Err(format!(
            "nothing was added, because {FILE} is written in a way that preci can't extend. Add these lines by hand:\n\n{}\nThen run `preci policy check`.",
            lines(entry, "  ")
        )),
    }
}
