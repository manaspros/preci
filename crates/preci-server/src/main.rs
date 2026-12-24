use std::io::{IsTerminal, Write};
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::Parser;
use preci_server::clock::program_clock;
use preci_server::scim;
use preci_server::serve::serve;
use preci_server::settings::{self, Advised, Command, Options, Urls};
use preci_server::store::{Store, WAIT, lock_postgres, lock_sqlite, open_postgres, open_sqlite};
use preci_server::{App, admin};
use tracing_subscriber::EnvFilter;

fn main() -> ExitCode {
    let options = Options::parse();
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();
    let done = match &options.command {
        Some(Command::Admin { command }) => admin_command(&options, command),
        None if options.reset_setup => reset_setup(&options),
        None => run(&options),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("preci-server: {error:#}");
            if error.downcast_ref::<Advised>().is_none() {
                eprintln!("Fix that and start it again. To see every setting: preci-server --help");
            }
            ExitCode::FAILURE
        }
    }
}

fn run(options: &Options) -> Result<()> {
    let listener = std::net::TcpListener::bind(options.listen).with_context(|| {
        format!(
            "could not listen on {} (PRECI_LISTEN or --listen)",
            options.listen
        )
    })?;
    let address = listener.local_addr()?;
    let urls = Urls::from_options(options, address)?;

    let database = options.data.join("preci.db");
    let (store, lock) = match &options.database_url {
        Some(url) => (open_postgres(url)?, lock_postgres(url, WAIT)?),
        None => (open_sqlite(&database)?, lock_sqlite(&database, WAIT)?),
    };
    let app = App::new(store, program_clock(), urls)?;
    let _lock = lock.watch(&app.jobs);
    if app.urls.is_exposed() {
        tracing::warn!(
            "{} is plain http, so sign-ins and tokens cross the network unencrypted. Put a TLS proxy in front and set PRECI_PUBLIC_URL to its https:// address",
            app.urls.public
        );
    }
    tracing::info!("listening on {address}, reachable at {}", app.urls.public);
    if let Some(token) = settings::start_setup(&app)? {
        let mut out = std::io::stdout();
        writeln!(
            out,
            "Open {}/setup?token={token} to finish setup",
            app.urls.public
        )?;
        out.flush()?;
    }

    serve(&app, listener, async {
        stop_signal().await;
        let mut again = Box::pin(stop_signal());
        // Looking once starts listening, so that a quick second signal isn't missed.
        tokio::select! {
            biased;
            () = &mut again => stop_now(),
            () = std::future::ready(()) => {}
        }
        tokio::spawn(async {
            again.await;
            stop_now();
        });
    })
}

fn stop_now() -> ! {
    eprintln!("preci-server: stopped without waiting for the running jobs");
    std::process::exit(130);
}

/// The database of a server that has run before. Making a new one would help nobody.
fn existing(options: &Options) -> Result<Arc<dyn Store>> {
    let database = options.data.join("preci.db");
    match &options.database_url {
        Some(url) => open_postgres(url),
        None if !database.exists() => {
            bail!(
                "there is no database at {} (PRECI_DATA or --data). For Postgres, set PRECI_DATABASE_URL",
                database.display()
            )
        }
        None => open_sqlite(&database),
    }
}

/// `preci-server admin …`: works while the server runs, and doesn't touch its jobs.
fn admin_command(options: &Options, command: &admin::Command) -> Result<()> {
    let urls = Urls::from_options(options, options.listen)?;
    let app = App::beside(existing(options)?, program_clock(), urls);
    print!("{}", admin::run(&app, command)?);
    Ok(())
}

/// `--reset-setup`: works while the server runs, and doesn't touch its jobs.
fn reset_setup(options: &Options) -> Result<()> {
    let urls = Urls::from_options(options, options.listen)?;
    let store = existing(options)?;
    let had_scim = scim::has_token(store.as_ref())?;
    let token = settings::reset_setup(store.as_ref())?;
    println!("Open {}/setup?token={token} to finish setup", urls.public);
    println!("Everyone is signed out of the web pages. Enrolled devices keep working.");
    if had_scim {
        println!(
            "SCIM is now off, and its token no longer works. People it made inactive or removed still can't sign in."
        );
        println!(
            "To turn SCIM on again, finish setup, create a new SCIM token as an admin and save it in the identity provider."
        );
    }
    Ok(())
}

/// Resolves on Ctrl+C, and on the SIGTERM that `docker stop` sends.
async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
