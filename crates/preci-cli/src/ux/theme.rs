//! The prompt theme. It draws the checklist exactly as the setup screen copy shows it (see
//! [`copy`](super::copy)), with `console` styles for colour. Colour is off when `NO_COLOR` is set
//! and when the output is not a terminal.

use std::fmt;

use console::Style;
use dialoguer::theme::Theme;

use super::copy;
use crate::output::use_color;

/// Turn `console`'s colour on or off for this process, once, before anything is drawn.
pub fn init() {
    console::set_colors_enabled(use_color());
    console::set_colors_enabled_stderr(use_color());
}

/// Draws the question with no decoration and each row through [`copy::row`], so the terminal
/// shows the same text as [`render_screen`](crate::cmd::setup::render_screen).
#[derive(Debug, Default)]
pub struct ChecklistTheme;

/// The look of the checklist and of yes/no questions.
pub fn theme() -> ChecklistTheme {
    ChecklistTheme
}

impl Theme for ChecklistTheme {
    fn format_prompt(&self, f: &mut dyn fmt::Write, prompt: &str) -> fmt::Result {
        write!(f, "{prompt}")
    }

    fn format_multi_select_prompt_item(
        &self,
        f: &mut dyn fmt::Write,
        text: &str,
        checked: bool,
        active: bool,
    ) -> fmt::Result {
        let row = copy::row(active, checked, text);
        if active {
            write!(f, "{}", Style::new().cyan().apply_to(row))
        } else {
            write!(f, "{row}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(text: &str, checked: bool, active: bool) -> String {
        let mut s = String::new();
        ChecklistTheme
            .format_multi_select_prompt_item(&mut s, text, checked, active)
            .unwrap();
        s
    }

    #[test]
    fn rows_render_exactly_as_the_screen_copy_with_colour_off() {
        console::set_colors_enabled(false);
        let text = copy::item_text("Claude Code", "run checks when Claude pushes or opens a PR");
        assert_eq!(
            item(&text, true, false),
            " [x] Claude Code   run checks when Claude pushes or opens a PR"
        );
        assert_eq!(
            item(&text, false, false),
            " [ ] Claude Code   run checks when Claude pushes or opens a PR"
        );
        // The cursor row shows `>` in the leading column, so it is visible without colour.
        assert_eq!(
            item(&text, true, true),
            ">[x] Claude Code   run checks when Claude pushes or opens a PR"
        );
        assert_eq!(
            item(&text, false, true),
            ">[ ] Claude Code   run checks when Claude pushes or opens a PR"
        );
        let mut q = String::new();
        ChecklistTheme
            .format_multi_select_prompt(&mut q, copy::QUESTION)
            .unwrap();
        assert_eq!(q, copy::QUESTION, "no leading space, no colon");
    }

    #[test]
    fn inactive_rows_match_the_static_screen_rows() {
        console::set_colors_enabled(false);
        let text = copy::item_text("Codex", "same, for Codex");
        assert_eq!(
            item(&text, false, false),
            copy::item_line(false, "Codex", "same, for Codex")
        );
    }
}
