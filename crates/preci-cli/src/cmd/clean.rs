//! `preci clean`: remove the clean copies that verified runs work in, and the copies of shared
//! checks that no repo uses any more.

use super::store::fail;
use preci_core::report::count_of;

pub fn clean() -> i32 {
    let repo = match super::open_repo() {
        Ok(Some(r)) => r,
        Ok(None) => return fail(super::NOT_A_REPO.trim_start_matches("preci: ")),
        Err(e) => return fail(format!("{e:#}. Run `preci doctor`.")),
    };
    match crate::shared::forget_unused() {
        Ok(gone) if gone.is_empty() => {}
        Ok(gone) => println!(
            "preci: removed the shared checks of {}, which no repo here used for 30 days.",
            gone.join(", ")
        ),
        Err(e) => {
            return fail(format!(
                "{e:#}. Close the programs that use it, then run `preci clean`."
            ));
        }
    }
    match crate::verify::worktree::clean(&repo) {
        Ok((removed, kept)) => {
            println!(
                "preci: removed {} of this repo. The next `preci verify` makes a new one.",
                count_of(removed, "clean checkout")
            );
            if kept.is_empty() {
                return 0;
            }
            let kept: Vec<String> = kept.iter().map(|p| p.display().to_string()).collect();
            fail(format!(
                "still in use: {}. When no run is going, run `preci clean`.",
                kept.join(", ")
            ))
        }
        Err(e) => fail(format!("{e:#}. Run `preci doctor`.")),
    }
}
