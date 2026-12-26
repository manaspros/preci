//! `preci cores`: the person's limit on the cores that checks use, for this computer only.

use clap::Args;
use preci_agents::settings::{self, Cores};

use super::store::fail;

#[derive(Args, Debug)]
pub struct CoresArgs {
    /// `half`, `all`, or a number. Without it, preci says what is set.
    pub most: Option<String>,
}

pub fn cores(args: CoresArgs) -> i32 {
    match run(args.most.as_deref()) {
        Ok(said) => {
            println!("{said}");
            0
        }
        Err(why) => fail(why),
    }
}

fn run(most: Option<&str>) -> Result<String, String> {
    let dir = preci_agents::config_dir()
        .ok_or("preci found no folder for its settings. Run `preci doctor`.")?;
    let cores = preci_runner::machine::cores();
    let wanted = match most {
        None => {
            let (set, problem) = settings::load_checked(&dir);
            let file = preci_core::paths::shown(&settings::settings_path(&dir));
            return match problem {
                Some(_) => Err(format!(
                    "preci can't read the number of cores in {file}, so checks may use every core. Fix or delete that file, then run `preci cores half`."
                )),
                None => Ok(says(set.cores, cores)),
            };
        }
        Some("all") => None,
        Some("half") => Some(Cores::Half),
        Some(other) => match other.parse() {
            Ok(n) if n > 0 && n <= cores => Some(Cores::Most(n)),
            Ok(n) if n > cores => {
                return Err(format!(
                    "`{n}` is more than the {cores} cores here, so nothing changed. Write a number up to {cores}, `all` or `half`, such as `preci cores half`."
                ));
            }
            _ => {
                return Err(format!(
                    "`{other}` is no number of cores, so nothing changed. Write a number, `all` or `half`, such as `preci cores half`."
                ));
            }
        },
    };
    settings::set_cores(&dir, wanted).map_err(|_| {
        let file = preci_core::paths::shown(&settings::settings_path(&dir));
        let again = most.unwrap_or("half");
        format!(
            "preci can't change {file}, so nothing changed. Fix or delete that file, then run `preci cores {again}`."
        )
    })?;
    Ok(format!("✓ {}", says(wanted, cores)))
}

fn says(set: Option<Cores>, cores: usize) -> String {
    match set {
        None => format!("Checks may use all {cores} cores. For less, run `preci cores half`."),
        Some(Cores::Half) => format!(
            "preci asks the tools of all running checks for at most half of the cores, {} of {cores}, on this computer. To take it back, run `preci cores all`.",
            Cores::Half.of(cores)
        ),
        Some(limit) => format!(
            "preci asks the tools of all running checks for at most {} of {cores} cores on this computer. To take it back, run `preci cores all`.",
            limit.of(cores)
        ),
    }
}
