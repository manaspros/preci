//! `preci cores`: how many of this computer's cores the checks may use. Kept per computer.

use preci_testkit::{fixture, preci_command};

#[test]
fn it_is_set_shown_and_taken_back() {
    let fx = fixture("empty");
    let cores = |args: &[&str]| {
        let mut cmd = preci_command();
        cmd.arg("cores").args(args).current_dir(fx.dir.path());
        let out = cmd.output().unwrap();
        (
            out.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    };
    let (ok, said) = cores(&["half"]);
    assert!(ok && said.contains("half"), "{said}");
    let (ok, said) = cores(&[]);
    assert!(ok && said.contains("half"), "{said}");
    let (ok, said) = cores(&["all"]);
    assert!(ok && said.contains("all"), "{said}");
    let (ok, said) = cores(&["0"]);
    assert!(!ok && said.contains("preci cores half"), "{said}");
}

#[test]
fn a_value_that_means_nothing_is_said_and_one_next_step_is_named() {
    let fx = fixture("empty");
    let home = tempfile::tempdir().unwrap();
    let cores = |args: &[&str]| {
        let mut cmd = preci_command();
        cmd.arg("cores").args(args).current_dir(fx.dir.path());
        for name in [
            "PRECI_HOME",
            "HOME",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "XDG_CONFIG_HOME",
            "PRECI_CONFIG_DIR",
        ] {
            cmd.env(name, home.path());
        }
        let out = cmd.output().unwrap();
        (
            out.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    };
    let (ok, said) = cores(&["9999"]);
    assert!(!ok && said.contains("nothing changed"), "{said}");
    assert!(cores(&["1"]).0);
    let (_, shown) = cores(&[]);
    assert!(shown.contains(" 1 of "), "{shown}");
    let file = find(home.path(), "settings.toml").expect("the settings file");
    for bad in [
        "[cores]\nmost = \"3\"\n",
        "[cores]\nmost = -4\n",
        "[cores\n",
    ] {
        std::fs::write(&file, bad).unwrap();
        let (ok, said) = cores(&[]);
        assert!(!ok && said.contains("preci cores half"), "{bad}: {said}");
        assert!(!said.contains("all"), "{bad}: {said}");
    }
    let (ok, said) = cores(&["half"]);
    assert!(!ok, "{said}");
    assert_eq!(
        said.matches("preci ").count() - said.matches("preci can't").count(),
        1,
        "{said}"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "[cores\n");
}

fn find(dir: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
    std::fs::read_dir(dir).ok()?.flatten().find_map(|e| {
        let path = e.path();
        match path.is_dir() {
            true => find(&path, name),
            false => (e.file_name() == name).then_some(path),
        }
    })
}
