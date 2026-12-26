use std::collections::BTreeMap;
use std::process::Command;

use preci_core::config::{CheckDef, parse_config};
use preci_core::git::Changed;
use preci_core::paths::PreciPaths;
use preci_runner::cache::{Counted, PassCache, affected, input_hash};
use preci_testkit::fixture;

fn check(yaml_paths: &str) -> CheckDef {
    let yaml = format!("version: 1\nchecks:\n  t:\n    run: [echo, hi]\n{yaml_paths}");
    parse_config(&yaml)
        .unwrap()
        .checks
        .swap_remove("t")
        .unwrap()
}

fn no_env() -> BTreeMap<String, String> {
    BTreeMap::new()
}

#[test]
fn same_inputs_same_hash() {
    let fx = fixture("rust-cargo");
    let c = check("");
    let a = input_hash(&fx.repo, &c, &no_env()).unwrap();
    let b = input_hash(&fx.repo, &c, &no_env()).unwrap();
    assert_eq!(a, b);
    assert_eq!(a.len(), 64);
}

#[test]
fn dirty_file_changes_hash() {
    let fx = fixture("rust-cargo");
    let c = check("");
    let clean = input_hash(&fx.repo, &c, &no_env()).unwrap();
    fx.write("src/lib.rs", "// edited\n");
    let dirty = input_hash(&fx.repo, &c, &no_env()).unwrap();
    assert_ne!(clean, dirty);
    fx.write("src/lib.rs", "// edited again\n");
    let dirty2 = input_hash(&fx.repo, &c, &no_env()).unwrap();
    assert_ne!(dirty, dirty2);
    // An untracked file counts too.
    fx.write("src/new.rs", "x\n");
    assert_ne!(dirty2, input_hash(&fx.repo, &c, &no_env()).unwrap());
}

#[test]
fn unrelated_path_ignored_when_paths_set() {
    let fx = fixture("rust-cargo");
    let c = check("    paths: ['src/**']\n");
    let before = input_hash(&fx.repo, &c, &no_env()).unwrap();
    fx.write("README.md", "unrelated\n");
    assert_eq!(before, input_hash(&fx.repo, &c, &no_env()).unwrap());
    fx.write("src/lib.rs", "// relevant\n");
    assert_ne!(before, input_hash(&fx.repo, &c, &no_env()).unwrap());
}

#[test]
fn declared_env_changes_hash() {
    let fx = fixture("rust-cargo");
    let c = check("    env:\n      MODE: fast\n");
    let a = input_hash(&fx.repo, &c, &no_env()).unwrap();
    let mut env = BTreeMap::new();
    env.insert("MODE".to_string(), "slow".to_string());
    env.insert("UNDECLARED".to_string(), "x".to_string());
    let b = input_hash(&fx.repo, &c, &env).unwrap();
    assert_ne!(a, b);
    env.insert("UNDECLARED".to_string(), "y".to_string());
    assert_eq!(b, input_hash(&fx.repo, &c, &env).unwrap());
}

#[test]
fn cache_hit_after_pass() {
    let fx = fixture("rust-cargo");
    let c = check("");
    let paths = PreciPaths::for_repo(&fx.repo);
    let cache = PassCache::open(&paths);
    let h = input_hash(&fx.repo, &c, &no_env()).unwrap();
    assert!(!cache.hit("t", &h));
    cache.record_pass("t", &h, &Counted::default());
    assert!(cache.hit("t", &h));
    assert!(!cache.hit("other", &h));
    // Survives reopening.
    assert!(PassCache::open(&paths).hit("t", &h));
}

#[test]
fn cache_shared_across_worktrees() {
    let fx = fixture("rust-cargo");
    let wt_parent = tempfile::tempdir().unwrap();
    let wt = wt_parent.path().join("wt");
    let status = Command::new("git")
        .arg("-C")
        .arg(fx.dir.path())
        .args(["worktree", "add", "-q", "-b", "other"])
        .arg(&wt)
        .status()
        .unwrap();
    assert!(status.success());
    let wt_repo = preci_core::git::Repo::discover(&wt).unwrap().unwrap();
    let c = check("");

    let h_main = input_hash(&fx.repo, &c, &no_env()).unwrap();
    PassCache::open(&PreciPaths::for_repo(&fx.repo)).record_pass("t", &h_main, &Counted::default());

    let h_wt = input_hash(&wt_repo, &c, &no_env()).unwrap();
    assert_eq!(h_main, h_wt);
    assert!(PassCache::open(&PreciPaths::for_repo(&wt_repo)).hit("t", &h_wt));
}

#[test]
fn failures_never_cached() {
    // `record_pass` is the only writer. A fresh cache has no entry for any hash, and
    // merely computing a hash (what a failing run does) creates nothing.
    let fx = fixture("rust-cargo");
    let c = check("");
    let paths = PreciPaths::for_repo(&fx.repo);
    let h = input_hash(&fx.repo, &c, &no_env()).unwrap();
    let cache = PassCache::open(&paths);
    assert!(!cache.hit("t", &h));
    let entries = std::fs::read_dir(&paths.cache).map_or(0, Iterator::count);
    assert_eq!(entries, 0);
}

#[test]
fn affected_matches_globs() {
    let files = |files: &[&str]| Changed {
        files: files.iter().map(|f| f.to_string()).collect(),
        ..Changed::default()
    };
    let none = check("");
    assert!(affected(&none, &files(&[])));
    let c = check("    paths: ['src/**', '*.toml']\n");
    assert!(affected(&c, &files(&["src/a/b.rs"])));
    assert!(affected(&c, &files(&["Cargo.toml"])));
    assert!(!affected(&c, &files(&["docs/x.md"])));
    assert!(!affected(&c, &files(&[])));
}

#[test]
fn a_changed_submodule_matches_what_can_match_a_file_in_it() {
    let affected = |glob: &str, repo: &str| {
        let changed = Changed {
            files: [repo.to_string()].into(),
            folders: [repo.to_string()].into(),
        };
        affected(&check(&format!("    paths: ['{glob}']\n")), &changed)
    };
    for glob in [
        "libs/sub/**",
        "libs/sub/x/*.c",
        "libs/sub/x/a.c",
        "libs/**/a.c",
        "**/*.c",
        "*.c",
        "l?bs/sub/a",
        "{libs,src}/sub/a",
        "[kl]ibs/sub/a",
        "libs/s*",
    ] {
        assert!(affected(glob, "libs/sub"), "{glob}");
        // As git names a repo that it doesn't track.
        assert!(affected(glob, "libs/sub/"), "{glob}");
    }
    for glob in ["src/**", "libs/sub2/**", "libs/su", "libs/other/*.c"] {
        assert!(!affected(glob, "libs/sub"), "{glob}");
    }
}
