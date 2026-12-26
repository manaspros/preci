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
