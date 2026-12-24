//! Command-line options, the server's addresses, and the key-value `settings` table.

use std::convert::Infallible;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::str::FromStr;

use anyhow::{Result, bail};
use axum::http::Uri;
use clap::{Parser, Subcommand};
use preci_core::repo_name::RepoName;

use crate::App;
use crate::auth::{hash_secret, new_secret};
use crate::store::Store;
use crate::{admin, identity, scim, vals};

/// The preci org server.
#[derive(Parser, Debug, Clone)]
#[command(name = "preci-server", version)]
pub struct Options {
    /// Address to listen on.
    #[arg(long, env = "PRECI_LISTEN", default_value = "127.0.0.1:8787")]
    pub listen: SocketAddr,

    /// Folder for the server's data.
    #[arg(long, env = "PRECI_DATA")]
    pub data: PathBuf,

    /// Use this Postgres database instead of SQLite: postgres://user:password@host:5432/database
    #[arg(long, env = "PRECI_DATABASE_URL", hide_env_values = true)]
    pub database_url: Option<DatabaseUrl>,

    /// The address people and GitHub use to reach this server. Defaults to the listen address.
    #[arg(long, env = "PRECI_PUBLIC_URL")]
    pub public_url: Option<String>,

    /// GitHub's API, for GitHub Enterprise Server.
    #[arg(
        long,
        env = "PRECI_GITHUB_API_URL",
        default_value = "https://api.github.com"
    )]
    pub github_api_url: String,

    /// GitHub's website, for GitHub Enterprise Server.
    #[arg(long, env = "PRECI_GITHUB_URL", default_value = "https://github.com")]
    pub github_url: String,

    /// Print a new setup link and stop. For when the sign-in provider no longer works and nobody can
    /// sign in to change it. Signs everyone out of the web pages; enrolled devices stay.
    #[arg(long)]
    pub reset_setup: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug, Clone)]
pub enum Command {
    /// Administer this server from its own machine.
    Admin {
        #[command(subcommand)]
        command: admin::Command,
    },
}

/// An error that ends with what to do about it, so the program adds no other advice.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Advised(pub String);

/// A database address with a password in it. Printing it shows only the kind of database.
#[derive(Clone)]
pub struct DatabaseUrl(String);

impl DatabaseUrl {
    pub fn new(url: &str) -> Self {
        Self(url.to_string())
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DatabaseUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("postgres://<hidden>")
    }
}

impl fmt::Debug for DatabaseUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Never fails: clap would print the value in its error. `open_postgres` checks it instead.
impl FromStr for DatabaseUrl {
    type Err = Infallible;

    fn from_str(url: &str) -> Result<Self, Infallible> {
        Ok(Self::new(url))
    }
}

/// Addresses without a trailing slash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Urls {
    pub public: String,
    pub github: String,
    pub github_api: String,
}

impl Urls {
    /// `public`, with GitHub's own addresses.
    pub fn new(public: &str) -> Result<Self> {
        Ok(Self {
            public: base_url("PRECI_PUBLIC_URL", public)?,
            github: "https://github.com".into(),
            github_api: "https://api.github.com".into(),
        })
    }

    /// The addresses from the options. `listening` is the address in use, for when no public URL is set.
    pub fn from_options(options: &Options, listening: SocketAddr) -> Result<Self> {
        let public = match &options.public_url {
            Some(url) => url.clone(),
            None if listening.ip().is_unspecified() => {
                format!("http://localhost:{}", listening.port())
            }
            None => format!("http://{listening}"),
        };
        let github = base_url("PRECI_GITHUB_URL", &options.github_url)?;
        let port = github.parse::<Uri>().ok().and_then(|uri| uri.port_u16());
        if let Some(port) = port
            && RepoName::parse(&format!("{github}/owner/repo")).is_none()
        {
            bail!(
                "PRECI_GITHUB_URL has a port of its own, port {port}, which preci doesn't support, because the names of repos have no port. Set it to an address without one, such as https://github.example.com"
            );
        }
        Ok(Self {
            public: base_url("PRECI_PUBLIC_URL", &public)?,
            github,
            github_api: base_url("PRECI_GITHUB_API_URL", &options.github_api_url)?,
        })
    }

