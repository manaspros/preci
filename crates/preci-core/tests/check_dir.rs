//! Where the files a check names are, seen from the repo root.

use std::path::{Path, PathBuf};

use preci_core::paths::{CheckDir, strip_root};

fn tree(files: &[&str]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("Repo");
    for f in files {
        let p = root.join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "x").unwrap();
    }
    (dir, root)
}

fn slashed(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

fn shown(root: &Path, cwd: Option<&str>, file: &str) -> String {
    CheckDir::new(root, cwd.map(Path::new))
        .locate(file, root)
        .shown
}

#[test]
fn the_folder_of_the_check_comes_first_then_the_root() {
    let (_t, root) = tree(&["packages/a/src/x.ts", "src/x.ts", "src/only.ts", "b/y.ts"]);
    for cwd in ["packages/a", "./packages/a/", "packages/b/../a"] {
        let shown = |f| shown(&root, Some(cwd), f);
        assert_eq!(shown("src/x.ts"), "packages/a/src/x.ts", "{cwd}");
        assert_eq!(shown(r"src\x.ts"), "packages/a/src/x.ts");
        assert_eq!(shown("src/only.ts"), "src/only.ts");
        assert_eq!(shown("../../b/y.ts"), "b/y.ts");
        assert_eq!(shown("packages/a/src/x.ts"), "packages/a/src/x.ts");
        assert_eq!(shown("src/gone.ts"), "src/gone.ts");
        assert_eq!(shown("dist/../src/x.ts"), "packages/a/src/x.ts");
        assert_eq!(shown("../../../z.ts"), "../../../z.ts");
    }
    assert_eq!(shown(&root, None, "src/x.ts"), "src/x.ts");
    assert_eq!(shown(&root, None, "b/../src/x.ts"), "src/x.ts");
}

#[test]
fn a_folder_outside_the_repo_has_no_name_in_it() {
    let (t, root) = tree(&["src/x.ts"]);
    std::fs::create_dir_all(t.path().join("other")).unwrap();
    std::fs::write(t.path().join("other/z.ts"), "z").unwrap();
    assert_eq!(shown(&root, Some("../other"), "z.ts"), "z.ts");
    assert_eq!(
        shown(&root, Some("src"), "../../other/z.ts"),
        "../../other/z.ts"
    );
}

#[test]
fn absolute_paths_in_this_checkout_or_the_one_it_was_made_from() {
    let (_t, root) = tree(&["packages/a/src/x.ts", "b/y.ts"]);
    let (_u, base) = tree(&["packages/a/src/x.ts", "b/y.ts"]);
    let dir = CheckDir::new(&base, Some(Path::new("packages/a")));
    for home in [&base, &root] {
        let y = dir.locate(&slashed(&home.join("b/y.ts")), &root);
        assert_eq!((&*y.shown, &*y.stable), ("b/y.ts", "b/y.ts"));
        let x = dir.locate(&slashed(&home.join("packages/a/src/x.ts")), &root);
        assert_eq!(x.shown, "packages/a/src/x.ts");
        // As if the tool had printed it relative to its own folder.
        assert_eq!(x.stable, "src/x.ts");
    }
    let outside = slashed(&root.with_file_name("Repo2").join("b/y.ts"));
    assert_eq!(dir.locate(&outside, &root).shown, outside);
}

#[test]
fn the_stable_form_does_not_depend_on_which_files_exist() {
    let (_t, full) = tree(&["packages/a/src/x.ts"]);
    let (_u, empty) = tree(&["readme"]);
    let stable = |root: &Path| {
        CheckDir::new(root, Some(Path::new("packages/a")))
            .locate("src/x.ts", root)
            .stable
    };
    assert_eq!(stable(&full), "src/x.ts");
    assert_eq!(stable(&empty), "src/x.ts");
}

#[test]
fn a_reported_file_goes_back_to_the_tool_as_seen_from_its_folder() {
    let (_t, root) = tree(&["packages/a/src/x.ts", "packages/b/z.ts", "b/y.ts"]);
    let dir = CheckDir::new(&root, Some(Path::new("packages/a")));
    for (reported, from_cwd) in [
        ("packages/a/src/x.ts", "src/x.ts"),
        ("b/y.ts", "../../b/y.ts"),
        ("packages/b/z.ts", "../b/z.ts"),
        ("src/gone.ts", "src/gone.ts"),
        ("/abs/z.ts", "/abs/z.ts"),
    ] {
        assert_eq!(dir.for_tool(reported), from_cwd);
    }
    let at_root = CheckDir::new(&root, None);
    assert_eq!(at_root.for_tool("b/y.ts"), "b/y.ts");
}

#[test]
fn verbatim_prefixes_backslashes_and_case_do_not_matter() {
    for (path, root) in [
        (r"\\?\C:\repo\src\x.ts", r"C:\repo"),
        (r"c:\Repo\src\x.ts", r"\\?\C:\repo"),
        ("C:/repo/src/x.ts", r"C:\repo\"),
        (r"\\?\UNC\srv\share\src\x.ts", r"\\srv\share"),
        ("/repo/src/x.ts", "/repo"),
    ] {
        assert_eq!(
            strip_root(path, Path::new(root)).as_deref(),
            Some("src/x.ts"),
            "{path} in {root}"
        );
    }
    for (path, root) in [
        ("C:/repo2/src/x.ts", "C:/repo"),
        ("src/x.ts", "/repo"),
        ("/other/x.ts", "/repo"),
    ] {
        assert_eq!(strip_root(path, Path::new(root)), None);
    }
}

/// macOS temp folders are reached through a link (`/var` is `/private/var`).
#[cfg(unix)]
#[test]
fn a_root_reached_through_a_link_is_the_same_root() {
    let (t, root) = tree(&["packages/a/src/x.ts"]);
    let link = t.path().join("link");
    std::os::unix::fs::symlink(&root, &link).unwrap();
    let real = slashed(&root.canonicalize().unwrap().join("packages/a/src/x.ts"));
    let linked = slashed(&link.join("packages/a/src/x.ts"));
    assert_eq!(
        strip_root(&real, &link).as_deref(),
        Some("packages/a/src/x.ts")
    );
    assert_eq!(
        strip_root(&linked, &root).as_deref(),
        Some("packages/a/src/x.ts")
    );
}
