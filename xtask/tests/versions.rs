//! The version of preci stands in a few files that Cargo does not read. They must all agree.

use std::{fs, path::Path};

#[test]
fn every_version_of_preci_is_the_same() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let read = |path: &str| fs::read_to_string(root.join(path)).expect(path);
    let version = env!("CARGO_PKG_VERSION");
    let version_line = format!("\"version\": \"{version}\"");
    for (path, expected) in [
        ("packages/npm/package.json", version_line.clone()),
        ("editors/vscode/package.json", version_line.clone()),
        // The lock names the package twice, among all those that it depends on.
        (
            "editors/vscode/package-lock.json",
            format!("\"name\": \"preci\",\n  {version_line}"),
        ),
        (
            "editors/vscode/package-lock.json",
            format!("\"name\": \"preci\",\n      {version_line}"),
        ),
        (
            "deploy/helm/preci/Chart.yaml",
            format!("\nversion: {version}\n"),
        ),
        (
            "deploy/helm/preci/Chart.yaml",
            format!("appVersion: \"{version}\""),
        ),
        (
            "deploy/helm/kind-test.sh",
            format!("-t preci-server:{version} "),
        ),
        (
            "deploy/helm/kind-test.sh",
            format!("docker-image preci-server:{version}"),
        ),
    ] {
        let text = read(path).replace("\r\n", "\n");
        assert!(
            text.contains(&expected),
            "{path} does not say version {version}: {expected:?} is missing. Next: set it to {version}."
        );
    }
}
