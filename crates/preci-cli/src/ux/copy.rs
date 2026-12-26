//! The wording of the guided setup and `preci init`. These strings are fixed: the setup screen
//! is a product decision, so change them only on purpose (a snapshot test guards them).

/// First line of every setup screen.
pub const TAGLINE: &str = "preci — checks your code before CI does";

/// The question above the checklist.
pub const QUESTION: &str = "What should preci set up?  (space to toggle, enter to confirm)";

/// Printed once everything chosen is set up.
pub const DONE: &str = "✓ Done. Try it: ask Claude to push a change — or run `preci run` now.";

/// Printed under [`DONE`].
pub const UNDO: &str = "Undo anything with `preci remove <part>`.";
pub const MORE: &str =
    "There is more, such as checks shared by many repos: `preci add` lists it all.";

/// The question `preci init` asks before it writes `.preci.yml`.
pub const SAVE_QUESTION: &str = "Save as .preci.yml? (you can edit it later)";

/// Asked by `preci init` about checks that are likely heavy.
pub const HEAVY_QUESTION: &str = "Leave any of these to hosted CI? There they count as hosted minutes and no longer run before a push (Space to tick, Enter to go on)";

/// The last question of `preci init`.
pub const SHARED_QUESTION: &str = "Use shared checks from a repo? (owner/name, or Enter for none)";

/// Width of the title column in the checklist, so the descriptions line up.
const TITLE_WIDTH: usize = 14;

/// One checklist line, without its checkbox: the title, padded, then what the part does.
pub fn item_text(title: &str, description: &str) -> String {
    format!("{title:<TITLE_WIDTH$}{description}")
}

/// The one function that formats a checklist row, for the static screen and the terminal alike:
/// ` [x] <text>`. The leading column is a space, except on the row the cursor is on, where it is
/// `>` so the cursor shows even without colour. Rows without the cursor therefore match the
/// brief's screen byte for byte.
pub fn row(cursor: bool, checked: bool, text: &str) -> String {
    let lead = if cursor { '>' } else { ' ' };
    let mark = if checked { 'x' } else { ' ' };
    format!("{lead}[{mark}] {text}")
}

/// One checklist line as the static screen shows it (no cursor).
pub fn item_line(checked: bool, title: &str, description: &str) -> String {
    row(false, checked, &item_text(title, description))
}
