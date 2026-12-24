use clap::Parser;
use preci_cli::cmd::{Cli, run_cli, spelled_out};

fn main() {
    let cli = Cli::parse_from(spelled_out(std::env::args_os()));
    std::process::exit(run_cli(cli));
}