    /// The public URL's origin as browsers write it: lower case, without a default port or path.
    pub fn origin(&self) -> String {
        let uri: Uri = self.public.parse().expect("checked by base_url");
        let scheme = uri.scheme_str().unwrap_or_default();
        let host = uri.host().unwrap_or_default().to_ascii_lowercase();
        match (scheme, uri.port_u16()) {
            (_, None) | ("https", Some(443)) | ("http", Some(80)) => format!("{scheme}://{host}"),
            (_, Some(port)) => format!("{scheme}://{host}:{port}"),
        }
    }

    pub fn is_https(&self) -> bool {
        self.origin().starts_with("https://")
    }

    /// Whether logins would cross a network in the clear: plain http, and not on this computer.
    pub fn is_exposed(&self) -> bool {
        let uri: Uri = self.public.parse().expect("checked by base_url");
        let host = uri.host().unwrap_or_default().trim_matches(['[', ']']);
        let local = host.eq_ignore_ascii_case("localhost")
            || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
        !self.is_https() && !local
    }
}

/// Checks an http(s) address and removes its trailing slash.
fn base_url(name: &str, url: &str) -> Result<String> {
    let valid = url.parse::<Uri>().is_ok_and(|uri| {
        matches!(uri.scheme_str(), Some("http" | "https"))
            && uri.host().is_some_and(|host| !host.is_empty())
            && uri.query().is_none()
            && !uri.authority().is_some_and(|a| a.as_str().contains('@'))
    });
    if !valid {
        bail!(
            "{name} must be a web address such as https://preci.example.com, without a user name or `?`"
        );
    }
    Ok(url.trim_end_matches('/').to_string())
}

const SETUP_TOKEN: &str = "setup_token_hash";
const SETUP_FINISHED: &str = "setup_finished_at";

pub fn get(store: &dyn Store, key: &str) -> Result<Option<String>> {
    let rows = store.query("SELECT value FROM settings WHERE key = $1", &vals![key])?;
    rows.first()
        .map(|row| Ok(row.text("value")?.to_string()))
        .transpose()
}

pub fn set(store: &dyn Store, key: &str, value: &str) -> Result<()> {
    store.exec(
        "INSERT INTO settings (key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        &vals![key, value],
    )?;
    Ok(())
}

pub fn remove(store: &dyn Store, key: &str) -> Result<()> {
    store.exec("DELETE FROM settings WHERE key = $1", &vals![key])?;
    Ok(())
}

/// Makes a new setup token, or returns `None` when setup is finished.
///
/// Only the hash is stored, so an earlier link can't be printed again: each start until then
/// replaces it.
pub fn start_setup(app: &App) -> Result<Option<String>> {
    let token = new_secret()?;
    let mut finished = false;
    app.store.tx(&mut |tx| {
        finished = setup_finished(tx)?;
        if !finished {
            set(tx, SETUP_TOKEN, &hash_secret(&token))?;
        }
        Ok(())
    })?;
    Ok((!finished).then_some(token))
}

pub fn setup_finished(store: &dyn Store) -> Result<bool> {
    Ok(get(store, SETUP_FINISHED)?.is_some())
}

/// Ends setup: the setup token stops working, for good.
pub fn finish_setup(store: &dyn Store) -> Result<()> {
    set(store, SETUP_FINISHED, "1")?;
    remove(store, SETUP_TOKEN)
}

/// Opens setup again and returns a new setup token, for an operator whose sign-in provider no longer
/// works. Nobody is an admin until they sign in again, so that the link can replace the provider.
/// SCIM is turned off, because the old provider's list would keep people of a new one out.
pub fn reset_setup(store: &dyn Store) -> Result<String> {
    let token = new_secret()?;
    store.tx(&mut |tx| {
        scim::turn_off(tx)?;
        identity::end_access(tx)?;
        remove(tx, SETUP_FINISHED)?;
        set(tx, SETUP_TOKEN, &hash_secret(&token))
    })?;
    Ok(token)
}

pub(crate) fn is_setup_token(store: &dyn Store, token: &str) -> Result<bool> {
    if setup_finished(store)? {
        return Ok(false);
    }
    Ok(get(store, SETUP_TOKEN)?.is_some_and(|hash| hash == hash_secret(token)))
}
