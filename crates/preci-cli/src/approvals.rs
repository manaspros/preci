//! Human approvals of guard flags.
//!
//! `preci approve` records, under `<state>/approvals/<input_hash>.json`, which guard flags a
//! person has accepted. The pipeline reads that file on the next run: flags that are approved and
//! whose inputs have not changed stop blocking and are shown as `⚠ approved by human`.
//!
//! The input hash covers the per-check input hashes and the content of every file that differs
//! from the base branch, so any further edit gives a different hash and the approval no longer
//! applies. Committing the same content does not change it.
//!
//! What this is and is not: the barrier is the question to a person (see `cmd/approve.rs`). The approval file itself is plain JSON and is not
//! tamper-proof: anyone who can write under `<git-common-dir>/preci/` can forge one, exactly as
//! they could edit the hook or the config. That matches design spec §7.3 ("isn't tamper-proof
//! against a determined local user, and doesn't need to be"); org setups rely on a server-side
//! approval instead.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::given::Via;
use anyhow::{Context, Result};
use preci_core::git::Repo;
use preci_core::hash::canonical_hash;
use preci_core::paths::PreciPaths;
use preci_core::report::{GuardFlag, GuardRule};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The hash a run's approvals are filed under. `checks` maps check name to its input hash.
///
/// # Errors
/// When git cannot list the changed files, or one of them can't be read. An approval is never tied to
/// a hash that silently left changes out.
pub fn run_input_hash(
    repo: &Repo,
    base: Option<&str>,
    checks: &BTreeMap<String, String>,
) -> Result<String> {
    let mut files = repo
        .changed_files("HEAD")
        .context("could not list the changed files. Run `git status` to see what is wrong")?;
    if let Some(base) = base {
        files.extend(repo.changed_files(base).with_context(|| {
            format!("could not list the files changed since {base}. Run `git status` to see what is wrong")
        })?);
    }
    files.sort();
    files.dedup();
    let pinned = repo
        .pinned_submodules()
        .context("could not list the submodules. Run `git status` to see what is wrong")?;
    let changes: Vec<(String, String)> = files
        .into_iter()
        .map(|path| {
            let is = repo
                .content_id(&path)
                .with_context(|| format!("could not read {path}"))?
                .unwrap_or_else(|| "absent".to_string());
            // What is checked out can be another commit than the one that is pushed.
            let digest = match pinned.get(&path) {
                Some(commit) => format!("{commit} {is}"),
                None => is,
            };
            Ok((path, digest))
        })
        .collect::<Result<_>>()?;
    Ok(canonical_hash(
        &serde_json::json!({ "checks": checks, "changes": changes }),
    ))
}

/// What `<state>/approvals/<hash>.json` holds.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Approval {
    pub input_hash: String,
    /// The run the person looked at when approving.
    pub run: String,
    pub approved_at: String,
    pub flags: Vec<GuardFlag>,
    /// How the person said yes. Older approvals don't have it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<Via>,
}

fn dir(paths: &PreciPaths) -> PathBuf {
    paths.state.join("approvals")
}

fn file(paths: &PreciPaths, input_hash: &str) -> PathBuf {
    dir(paths).join(format!("{input_hash}.json"))
}

