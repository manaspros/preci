//! An offer says all that would run.

mod common;

use common::{CI, found, job, package};
use preci_discover::offers;

#[test]
fn an_offer_shows_the_text_of_the_script() {
    let ci = job("", &["run: npm test"]);
    let scripts = package(&[
        ("pretest", "docker compose up -d"),
        ("test", "npm run unit"),
        ("unit", "jest && acme-report"),
    ]);
    let found = found(&[(CI, &ci), ("package.json", &scripts)]);
    let offers = offers(&found);
    assert_eq!(offers.len(), 1, "{offers:?}");
    let text = offers[0].script.join("\n");
    for part in [
        "pretest: docker compose up -d",
        "test: npm run unit",
        "unit: jest && acme-report",
    ] {
        assert!(text.contains(part), "{part} is missing in {text}");
    }
}
