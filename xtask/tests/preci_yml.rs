//! `.preci.yml` splits the test files of preci-cli into several checks. Each of them has to be in
//! exactly one, and a change to it has to start that one.

use std::{fs, path::Path};

#[test]
fn every_test_of_preci_cli_is_in_exactly_one_check() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let text = fs::read_to_string(root.join(".preci.yml")).unwrap();
    let config: serde_norway::Value = serde_norway::from_str(&text).unwrap();

    let mut listed = Vec::new();
    let mut unit = 0;
    for (id, check) in config["checks"].as_mapping().unwrap() {
        let id = id.as_str().unwrap();
        let Some(run) = check["run"].as_sequence() else {
            continue;
        };
        let run: Vec<&str> = run.iter().filter_map(|word| word.as_str()).collect();
        if !run.contains(&"tests/run.sh") || !run.contains(&"preci-cli") {
            continue;
        }
        if run == ["sh", "tests/run.sh", "--lib", "preci-cli"] {
            unit += 1;
            continue;
        }
        let files: Vec<&str> = run
            .windows(2)
            .filter(|pair| pair[0] == "--test")
            .map(|pair| pair[1])
            .collect();
        assert_eq!(
            run.len(),
            files.len() * 2 + 3,
            "{id}: write it as sh tests/run.sh --test <file>... preci-cli"
        );
        let names = match files[..] {
            [one] => one.to_string(),
            _ => format!("{{{}}}", files.join(",")),
        };
        let own = format!("crates/preci-cli/tests/{names}.rs");
        let paths = check["paths"].as_sequence().expect("paths");
        assert!(
            paths.iter().any(|path| path.as_str() == Some(own.as_str())),
            "{id}: a change to its test files must start it. Next: add \"{own}\" to its paths"
        );
        listed.extend(files.iter().map(|file| file.to_string()));
    }
    assert_eq!(unit, 1, "one check runs the unit tests of preci-cli");

    let folder = root.join("crates/preci-cli/tests");
    let mut there = Vec::new();
    for entry in fs::read_dir(&folder).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|extension| extension == "rs") {
            there.push(path.file_stem().unwrap().to_str().unwrap().to_string());
        }
        assert!(
            !path.join("main.rs").exists(),
            "{}: this test counts only the .rs files of tests/",
            path.display()
        );
    }
    there.sort();
    listed.sort();
    assert_eq!(
        listed, there,
        "each file in crates/preci-cli/tests belongs to exactly one test-cli check of .preci.yml"
    );

    // No check runs the unit tests of the program itself, so it must have none.
    let main = fs::read_to_string(root.join("crates/preci-cli/src/main.rs")).unwrap();
    assert!(!main.contains("#[test]") && !main.contains("mod "));
}