/// The approval for `input_hash`, if there is a readable one.
pub fn load(paths: &PreciPaths, input_hash: &str) -> Option<Approval> {
    let bytes = std::fs::read(file(paths, input_hash)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Every approval in this repo that can be read.
pub(crate) fn all(paths: &PreciPaths) -> Vec<Approval> {
    let files = std::fs::read_dir(dir(paths))
        .into_iter()
        .flatten()
        .flatten();
    files
        .filter_map(|entry| serde_json::from_slice(&std::fs::read(entry.path()).ok()?).ok())
        .collect()
}

/// Changes with every approval in this repo.
pub(crate) fn state(paths: &PreciPaths) -> String {
    let mut all: Vec<_> = std::fs::read_dir(dir(paths))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| (entry.file_name(), std::fs::read(entry.path()).ok()))
        .collect();
    all.sort();
    let mut hash = Sha256::new();
    for (name, bytes) in all {
        hash.update(name.as_encoded_bytes());
        hash.update([0]);
        hash.update(Sha256::digest(bytes.unwrap_or_default()));
    }
    hex::encode(hash.finalize())
}

/// Record `flags` as approved for `input_hash`, keeping flags approved earlier for the same hash.
pub fn save(
    paths: &PreciPaths,
    input_hash: &str,
    run: &str,
    flags: &[GuardFlag],
    via: Via,
) -> Result<PathBuf> {
    let mut approval = load(paths, input_hash).unwrap_or_default();
    approval.input_hash = input_hash.to_string();
    approval.run = run.to_string();
    approval.approved_at = now();
    approval.via = Some(via);
    for f in flags {
        if !approval.flags.iter().any(|a| same_flag(a, f)) {
            approval.flags.push(f.clone());
        }
    }
    let target = file(paths, input_hash);
    preci_core::atomic::write(&target, serde_json::to_vec_pretty(&approval)?).with_context(
        || {
            format!(
                "could not write {}. Check that the folder is writable",
                target.display()
            )
        },
    )?;
    Ok(target)
}

/// Split `guard` into (still blocking, approved) using the approval for `input_hash`.
pub fn split(
    paths: &PreciPaths,
    input_hash: &str,
    guard: Vec<GuardFlag>,
) -> (Vec<GuardFlag>, Vec<GuardFlag>) {
    let Some(approval) = load(paths, input_hash) else {
        return (guard, Vec::new());
    };
    guard.into_iter().partition(|f| {
        f.rule == GuardRule::CouldNotLook || !approval.flags.iter().any(|a| same_flag(a, f))
    })
}

/// Flags match on rule, file and line; the message may carry numbers that are free to differ.
fn same_flag(a: &GuardFlag, b: &GuardFlag) -> bool {
    a.rule == b.rule && a.file == b.file && a.line == b.line
}

/// `skip-marker-added` for a rule, as `preci explain` spells it.
pub fn rule_name(rule: GuardRule) -> String {
    serde_json::to_value(rule)
        .ok()
        .and_then(|v| v.as_str().map(|s| s.replace('_', "-")))
        .unwrap_or_default()
}

/// The rule called `name` (kebab-case, as `preci explain` spells it).
pub fn parse_rule(name: &str) -> Option<GuardRule> {
    serde_json::from_value(serde_json::Value::String(name.replace('-', "_"))).ok()
}

pub(crate) fn now() -> String {
    use time::format_description::well_known::Rfc3339;
    time::OffsetDateTime::now_utc()
        .replace_nanosecond(0)
        .ok()
        .and_then(|t| t.format(&Rfc3339).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flag(rule: GuardRule, file: &str) -> GuardFlag {
        GuardFlag {
            rule,
            file: Some(file.into()),
            line: None,
            message: "m".into(),
        }
    }

    #[test]
    fn rule_names_round_trip() {
        for rule in [
            GuardRule::TestCountDrop,
            GuardRule::SkipMarkerAdded,
            GuardRule::TestFileDeleted,
            GuardRule::AssertionsReduced,
            GuardRule::ProtectedFileEdited,
            GuardRule::SuppressionAdded,
            GuardRule::CouldNotLook,
        ] {
            assert_eq!(parse_rule(&rule_name(rule)), Some(rule));
        }
        assert_eq!(parse_rule("nope"), None);
        assert_eq!(rule_name(GuardRule::SkipMarkerAdded), "skip-marker-added");
    }

    fn paths_in(dir: &std::path::Path) -> PreciPaths {
        PreciPaths {
            state: dir.to_path_buf(),
            runs: dir.join("runs"),
            index_db: dir.join("index.db"),
            cache: dir.join("cache"),
        }
    }

    /// A scanner that holds the file for a moment must not cost a person their approval.
    #[cfg(windows)]
    #[test]
    fn an_approval_survives_a_briefly_held_file() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let a = flag(GuardRule::SkipMarkerAdded, "a.test.ts");
        let target = save(
            &paths,
            "h1",
            "r_1",
            std::slice::from_ref(&a),
            Via::default(),
        )
        .unwrap();
        // FILE_SHARE_READ | FILE_SHARE_WRITE, deliberately without FILE_SHARE_DELETE.
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0x1 | 0x2)
            .open(&target)
            .unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            drop(holder);
        });
        let saved = save(&paths, "h1", "r_2", &[a], Via::default());
        release.join().unwrap();
        saved.unwrap();
        assert_eq!(load(&paths, "h1").unwrap().run, "r_2");
    }

    #[test]
    fn approvals_only_cover_their_hash_and_flags() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let a = flag(GuardRule::SkipMarkerAdded, "a.test.ts");
        let b = flag(GuardRule::ProtectedFileEdited, ".preci.yml");
        save(
            &paths,
            "h1",
            "r_1",
            std::slice::from_ref(&a),
            Via::default(),
        )
        .unwrap();

        let (blocking, approved) = split(&paths, "h1", vec![a.clone(), b.clone()]);
        assert_eq!(approved, vec![a.clone()]);
        assert_eq!(blocking, vec![b.clone()]);

        // A different hash approves nothing.
        let (blocking, approved) = split(&paths, "h2", vec![a.clone()]);
        assert_eq!(blocking, vec![a.clone()]);
        assert!(approved.is_empty());

        // A second approval for the same hash adds to the first.
        save(
            &paths,
            "h1",
            "r_2",
            std::slice::from_ref(&b),
            Via::default(),
        )
        .unwrap();
        let (blocking, approved) = split(&paths, "h1", vec![a, b]);
        assert!(blocking.is_empty());
        assert_eq!(approved.len(), 2);
    }

    fn git(dir: &std::path::Path, args: &[&str]) {
        let out = preci_testkit::sandboxed("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "protocol.file.allow=always"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// The approved flag can be about the submodule itself.
    #[test]
    fn an_approval_ends_when_a_submodule_goes_to_another_commit() {
        let fx = preci_testkit::fixture("empty");
        let library = tempfile::tempdir().unwrap();
        git(library.path(), &["init", "-q", "-b", "main"]);
        for message in ["one", "two"] {
            git(
                library.path(),
                &["commit", "-q", "--allow-empty", "-m", message],
            );
        }
        let base = fx.repo.head().unwrap();
        let url = library.path().to_string_lossy().replace('\\', "/");
        git(fx.dir.path(), &["submodule", "add", "-q", &url, "lib"]);
        git(fx.dir.path(), &["commit", "-q", "-m", "library"]);
        let hash = || run_input_hash(&fx.repo, Some(&base), &BTreeMap::new()).unwrap();
        let first = hash();
        assert_eq!(first, hash());
        git(
            &fx.dir.path().join("lib"),
            &["checkout", "-q", "--detach", "HEAD~1"],
        );
        let second = hash();
        assert_ne!(first, second);
        // Nor when only the commit that the repo pins is another one.
        git(fx.dir.path(), &["add", "lib"]);
        git(fx.dir.path(), &["commit", "-q", "-m", "older"]);
        git(fx.dir.path(), &["submodule", "deinit", "-f", "-q", "lib"]);
        let third = hash();
        git(fx.dir.path(), &["reset", "-q", "--hard", "HEAD~1"]);
        assert_ne!(third, hash());
    }

    /// A file that can't be read may hold anything, so it gives no approval.
    #[cfg(windows)]
    #[test]
    fn a_file_that_cannot_be_read_is_not_an_absent_one() {
        use std::os::windows::fs::OpenOptionsExt;
        let fx = preci_testkit::fixture("empty");
        fx.write("held.txt", "x\n");
        let file = fx.dir.path().join("held.txt");
        let _held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&file)
            .unwrap();
        let said = run_input_hash(&fx.repo, None, &BTreeMap::new()).unwrap_err();
        assert!(format!("{said:#}").contains("held.txt"), "{said:#}");
    }
}
