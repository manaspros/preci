//! What a person can pick, and the short form of a long list.

mod common;

use common::{CI, found, job};
use preci_core::config::Where;
use preci_discover::{Why, grouped, offers, pick};

#[test]
fn commands_that_a_person_can_pick() {
    let ci = job(
        "services: { db: { image: 'postgres:16' } }",
        &[
            "run: npm publish",
            "run: pip install x && pytest -q",
            "run: npm test",
            "run: npx playwright test",
            "run: 'npx vitest --shard=${{ matrix.x }}'",
            "run: ./run.sh",
            "uses: acme/lint@v1",
        ],
    );
    let mut all = found(&[(CI, &ci)]);
    let offers = offers(&all);
    let said: Vec<_> = offers.iter().map(|o| (&*o.command, o.why)).collect();
    assert_eq!(
        said,
        [
            ("pytest -q", Why::Installs),
            ("npm test", Why::Services),
            ("npx playwright test", Why::EndToEnd),
        ]
    );
    assert!(pick(&mut all, &offers[0].name));
    let picked = all.iter().find(|c| c.name == offers[0].name).unwrap();
    assert_eq!(picked.def.r#where, Where::Local);
    assert_eq!(picked.def.run, ["pytest -q"]);
    // Neither a step that publishes nor an unknown name.
    for name in ["j/npm-publish", "j/lint", "none"] {
        assert!(!pick(&mut all, name), "{name}");
    }
}

#[test]
fn many_steps_of_hosted_ci_are_one_entry() {
    let steps: Vec<String> = (0..40).map(|i| format!("run: ./step{i}.sh")).collect();
    let mut steps: Vec<&str> = steps.iter().map(String::as_str).collect();
    steps.push("run: cargo test");
    let all = found(&[(CI, &job("", &steps))]);
    assert_eq!(all.len(), 41);
    let short = grouped(all);
    let names: Vec<_> = short.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["j/cargo-test", "hosted/ci"]);
    // Signoff must know that this computer doesn't check everything.
    assert_eq!(short[1].def.r#where, Where::Remote);
    assert!(short[1].def.required && short[1].is_check());

    let few = found(&[(CI, &job("", &["run: ./a.sh", "run: cargo test"]))]);
    assert_eq!(grouped(few.clone()), few);
}
