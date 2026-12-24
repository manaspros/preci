//! The address of a GitHub Enterprise Server among the options.

use std::net::SocketAddr;

use clap::Parser;
use preci_server::settings::{Options, Urls};

fn urls(github: &str) -> anyhow::Result<Urls> {
    let args = ["preci-server", "--data", "x", "--github-url", github];
    let listening: SocketAddr = "127.0.0.1:8787".parse().unwrap();
    Urls::from_options(&Options::try_parse_from(args).unwrap(), listening)
}

/// The names of repos have no room for a port, so every repo there would be refused.
#[test]
fn a_github_on_a_port_of_its_own_is_refused() {
    let error = urls("https://github.acme.test:8443")
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("PRECI_GITHUB_URL") && error.contains("port 8443"),
        "{error}"
    );
    for fine in [
        "https://github.acme.test",
        "https://github.acme.test:443",
        "http://127.0.0.1:4711",
    ] {
        assert!(urls(fine).is_ok(), "{fine}");
    }
}
