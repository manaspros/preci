//! `preci-server admin`: what an admin does on the server's own machine. Whoever can read and write
//! the server's data may do it, so there is no network address for any of this.
//!
//! A secret is typed at a prompt or read from a file, never given as an argument, and never printed
//! again. A token that the server makes is printed once.

use std::io::{BufRead, IsTerminal};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use preci_attest::keys::PublicKey;
use preci_llm::Provider as Model;
use time::OffsetDateTime;

use crate::App;
use crate::forge::{bitbucket, gitlab};
use crate::http::ApiError;
use crate::identity::{devices, misleading, oidc};
use crate::settings::Advised;
use crate::store::Store;
use crate::{bundles, hosts, llm_proxy, scim, vals};

#[derive(Subcommand, Debug, Clone)]
pub enum Command {
    /// List, revoke and restore the computers that are logged in.
    Devices {
        #[command(subcommand)]
        command: Devices,
    },
    /// The public keys whose signed policy this server accepts.
    SigningKeys {
        #[command(subcommand)]
        command: SigningKeys,
    },
    /// Enroll build hosts and give them repos.
    Hosts {
        #[command(subcommand)]
        command: Hosts,
    },
    /// Make the token for the identity provider's SCIM settings. The one before stops working.
    ScimToken,
    /// Replace the sign-in provider. The client secret is asked for.
    SignIn {
        #[arg(long)]
        issuer: String,
        #[arg(long)]
        client_id: String,
        /// Whoever signs in with this verified address is an admin.
        #[arg(long)]
        admin_email: String,
        /// Read the client secret from this file instead of asking.
        #[arg(long)]
        client_secret_file: Option<PathBuf>,
    },
    /// Connect GitLab or replace its tokens. Both tokens are asked for.
    Gitlab {
        /// Such as https://gitlab.com.
        #[arg(long)]
        url: String,
        #[arg(long)]
        token_file: Option<PathBuf>,
        #[arg(long)]
        signing_token_file: Option<PathBuf>,
    },
    /// Connect a Bitbucket workspace or replace its secrets. Both are asked for.
    Bitbucket {
        #[arg(long)]
        workspace: String,
        #[arg(long)]
        token_file: Option<PathBuf>,
        #[arg(long)]
        webhook_secret_file: Option<PathBuf>,
    },
    /// Replace the org's account at a model provider. The key is asked for.
    ModelKey {
        #[arg(value_parser = ["anthropic", "openai"])]
        provider: String,
        /// The provider's address, such as https://api.anthropic.com.
        #[arg(long)]
        address: String,
        #[arg(long)]
        key_file: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum Devices {
    List,
    /// For good: the computer's key can't be used again.
    Revoke {
        id: String,
    },
    /// Lift a suspension.
    Restore {
        id: String,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum SigningKeys {
    List,
    /// The `ed25519:…` line that `preci policy key` prints.
    Add {
        key: String,
    },
    /// Take a key out of use for good, with every policy that only it signed.
    Revoke {
        key: String,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum Hosts {
    List,
    /// Make a token that enrolls one build host within an hour.
    Token {
        /// The admin who owns the host's login. Needed when there is more than one.
        #[arg(long = "as", value_name = "EMAIL")]
        owner: Option<String>,
    },
    /// Say which repos a host works on. Without `--repo` it works on none.
    Assign {
        id: String,
        #[arg(long = "repo")]
        repos: Vec<String>,
        #[arg(long = "label")]
        labels: Vec<String>,
        /// The admin to record. Needed when there is more than one.
        #[arg(long = "as", value_name = "EMAIL")]
        owner: Option<String>,
    },
}

/// Does what the command says and returns what to print.
pub fn run(app: &App, command: &Command) -> Result<String> {
    execute(app, command).map_err(|error| match error.downcast_ref::<ApiError>() {
        Some(refused) => Advised(format!("{} Next: {}", refused.message, refused.next)).into(),
        None => error,
    })
}

fn execute(app: &App, command: &Command) -> Result<String> {
    let store = app.store.as_ref();
    Ok(match command {
        Command::Devices { command } => match command {
            Devices::List => device_list(app)?,
            Devices::Revoke { id } => {
                devices::revoke(app, id)?;
                format!("Revoked {}. Its key can't be used again.\n", safe(id))
            }
            Devices::Restore { id } => {
                devices::restore(app, id)?;
                format!("Restored {}.\n", safe(id))
            }
        },
        Command::SigningKeys { command } => match command {
            SigningKeys::List => key_list(store)?,
            SigningKeys::Add { key } => {
                bundles::add_key(app, &public_key(key)?, None)?;
                "Added. This server now accepts policy signed with that key.\n".into()
            }
            SigningKeys::Revoke { key } => {
                bundles::revoke_key(app, &public_key(key)?)?;
                "Revoked. Policy that only this key signed no longer counts.\n".into()
            }
        },
        Command::Hosts { command } => match command {
            Hosts::List => host_list(app)?,
            Hosts::Token { owner } => {
                let owner = admin(store, app, owner.as_deref())?;
                let token = devices::new_enroll_token(app, owner)?;
                format!(
                    "{token}\nIt works once, for one hour. On the build host, run `preci login {} --enroll-token <token>`.\nThen run `preci-server admin hosts list` here, and `preci-server admin hosts assign <id> --repo <name>`.\n",
                    app.urls.public
                )
            }
            Hosts::Assign {
                id,
                repos,
                labels,
                owner,
            } => {
                let by = admin(store, app, owner.as_deref())?;
                hosts::assign(app, by, id, repos, labels)?;
                if repos.is_empty() {
                    format!("{} now works on no repo.\n", safe(id))
                } else {
                    format!("Saved. {} takes the next job that fits.\n", safe(id))
                }
            }
        },
        Command::ScimToken => format!(
            "{}\nThis is shown once. In the identity provider, save it with the address {}/scim/v2. The token before it no longer works.\n",
            scim::new_token(store)?,
            app.urls.public
        ),
        Command::SignIn {
            issuer,
            client_id,
            admin_email,
            client_secret_file,
        } => {
            let provider = oidc::Provider {
                issuer: issuer.clone(),
                client_id: client_id.clone(),
                client_secret: secret("Client secret", client_secret_file.as_deref())?,
                admin_email: admin_email.clone(),
                admin_subject: None,
            };
            oidc::save(app, provider, oidc::By::Operator)?;
            "Saved. If the issuer or the admin's address changed, everyone has to sign in again.\n"
                .into()
        }
        Command::Gitlab {
            url,
            token_file,
            signing_token_file,
        } => {
            let connection = gitlab::ConnectBody {
                url: url.clone(),
                token: secret("Access token", token_file.as_deref())?,
                signing_token: secret("Webhook signing token", signing_token_file.as_deref())?,
            };
            gitlab::connect(app, connection)?;
            "GitLab is connected.\n".into()
        }
        Command::Bitbucket {
            workspace,
            token_file,
            webhook_secret_file,
        } => {
            let connection = bitbucket::Connect {
                workspace: workspace.clone(),
                token: secret("Access token", token_file.as_deref())?,
                webhook_secret: secret("Webhook secret", webhook_secret_file.as_deref())?,
            };
            bitbucket::connect(app, connection)?;
            "Bitbucket is connected.\n".into()
        }
        Command::ModelKey {
            provider,
            address,
            key_file,
        } => {
            let provider = match provider.as_str() {
                "anthropic" => Model::Anthropic,
                _ => Model::Openai,
            };
            let key = secret("API key", key_file.as_deref())?;
            llm_proxy::save_provider(app, provider, address, &key)?;
            "Saved.\n".into()
        }
    })
}

/// A secret from the file, else typed without being shown, else the next line of what is piped in.
fn secret(what: &str, file: Option<&Path>) -> Result<String> {
    let typed = match file {
        Some(path) => std::fs::read_to_string(path)
            .with_context(|| format!("could not read {}", path.display()))?,
        None if std::io::stdin().is_terminal() => rpassword::prompt_password(format!("{what}: "))?,
        None => {
            let mut line = String::new();
            std::io::stdin().lock().read_line(&mut line)?;
            line
        }
    };
    let typed = typed.trim();
    if typed.is_empty() {
        bail!("{what} is empty. Type it at the prompt, or give a file that holds it.");
    }
    Ok(typed.to_string())
}

fn public_key(typed: &str) -> Result<PublicKey> {
    PublicKey::parse(typed.trim()).map_err(|error| {
        Advised(format!(
            "The key can't be used: {error}. Next: paste the `ed25519:…` line that `preci policy key <owner>/<name> --server <url>` printed."
        ))
        .into()
    })
}

/// The admin to record for a change. No one signs in on the command line, so it is the only admin,
/// or the one named.
fn admin(store: &dyn Store, app: &App, email: Option<&str>) -> Result<i64> {
    let rows = store.query(
        "SELECT id, email FROM users WHERE admin = 1 AND ($1 = '' OR LOWER(email) = LOWER($1)) \
         ORDER BY email, id",
        &vals![email.unwrap_or_default()],
    )?;
    match rows.as_slice() {
        [one] => one.int("id"),
        [] => Err(Advised(format!(
            "No admin with that address has signed in, so there is nobody to record. Next: the admin has to sign in once at {}",
            app.urls.public
        ))
        .into()),
        several => {
            let names = several
                .iter()
                .map(|row| Ok(safe(row.text("email")?)))
                .collect::<Result<Vec<_>>>()?;
            Err(Advised(format!(
                "There are several admins: {}. Next: add --as <their address>",
                names.join(", ")
            ))
            .into())
        }
    }
}

/// Names come from developers' computers. They must not drive the admin's terminal.
fn safe(text: &str) -> String {
    text.chars()
        .map(|c| if misleading(c) { '?' } else { c })
        .collect()
}

fn date(seconds: i64) -> String {
    OffsetDateTime::from_unix_timestamp(seconds)
        .map(|at| at.date().to_string())
        .unwrap_or_else(|_| "?".into())
}

fn device_list(app: &App) -> Result<String> {
    let now = app.clock.now();
    let mut out = String::new();
    for device in devices::all(app)? {
        let state = if let Some(at) = device.revoked_at {
            format!("revoked {}", date(at))
        } else if device.suspended_at.is_some() {
            let why = device.suspended_reason.as_deref();
            format!("suspended: {}", safe(why.unwrap_or("no reason on record")))
        } else if device.expires_at <= now {
            format!("expired {}", date(device.expires_at))
        } else {
            format!("until {}", date(device.expires_at))
        };
        let seen = device.last_seen_at.map_or("never".into(), date);
        let unlisted = if device.unlisted {
            "  (owner not listed by SCIM)"
        } else {
            ""
        };
        out.push_str(&format!(
            "{}  {}  {}  {}  last seen {seen}  {state}{unlisted}\n",
            device.id,
            safe(&device.owner),
            safe(&device.name),
            device.fingerprint,
        ));
    }
    if out.is_empty() {
        out.push_str("No computer has logged in yet.\n");
    }
    Ok(out)
}

fn key_list(store: &dyn Store) -> Result<String> {
    let mut out = String::new();
    for row in store.query(
        "SELECT public_key, created_at, revoked_at FROM bundle_keys \
         ORDER BY created_at DESC, public_key",
        &[],
    )? {
        let state = row
            .opt_int("revoked_at")?
            .map_or("in use".into(), |at| format!("revoked {}", date(at)));
        out.push_str(&format!(
            "{}  added {}  {state}\n",
            row.text("public_key")?,
            date(row.int("created_at")?)
        ));
    }
    if out.is_empty() {
        out.push_str("No signing key yet.\n");
    }
    Ok(out)
}

fn host_list(app: &App) -> Result<String> {
    let mut out = String::new();
    for host in hosts::all(app)? {
        let state = match (host.active, host.online) {
            (false, _) => "suspended",
            (true, true) => "online",
            (true, false) => "offline",
        };
        let repos = if host.repos.is_empty() {
            "no repos".to_string()
        } else {
            safe(&host.repos.join(" "))
        };
        let system = match (&host.os, &host.arch) {
            (Some(os), Some(arch)) => format!("{os}/{arch}"),
            _ => "not seen yet".into(),
        };
        let last = host
            .last_job
            .map_or("none".into(), |(id, state)| format!("{id} {state}"));
        out.push_str(&format!(
            "{}  {}  {state}  {system}  running {}, waiting {}  last job: {last}  repos: {repos}  labels: {}\n",
            host.device_id,
            safe(&host.name),
            host.running,
            host.queued,
            safe(&host.labels.join(" ")),
        ));
    }
    if out.is_empty() {
        out.push_str("No build host yet. Start with: preci-server admin hosts token\n");
    }
    Ok(out)
}
