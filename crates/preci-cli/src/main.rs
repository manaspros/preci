use clap::Parser;
use preci_cli::cmd::{Cli, run_cli};

fn main() {
    let mut args: Vec<_> = std::env::args_os().collect();
    // `preci -- npm test` is short for `preci run -- npm test`. Claude Code, asked not to ask again
    // about a command, allows all that starts with `preci run`, but only this one with `preci --`.
    if args.get(1).is_some_and(|arg| arg == "--") {
        args.insert(1, "run".into());
    }
    let cli = Cli::parse_from(args);
    std::process::exit(run_cli(cli));
}
