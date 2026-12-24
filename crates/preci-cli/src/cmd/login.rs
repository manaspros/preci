//! `preci login` and `preci logout`.

use clap::Args;
use preci_attest::keys::PublicKey;
use preci_client::http::server_url;
use preci_client::{LoginHow, bundle_with_notes};
use preci_core::config::OrgRef;
use time::OffsetDateTime;

use super::store::fail;

#[derive(Args, Debug)]
pub struct LoginArgs {
    /// The server's URL. Defaults to the one in `.preci.yml`.
    pub url: Option<String>,
    /// Log in with a code typed on another computer, when this one has no browser.
    #[arg(long, conflicts_with = "enroll_token")]
    pub device_code: bool,
    /// Log in a build host with a one-time token from an admin.
    #[arg(long, value_name = "TOKEN")]
    pub enroll_token: Option<String>,
}

pub fn login(args: LoginArgs) -> i32 {
    let org = match super::open_repo().and_then(|repo| match &repo {
        Some(repo) => crate::resolve::org_of(repo),
        None => Ok(None),
    }) {
        Ok(found) => found.map(|(org, _)| org),
        // A URL is enough to log in, whatever this folder is.
        Err(_) if args.url.is_some() => None,
        Err(e) => return fail(format!("{e:#}")),
    };
    let url = match (&args.url, &org) {
        (Some(url), _) => url.clone(),
        (None, Some(org)) => org.server.clone(),
        (None, None) => {
            return fail(
                "no org server is known here: this repo's default branch has no `org` block in .preci.yml. Ask your admin for the address, then run `preci login <address>`.",
            );
        }
    };
    let server = match server_url(&url) {
        Ok(server) => server,
        Err(e) => return fail(e),
    };
    let how = match args.enroll_token {
        Some(token) => LoginHow::EnrollToken(token),
        None if args.device_code => LoginHow::DeviceCode,
        None => LoginHow::Browser,
    };
    println!("Logging in to {server}");
    let device = match preci_client::login(&server, how) {
        Ok(device) => device,
        Err(e) => return fail(format!("{e:#}")),
    };
    println!(
        "This computer is logged in until {}.",
        day(device.expires_at)
    );
    if let Some(why) = &device.suspended {
        println!("{why}");
    }
    if let Some(org) = org.filter(|o| server_url(&o.server).as_ref() == Ok(&server)) {
        show_policy_keys(&org);
    }
    println!("Next: preci run");
    0
}

/// What the person compares with what their admin told them, and whether the policy opens.
fn show_policy_keys(org: &OrgRef) {
    println!("This repo accepts policy signed with:");
    for key in &org.bundle_keys {
        match PublicKey::parse(key) {
            Ok(key) => println!("  {}", key.fingerprint()),
            Err(e) => println!("  (not usable: {e})"),
        }
    }
    println!("Ask your admin to confirm that. It comes from .preci.yml on the default branch.");
    let current = bundle_with_notes(org, true);
    match (current.state.payload(), &current.state) {
        (Some(bundle), _) => println!("Org policy: version {}", bundle.version),
        (None, preci_client::BundleState::None(why)) => println!("Org policy: none yet. {why}"),
        (None, _) => {}
    }
    for note in current.notes {
        println!("  note: {note}");
    }
}

/// `2026-12-22`.
pub(crate) fn day(seconds: i64) -> String {
    OffsetDateTime::from_unix_timestamp(seconds)
        .map_or_else(|_| "an unknown day".to_string(), |t| t.date().to_string())
}

pub fn logout() -> i32 {
    match preci_client::logout() {
        Ok(servers) if servers.is_empty() => {
            println!("This computer was not logged in. To log in, run `preci login`.");
            0
        }
        Ok(servers) => {
            for server in &servers {
                println!("Logged out of {server}: its key is deleted from this computer.");
            }
            println!(
                "The server still lists this computer until its login ends; an admin can revoke it there. To log in again, run `preci login`."
            );
            0
        }
        Err(e) => fail(format!("{e:#}")),
    }
}
