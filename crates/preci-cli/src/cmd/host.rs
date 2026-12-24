//! `preci host`: make this computer a build host for an org, see [`crate::host`].

use clap::{Args, Subcommand};
use preci_client::Client;
use preci_client::http::server_url;
use preci_core::report::count_of;

use super::approve::{Asks, agent_started_this, person_agrees};
use super::store::fail;
use crate::host::serve::{ServeOpts, serve, trusted};
use crate::host::status::{HostStatus, JobNote};
use crate::host::trust::{self, HostTrust, describe_repo, parse_repo};
use crate::host::{NO_SANDBOX, status_of};

#[derive(Args, Debug)]
pub struct HostArgs {
    #[command(subcommand)]
    pub command: HostCommand,
}

#[derive(Subcommand, Debug)]
pub enum HostCommand {
    /// Let this computer run whatever the org's signed policy says (needs a terminal).
    Trust {
        /// The org server, such as `https://preci.example.com`.
        server: String,
        /// An owner or a repo to run checks for, such as `acme` or `acme/web`. Can be repeated.
        /// Default: every repo of the org's own name on github.com.
        #[arg(long = "repo", value_name = "OWNER[/NAME]")]
        repos: Vec<String>,
    },
    /// Take checks from the org's queue and run them, until you stop it.
    Run {
        /// The org server, such as `https://preci.example.com`.
        server: String,
        /// How many jobs to run at the same time.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
        jobs: u32,
        /// Where to fetch a repo from, if not its usual address. Can be repeated.
        #[arg(long = "remote", value_name = "OWNER/NAME=URL")]
        remotes: Vec<String>,
        /// Stop after one job.
        #[arg(long)]
        once: bool,
    },
    /// Show what this host does now and its last job.
    Status,
}

pub fn host(args: HostArgs) -> i32 {
    let done = match args.command {
        HostCommand::Trust { server, repos } => trust(&server, &repos),
        HostCommand::Run {
            server,
            jobs,
            remotes,
            once,
        } => run(
            &server,
            &ServeOpts {
                jobs: jobs as usize,
                remotes,
                once,
            },
        ),
        HostCommand::Status => status(),
    };
    done.unwrap_or_else(|e| fail(format!("{e:#}.").replace("..", ".")))
}

fn trust(server: &str, repos: &[String]) -> anyhow::Result<i32> {
    let server = server_url(server)?;
    let asks = Asks {
        command: "preci host trust",
        spec: &server,
    };
    // An agent that got itself a terminal still says who it is.
    if agent_started_this() {
        return Ok(asks.refuse());
    }
    let named = repos
        .iter()
        .map(|r| parse_repo(r))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let client = Client::for_server(&server)?;
    let Some(policy) = client.offered_policy()? else {
        return Ok(fail(format!(
            "{server} has no policy yet, so there is nothing to trust. Ask an admin to run the release workflow of the policy repo, then run `preci host trust {server}`"
        )));
    };
    if policy.signers.is_empty() {
        return Ok(fail(format!(
            "the policy on {server} names no key that signed it. Ask an admin to release it again, then run `preci host trust {server}`"
        )));
    }
    let repos = match named.is_empty() {
        false => named,
        true => match parse_repo(&policy.org) {
            Ok(owner) if owner.ends_with('/') => vec![owner],
            _ => {
                return Ok(fail(format!(
                    "the org is called {:?}, which is no owner on github.com. Say whose repos this host serves: preci host trust {server} --repo <owner>",
                    policy.org
                )));
            }
        },
    };
    let prompt = |code: &str| {
        let mut text = format!("This computer becomes a build host for {server}.\n\n");
        text += "It will run the commands of the org's signed policy, now and after every change of it, and those in `.preci.yml` on the default branch of these repos:\n";
        for repo in &repos {
            text += &format!("  - {}\n", describe_repo(repo));
        }
        text += &format!(
            "\nThe policy (org {:?}, version {}) counts only if one of these keys signed it. Compare them with what your admin says:\n",
            policy.org, policy.version
        );
        for key in &policy.signers {
            text += &format!("  - {key}\n");
        }
        text += &format!("\n{NO_SANDBOX}\n\nTo agree, type this code: {code}");
        text
    };
    if let Err(code) = person_agrees(&asks, &prompt) {
        return Ok(code);
    }
    trust::save(HostTrust {
        server: server.clone(),
        keys: policy.signers.clone(),
        repos: repos.clone(),
        at: time::OffsetDateTime::now_utc().unix_timestamp(),
    })?;
    println!("this computer trusts {server}. To start serving, run `preci host run {server}`.");
    Ok(0)
}

