//! A leg of a matrix that runs another command than the one here stays a check of hosted CI, so that
//! signoff waits for it.

mod common;

use common::{CI, held, here, job};

#[test]
fn a_leg_with_a_command_of_its_own_is_a_hosted_check() {
    let cases = [
        (
            "strategy: { matrix: { include: [{ os: ubuntu-latest, run: 'npm run test:unit' }, { os: windows-latest, run: 'npm run test:win' }] } }",
            "run: '${{ matrix.run }}'",
        ),
        (
            "strategy: { matrix: { r: [stable, '1.80'] } }",
            "run: cargo +${{ matrix.r }} test",
        ),
        (
            "strategy: { matrix: { r: [stable, nightly] } }",
            "run: cargo +${{ matrix.r }} test",
        ),
    ];
    for (at, (top, step)) in cases.into_iter().enumerate() {
        let ci = job(top, &[step]);
        let files = [
            (CI, &*ci),
            (
                "package.json",
                r#"{"scripts":{"test:unit":"jest","test:win":"jest"}}"#,
            ),
        ];
        // `cargo +stable` is only offered.
        let of_ci = |all: Vec<String>| all.iter().filter(|c| c.starts_with("j/")).count();
        let runs = usize::from(at == 0);
        assert_eq!(of_ci(here(&files)), runs, "{top}: {:?}", here(&files));
        assert_eq!(held(&files).len(), 2 - runs, "{top}: {:?}", held(&files));
    }
    // The same command on another system is the same check.
    let ci = job(
        "strategy: { matrix: { os: [ubuntu-latest, windows-latest] } }\nruns-on: '${{ matrix.os }}'",
        &["run: cargo test"],
    )
    .replace("    runs-on: ubuntu-latest\n", "");
    assert_eq!(here(&[(CI, &ci)]), ["j/cargo-test: cargo test"]);
    assert_eq!(held(&[(CI, &ci)]), [""; 0]);
}
