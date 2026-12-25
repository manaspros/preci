//! Error messages that end with the command to run next.
//!
//! `anyhow` prints a context first and its cause last, so a hint put in the context ends up in
//! the middle. [`hinted`] builds one message, `<what happened>: <cause>. <next command>`, with
//! the hint last.

use std::fmt::Display;

use preci_core::git::with_next_step;

pub(crate) const WRITABLE: &str = "Check that the folder is writable, then run `preci doctor`";

/// A converter for `map_err`: `what` names the step that failed, `hint` is the next command.
pub(crate) fn hinted<E: Display>(
    what: impl Into<String>,
    hint: &'static str,
) -> impl FnOnce(E) -> anyhow::Error {
    let what = what.into();
    move |cause| {
        // The cause can name a better command itself.
        let text = with_next_step(&format!("{what}: {cause:#}"), hint);
        anyhow::anyhow!("{}", text.trim_end_matches('.'))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hint_comes_last() {
        let e = hinted("could not write x", WRITABLE)(std::io::Error::other("disk full"));
        assert_eq!(
            e.to_string(),
            "could not write x: disk full. Check that the folder is writable, then run `preci doctor`"
        );
    }
}
