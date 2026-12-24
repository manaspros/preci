//! What an admin does on the server's own machine, and what only the server's database shows.

use std::fs;
use std::time::Duration;

use preci_attest::dsse::Envelope;
use preci_client::host::unchecked;
use rusqlite::Connection;
use serde_json::{Value, json};

use crate::org::Org;

/// `preci-server admin <args>`, with each secret in a file that is gone afterwards.
#[track_caller]
pub fn admin_with(org: &Org, args: &[&str], secrets: &[(&str, &str)]) {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut args: Vec<String> = args.iter().map(ToString::to_string).collect();
    for (flag, secret) in secrets {
        let file = dir.path().join(flag.trim_start_matches('-'));
        fs::write(&file, secret).expect("write a secret");
        args.extend([flag.to_string(), file.to_string_lossy().into_owned()]);
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    org.server_admin(&args);
}

/// The database of the running server.
pub fn database(org: &Org) -> Connection {
    let file = org.server.dir.path().join("data/preci.db");
    let database = Connection::open(file).expect("the server's database");
    database
        .busy_timeout(Duration::from_secs(30))
        .expect("a timeout");
    database
}

/// The eval of `check` in the newest result that the server keeps for a commit.
#[track_caller]
pub fn eval_of(org: &Org, sha: &str, check: &str) -> Value {
    let newest = "SELECT envelope FROM attestations WHERE sha = ?1 ORDER BY id DESC LIMIT 1";
    let envelope: String = database(org)
        .query_row(newest, [sha], |row| row.get(0))
        .expect("a result for the commit");
    let envelope: Envelope = serde_json::from_str(&envelope).expect("an envelope");
    let (commit, result) = unchecked(&envelope).expect("a statement");
    assert_eq!(commit, sha);
    let found = result.checks.iter().find(|c| c.name == check);
    let eval = found.and_then(|check| check.eval.as_ref());
    json!(eval.unwrap_or_else(|| panic!("no eval of {sha}: {result:#?}")))
}

/// The tokens in all receipts of the org's model proxy. An answer from the cache cost nothing.
pub fn receipts(org: &Org) -> u64 {
    let sum = "SELECT COALESCE(SUM(input_tokens + output_tokens), 0) FROM llm_receipts \
               WHERE cached = 0";
    let tokens: i64 = database(org)
        .query_row(sum, [], |row| row.get(0))
        .expect("the receipts");
    tokens.cast_unsigned()
}
