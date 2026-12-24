//! No log level shows a forge's tokens. `identity.rs` checks this for the sign-in provider's client
//! secret, and `llm_proxy.rs` for the key of a model provider.
//!
//! Alone in its file, because a program has one log.

use std::io::Write;
use std::sync::{Arc, Mutex};

use preci_server::forge::gitlab;
use preci_server::testutil::test_app;
use preci_stubs::gitlab::StubGitlab;
use serde_json::json;

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn no_log_level_shows_forge_tokens() {
    let log = Log::default();
    let writer = log.clone();
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .init();
    tracing::trace!("the log works");

    let gitlab = StubGitlab::start();
    let app = test_app();
    let settings = json!({
        "url": gitlab.url(), "token": gitlab.token(), "signing_token": gitlab.signing_token(),
    });
    gitlab::connect(&app, serde_json::from_value(settings).unwrap()).unwrap();
    assert!(!gitlab.requests().is_empty(), "the token was sent");

    let log = String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
    assert!(log.contains("the log works"));
    for secret in [gitlab.token(), gitlab.signing_token()] {
        // A dump of a request has 16 bytes on each line, so look for any 8 of them.
        for part in secret.as_bytes().windows(8) {
            let part = std::str::from_utf8(part).unwrap();
            let line = log.lines().find(|line| line.contains(part));
            assert_eq!(line, None, "a token was logged");
        }
    }
}
