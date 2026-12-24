use std::path::Path;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "xtask", about = "preci repo tasks")]
struct Cli {
    #[command(subcommand)]
    task: Task,
}

#[derive(Subcommand)]
enum Task {
    /// Write the generated pages in docs/reference, or check them.
    Docs {
        /// Fail when a generated file differs from what is committed.
        #[arg(long)]
        check: bool,
        /// Run the shell blocks marked `<!-- run -->` in the docs.
        #[arg(long)]
        check_commands: bool,
    },
}

fn main() {
    let Task::Docs {
        check,
        check_commands,
    } = Cli::parse().task;
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits inside the workspace");
    let result = (|| {
        if check {
            xtask::check(root)?;
            println!("docs: generated files are up to date");
        }
        if check_commands {
            xtask::commands::check_commands(root)?;
        }
        if !check && !check_commands {
            xtask::write(root)?;
        }
        anyhow::Ok(())
    })();
    if let Err(e) = result {
        eprintln!("xtask: {e:#}");
        std::process::exit(1);
    }
}
