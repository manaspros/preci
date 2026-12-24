use preci_core::report::{GuardFlag, GuardRule};
use preci_guard::{GuardConfig, evaluate, evaluate_with_note};
use preci_testkit::fixture;

fn git(fx: &preci_testkit::FixtureRepo, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(fx.dir.path())
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn rules(flags: &[GuardFlag]) -> Vec<GuardRule> {
    flags.iter().map(|f| f.rule).collect()
}

#[test]
fn flags_new_skip() {
    let fx = fixture("node-vitest");
    fx.apply_break(false);
    let flags = evaluate(&fx.repo, Some("main"), &GuardConfig::default(), None, None);
    let skip: Vec<_> = flags
        .iter()
        .filter(|f| f.rule == GuardRule::SkipMarkerAdded)
        .collect();
    assert_eq!(skip.len(), 1, "{flags:?}");
    assert_eq!(skip[0].file.as_deref(), Some("src/auth/login.test.ts"));
    assert_eq!(skip[0].line, Some(44));
}

#[test]
fn flags_deleted_test_file() {
    let fx = fixture("node-vitest");
    fx.apply_break(false);
    let flags = evaluate(&fx.repo, Some("main"), &GuardConfig::default(), None, None);
    let deleted: Vec<_> = flags
        .iter()
        .filter(|f| f.rule == GuardRule::TestFileDeleted)
        .collect();
    assert_eq!(deleted.len(), 1, "{flags:?}");
    assert_eq!(deleted[0].file.as_deref(), Some("src/util/slug.test.ts"));
}

#[test]
fn flags_count_drop() {
    let fx = fixture("node-vitest");
    let flags = evaluate(
        &fx.repo,
        Some("main"),
        &GuardConfig::default(),
        Some(207),
        Some(212),
    );
    assert_eq!(flags.len(), 1, "{flags:?}");
    assert_eq!(flags[0].rule, GuardRule::TestCountDrop);
    assert_eq!(flags[0].message, "test count 212 → 207 vs base");
    let same = evaluate(
        &fx.repo,
        Some("main"),
        &GuardConfig::default(),
        Some(212),
        Some(212),
    );
    assert!(same.is_empty(), "{same:?}");
}

#[test]
fn flags_protected_edit() {
    let fx = fixture("node-vitest");
    fx.write("vitest.config.ts", "export default {};\n");
    let flags = evaluate(&fx.repo, Some("main"), &GuardConfig::default(), None, None);
    assert_eq!(
        rules(&flags),
        vec![GuardRule::ProtectedFileEdited],
        "{flags:?}"
    );
    assert_eq!(flags[0].file.as_deref(), Some("vitest.config.ts"));
}

#[test]
fn the_first_config_of_a_repo_is_no_edit_of_a_protected_one() {
    let fx = fixture("node-vitest");
    let found = || evaluate(&fx.repo, Some("main"), &GuardConfig::default(), None, None);
    fx.write(".preci.yml", "version: 1\n");
    assert!(found().is_empty(), "{:?}", found());
    git(&fx, &["add", "-A"]);
    git(&fx, &["commit", "-q", "-m", "first"]);
    fx.write(".preci.yml", "version: 1\nmode: warn\n");
    assert_eq!(rules(&found()), [GuardRule::ProtectedFileEdited]);
}

#[test]
fn a_config_is_not_the_first_when_main_has_one_by_now() {
    let fx = fixture("node-vitest");
    git(&fx, &["checkout", "-q", "main"]);
    git(&fx, &["branch", "old"]);
    fx.write(".preci.yml", "version: 1\n");
    git(&fx, &["add", "-A"]);
    git(&fx, &["commit", "-q", "-m", "checks"]);
    // Whoever opens a branch picks the commit where it starts.
    git(&fx, &["checkout", "-q", "old"]);
    fx.write(".preci.yml", "version: 1\nmode: warn\n");
    let flags = evaluate(&fx.repo, Some("main"), &GuardConfig::default(), None, None);
    assert_eq!(rules(&flags), [GuardRule::ProtectedFileEdited], "{flags:?}");
}

#[test]
fn flags_suppression() {
    let fx = fixture("node-vitest");
    fx.write(
        "src/util/slug.ts",
        "// eslint-disable-next-line\nexport const x = 1;\n",
    );
    let flags = evaluate(&fx.repo, Some("main"), &GuardConfig::default(), None, None);
    assert_eq!(
        rules(&flags),
        vec![GuardRule::SuppressionAdded],
        "{flags:?}"
    );
    assert_eq!(flags[0].file.as_deref(), Some("src/util/slug.ts"));
    assert_eq!(flags[0].line, Some(1));
}

#[test]
fn existing_skip_not_flagged() {
    let fx = fixture("node-vitest");
    fx.apply_break(true);
    // `break` is now the base: nothing new has happened since.
    let flags = evaluate(&fx.repo, Some("HEAD"), &GuardConfig::default(), None, None);
    assert!(flags.is_empty(), "{flags:?}");

    // A skip that exists on base and is merely edited is not new.
    let path = "src/auth/login.test.ts";
    let text = std::fs::read_to_string(fx.dir.path().join(path)).unwrap();
    fx.write(
        path,
        &text.replace("refreshes session", "refreshes the session"),
    );
    let flags = evaluate(&fx.repo, Some("HEAD"), &GuardConfig::default(), None, None);
    assert!(
        !flags.iter().any(|f| f.rule == GuardRule::SkipMarkerAdded),
        "{flags:?}"
    );
}

#[test]
fn flags_reduced_assertions() {
    let fx = fixture("node-vitest");
    let path = "src/auth/login.test.ts";
    let text = std::fs::read_to_string(fx.dir.path().join(path)).unwrap();
    let weakened: String = text
        .lines()
        .map(|l| {
            if l.contains("expect(") {
                "  it(\"x\", () => {});".to_string()
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    fx.write(path, &weakened);
    let flags = evaluate(&fx.repo, Some("main"), &GuardConfig::default(), None, None);
    assert!(
        flags
            .iter()
            .any(|f| f.rule == GuardRule::AssertionsReduced && f.file.as_deref() == Some(path)),
        "{flags:?}"
    );
}

#[test]
fn no_base_degrades() {
    let fx = fixture("node-vitest");
    fx.apply_break(false);
    fx.write("vitest.config.ts", "export default {};\n");
    let flags = evaluate(&fx.repo, None, &GuardConfig::default(), Some(1), Some(9));
    let got = rules(&flags);
    assert!(got.contains(&GuardRule::ProtectedFileEdited), "{flags:?}");
    for r in &got {
        assert!(
            matches!(
                r,
                GuardRule::ProtectedFileEdited | GuardRule::SuppressionAdded
            ),
            "{flags:?}"
        );
    }

    // Also against a repo whose HEAD is the only commit and the tree is clean.
    let clean = fixture("empty");
    let flags = evaluate(&clean.repo, None, &GuardConfig::default(), None, None);
    assert!(flags.is_empty(), "{flags:?}");
}

const SLUG_TEST: &str = "src/util/slug.test.ts";

#[test]
fn flags_deleted_test_function() {
    let fx = fixture("node-vitest");
    fx.write(
        SLUG_TEST,
        "import { expect, it } from \"vitest\";\nimport { slug } from \"./slug\";\n",
    );
    let flags = evaluate(&fx.repo, Some("main"), &GuardConfig::default(), None, None);
    let hit: Vec<_> = flags
        .iter()
        .filter(|f| f.rule == GuardRule::TestFileDeleted)
        .collect();
    assert_eq!(hit.len(), 1, "{flags:?}");
    assert_eq!(hit[0].file.as_deref(), Some(SLUG_TEST));
    assert_eq!(hit[0].line, Some(4));
    assert_eq!(hit[0].message, format!("1 test removed from {SLUG_TEST}"));
}

#[test]
fn renamed_test_function_not_flagged() {
    let fx = fixture("node-vitest");
    let text = std::fs::read_to_string(fx.dir.path().join(SLUG_TEST)).unwrap();
    fx.write(SLUG_TEST, &text.replace("slugifies", "slugifies text"));
    let flags = evaluate(&fx.repo, Some("main"), &GuardConfig::default(), None, None);
    assert!(flags.is_empty(), "{flags:?}");
}

#[test]
fn renamed_test_file_not_deleted() {
    for stage in [true, false] {
        let fx = fixture("node-vitest");
        let to = "src/util/slugify.test.ts";
        if stage {
            git(&fx, &["mv", SLUG_TEST, to]);
        } else {
            std::fs::rename(fx.dir.path().join(SLUG_TEST), fx.dir.path().join(to)).unwrap();
        }
        let flags = evaluate(&fx.repo, Some("main"), &GuardConfig::default(), None, None);
        assert!(flags.is_empty(), "staged={stage}: {flags:?}");

        // The old path is the comparison point: a skip added while moving is still caught.
        let text = std::fs::read_to_string(fx.dir.path().join(to)).unwrap();
        fx.write(to, &text.replace("it(", "it.skip("));
        let flags = evaluate(&fx.repo, Some("main"), &GuardConfig::default(), None, None);
        assert_eq!(
            rules(&flags),
            vec![GuardRule::SkipMarkerAdded],
            "staged={stage}: {flags:?}"
        );
        assert_eq!(flags[0].file.as_deref(), Some(to));
    }
}

#[test]
fn flags_mode_only_change_on_protected_file() {
    let fx = fixture("node-vitest");
    git(&fx, &["checkout", "-q", "-b", "feature"]);
    // The guard diffs the base against the working tree. With `core.fileMode=true` (Unix) the
    // mode in the working tree is the one on disk, so it has to change there too; Windows has
    // `core.fileMode=false` and takes the mode from the index.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = fx.dir.path().join("vitest.config.ts");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    git(&fx, &["update-index", "--chmod=+x", "vitest.config.ts"]);
    git(&fx, &["commit", "-q", "-m", "chmod"]);
    let flags = evaluate(&fx.repo, Some("main"), &GuardConfig::default(), None, None);
    assert_eq!(
        rules(&flags),
        vec![GuardRule::ProtectedFileEdited],
        "{flags:?}"
    );
    assert_eq!(flags[0].file.as_deref(), Some("vitest.config.ts"));
}

#[test]
fn assertions_reduced_only_for_code_files() {
    let fx = fixture("node-vitest");
    fx.write("tests/data.json", "{\"assert\": 1, \"assert2\": 2}\n");
    git(&fx, &["add", "-A"]);
    git(&fx, &["commit", "-q", "-m", "data"]);
    fx.write("tests/data.json", "{}\n");
    let flags = evaluate(&fx.repo, Some("HEAD"), &GuardConfig::default(), None, None);
    assert!(flags.is_empty(), "{flags:?}");
}

#[test]
fn unresolved_base_is_reported() {
    let fx = fixture("node-vitest");
    fx.write("vitest.config.ts", "export default {};\n");
    let (flags, note) = evaluate_with_note(
        &fx.repo,
        Some("no-such-branch"),
        &GuardConfig::default(),
        Some(1),
        Some(9),
    );
    assert_eq!(
        note.as_deref(),
        Some("base no-such-branch not found; guard compared against HEAD only")
    );
    assert_eq!(
        rules(&flags),
        vec![GuardRule::ProtectedFileEdited],
        "{flags:?}"
    );
    let (_, note) = evaluate_with_note(&fx.repo, Some("main"), &GuardConfig::default(), None, None);
    assert_eq!(note, None);
    let (_, note) = evaluate_with_note(&fx.repo, None, &GuardConfig::default(), None, None);
    assert_eq!(note, None);
}

#[test]
fn a_protected_pattern_that_cannot_be_read_is_flagged() {
    let fx = fixture("node-vitest");
    for bad in ["ci/{build,deploy/**", "pyproject.{toml#tool.pytest"] {
        let cfg = GuardConfig {
            protected: vec!["vitest.config.*".into(), bad.into()],
        };
        let flags = evaluate(&fx.repo, Some("main"), &cfg, None, None);
        assert_eq!(rules(&flags), [GuardRule::ProtectedFileEdited], "{bad}");
        assert_eq!(flags[0].file, None);
        assert!(flags[0].message.contains(bad), "{}", flags[0].message);
    }
    // The other patterns still work.
    fx.write("vitest.config.ts", "export default {};\n");
    let cfg = GuardConfig {
        protected: vec!["a/{b".into(), "vitest.config.*".into()],
    };
    let flags = evaluate(&fx.repo, Some("main"), &cfg, None, None);
    assert_eq!(flags.len(), 2, "{flags:?}");
    assert_eq!(flags[1].file.as_deref(), Some("vitest.config.ts"));
}
