use clap::Parser;
use preci_cli::cmd::{Cli, run_cli, say_when_threads_run_out};

fn main() {
    say_when_threads_run_out();
    let cli = Cli::parse();
    std::process::exit(run_cli(cli));
}