fn run(server: &str, opts: &ServeOpts) -> anyhow::Result<i32> {
    let server = server_url(server)?;
    let Some(trust) = trusted(&server)? else {
        eprintln!(
            "preci: nobody allowed this computer to run checks for {server}, so nothing was started. A person has to run this at a terminal: preci host trust {server}"
        );
        return Ok(2);
    };
    let client = Client::for_server(&server)?;
    println!("preci: this computer is a build host for {server}. Ctrl+C stops it.");
    for repo in &trust.repos {
        println!("preci: it runs checks of {}", describe_repo(repo));
    }
    println!("preci: {NO_SANDBOX}");
    serve(client, opts)?;
    Ok(0)
}

fn status() -> anyhow::Result<i32> {
    let hosts = trust::all()?;
    if hosts.is_empty() {
        println!(
            "this computer is no build host. To make it one, run `preci host trust <server>`."
        );
        return Ok(0);
    }
    for trust in &hosts {
        let (status, runs) = status_of(&trust.server)?;
        print!("{}", describe(trust, status.as_ref(), runs));
    }
    Ok(0)
}

fn describe(trust: &HostTrust, status: Option<&HostStatus>, runs: bool) -> String {
    let server = &trust.server;
    let repos: Vec<String> = trust.repos.iter().map(|r| describe_repo(r)).collect();
    let mut text = format!("{server}\n  serves     {}\n", repos.join(", "));
    text += &match runs {
        true => "  host       running\n".to_string(),
        false => format!("  host       not running. To start it, run `preci host run {server}`\n"),
    };
    let none = HostStatus::default();
    let status = status.unwrap_or(&none);
    if let Some(at) = status.heard_at {
        text += &format!("  server     last answered {}\n", ago(at));
    }
    for job in status.running.iter().filter(|_| runs) {
        text += &format!(
            "  now        {}, since {}\n",
            job_line(job),
            ago(job.started_at)
        );
    }
    match &status.last_job {
        None => text += "  last job   none yet\n",
        Some(job) => {
            let ended = job.ended_at.unwrap_or(job.started_at);
            text += &format!(
                "  last job   {}, {}: {}\n",
                job_line(job),
                ago(ended),
                job.how
            );
            if let Some(logs) = &job.logs {
                text += &format!("  logs       {logs}\n");
            }
        }
    }
    // The server tells hosts nothing about jobs they don't have.
    text += "  queue      not shown to hosts. On the server, `preci-server admin hosts list` shows it.\n";
    text
}

fn job_line(job: &JobNote) -> String {
    let commit = job.commit.get(..7).unwrap_or(&job.commit);
    format!(
        "job {} of {} at {commit} ({})",
        job.id,
        job.repo,
        count_of(job.checks.len(), "check")
    )
}

fn ago(at: i64) -> String {
    let seconds = (time::OffsetDateTime::now_utc().unix_timestamp() - at).max(0);
    let (n, unit) = match seconds {
        0..60 => (seconds, "second"),
        60..3_600 => (seconds / 60, "minute"),
        3_600..86_400 => (seconds / 3_600, "hour"),
        _ => (seconds / 86_400, "day"),
    };
    format!("{} ago", count_of(n as usize, unit))
}
