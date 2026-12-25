//! The commands that `preci --` did not start because of a rule. The hook `memory` doesn't change one
//! of these again, or Claude would be sent from one to the other for ever when the two see different
//! settings.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use preci_client::state::{self, Saved};

const SECONDS: u64 = 60 * 60;
const MOST: usize = 64;

/// The time and a number for the words, which can hold a password.
type Notes = Vec<(u64, u64)>;

fn file() -> Option<PathBuf> {
    Some(state::state_dir()?.join("refused.json"))
}

/// The folder doesn't count: the two can see different ones.
fn number_of(words: &[String]) -> u64 {
    let mut hasher = DefaultHasher::new();
    words.hash(&mut hasher);
    hasher.finish()
}

fn fresh(file: &std::path::Path) -> Notes {
    let now = now();
    let mut notes: Notes = match state::read_json(file) {
        Saved::Found(notes) => notes,
        _ => Notes::new(),
    };
    notes.retain(|(at, _)| now.abs_diff(*at) < SECONDS);
    notes
}

fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.unwrap_or_default().as_secs()
}

pub(super) fn note(words: &[String]) {
    let Some(file) = file() else { return };
    let Ok(_lock) = state::lock(&file) else {
        return;
    };
    let number = number_of(words);
    let mut notes = fresh(&file);
    notes.retain(|(_, n)| *n != number);
    notes.push((now(), number));
    let first = notes.len().saturating_sub(MOST);
    let text = serde_json::to_string(&notes[first..]).unwrap_or_default();
    // Not in one step, and it needn't be: a broken file counts as an empty one.
    let _ = std::fs::write(&file, text);
}

/// Whether `preci --` refused this in the last hour. Also when it could not have noted that.
pub(super) fn was(words: &[String]) -> bool {
    let Some(file) = file().filter(|file| state::lock(file).is_ok()) else {
        return true;
    };
    let number = number_of(words);
    fresh(&file).iter().any(|(_, n)| *n == number)
}
