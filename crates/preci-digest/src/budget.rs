//! The agent digest budget.

/// The digest may use at most this many estimated tokens.
pub const MAX_TOKENS: usize = 400;

/// Hard cap on the digest length in characters (`MAX_TOKENS` at 4 characters a token).
pub const MAX_CHARS: usize = 1600;

/// Estimated token count: `ceil(chars / 4)`. Counts characters, not bytes.
pub fn estimate_tokens(s: &str) -> usize {
    s.chars().count().div_ceil(4)
}

/// Shortens `s` to at most `max` characters, ending in `…` when it was cut.
pub(crate) fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Shortens `s` to at most `max` characters by cutting in the middle, and says how much is gone.
pub(crate) fn clip_middle(s: &str, max: usize) -> String {
    let count = s.chars().count();
    if count <= max {
        return s.to_string();
    }
    // The number in the note can't have more digits than the whole.
    let note = |cut: usize| format!(" …[{cut} characters cut]… ");
    let Some(room) = max
        .checked_sub(note(count).chars().count())
        .filter(|r| *r > 1)
    else {
        return clip(s, max);
    };
    let (head, tail) = (room - room / 2, room / 2);
    let start: String = s.chars().take(head).collect();
    let end: String = s.chars().skip(count - tail).collect();
    format!("{start}{}{end}", note(count - head - tail))
}
