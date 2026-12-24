use clap::Parser;
use preci_cli::cmd::{Cli, run_cli};

fn main() {
    let cli = Cli::parse();
    std::process::exit(run_cli(cli));
}
