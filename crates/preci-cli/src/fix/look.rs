//! What a fix changed, for people: the files with their line counts, and by name everything that
//! could hide a problem, such as an edited assertion or CI file.

use anyhow::Result;
use preci_core::report::GuardFlag;
use preci_guard::{Changed, GuardConfig, section_changed};

use super::state::{Saved, Store};

/// More different lines than this are not told apart one by one.
const MAX_DISTANCE: usize = 4000;

pub(crate) struct Look {
    /// `3 files changed (+12 −9)`.
    pub summary: String,
    /// One line for each file.
    pub files: Vec<String>,
    /// Edits of tests, CI files and other protected files.
    pub flags: Vec<GuardFlag>,
}

pub(crate) fn look(store: &Store<'_>, saved: &Saved, cfg: &GuardConfig) -> Result<Look> {
    let mut look = Look {
        summary: String::new(),
        files: Vec::new(),
        flags: Vec::new(),
    };
    let (mut plus, mut minus, mut count) = (0, 0, 0);
    let mut names = Vec::new();
    let mut sections = Vec::new();
    for path in saved.paths() {
        let (before, after) = store.contents(saved, path)?;
        count += 1;
        let mark = match (&before, &after) {
            (None, _) => "A",
            (_, None) => "D",
            _ => "M",
        };
        let old = before.as_deref().unwrap_or_default();
        let new = after.as_deref().unwrap_or_default();
        let lines = if old.contains(&0) || new.contains(&0) {
            "binary".to_string()
        } else {
            let (added, removed) = line_counts(old, new);
            plus += added;
            minus += removed;
            match (added, removed) {
                (0, 0) => "file mode or type only".into(),
                _ => format!("+{added} −{removed}"),
            }
        };
        look.files.push(format!("{mark} {path}  {lines}"));
        let text = |bytes: &Option<Vec<u8>>| {
            bytes
                .as_ref()
                .map(|b| String::from_utf8_lossy(b).into_owned())
        };
        let (before, after) = (text(&before), text(&after));
        look.flags.extend(preci_guard::edited(
            path,
            before.as_deref(),
            after.as_deref(),
        ));
        names.push(Changed {
            path: path.clone(),
            old_path: None,
            deleted: false,
        });
        sections.push((before.unwrap_or_default(), after.unwrap_or_default()));
    }

    look.summary = format!(
        "{} changed (+{plus} −{minus})",
        preci_core::report::count_of(count, "file")
    );

    let found = preci_guard::by_name(&names, cfg);
    look.flags.extend(found.flags);
    for (change, section) in found.sections {
        let at = names.iter().position(|n| *n == change);
        if at.is_some_and(|i| section_changed(&sections[i].0, &sections[i].1, &section)) {
            look.flags.push(protected(&change.path));
        }
    }

    Ok(look)
}

fn protected(path: &str) -> GuardFlag {
    GuardFlag {
        rule: preci_core::report::GuardRule::ProtectedFileEdited,
        file: Some(path.to_string()),
        line: None,
        message: format!("{path} is a protected file and was edited"),
    }
}

/// How many lines were added and removed, as `git diff --numstat` counts them.
fn line_counts(old: &[u8], new: &[u8]) -> (usize, usize) {
    let lines = |b: &[u8]| -> Vec<Vec<u8>> {
        b.split_inclusive(|c| *c == b'\n')
            .map(<[u8]>::to_vec)
            .collect()
    };
    let (old, new) = (lines(old), lines(new));
    let head = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let (a, b) = (&old[head..], &new[head..]);
    let tail = a.iter().rev().zip(b.iter().rev());
    let tail = tail.take_while(|(a, b)| a == b).count();
    let (a, b) = (&a[..a.len() - tail], &b[..b.len() - tail]);
    match distance(a, b) {
        Some(d) => ((d + b.len() - a.len()) / 2, (d + a.len() - b.len()) / 2),
        None => (b.len(), a.len()),
    }
}

/// The fewest lines to add and remove to get from `a` to `b` (Myers' greedy algorithm). `None`
/// when they are more than [`MAX_DISTANCE`].
fn distance<T: PartialEq>(a: &[T], b: &[T]) -> Option<usize> {
    let most = (a.len() + b.len()).min(MAX_DISTANCE);
    // The furthest place in `a` on each diagonal; `mid` is diagonal 0.
    let mid = most + 1;
    let mut far = vec![0usize; 2 * most + 3];
    for d in 0..=most {
        for k in (0..=2 * d).step_by(2) {
            let at = mid + k - d;
            let mut x = if k == 0 || (k != 2 * d && far[at - 1] < far[at + 1]) {
                far[at + 1]
            } else {
                far[at - 1] + 1
            };
            // y = x - diagonal
            let mut y = (x + mid).wrapping_sub(at);
            while x < a.len() && y < b.len() && a[x] == b[y] {
                x += 1;
                y += 1;
            }
            far[at] = x;
            if x >= a.len() && y >= b.len() {
                return Some(d);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(old: &str, new: &str) -> (usize, usize) {
        line_counts(old.as_bytes(), new.as_bytes())
    }

    #[test]
    fn lines_are_counted_like_git_does() {
        assert_eq!(counts("a\nb\nc\n", "a\nB\nc\n"), (1, 1));
        assert_eq!(counts("a\nb\n", "b\na\n"), (1, 1));
        assert_eq!(counts("", "a\nb\n"), (2, 0));
        assert_eq!(counts("a\nb\n", ""), (0, 2));
        assert_eq!(counts("a\r\nb\r\n", "a\nb\n"), (2, 2));
        assert_eq!(counts("a\nb\nc\nd\n", "x\nb\nd\ny\nz\n"), (3, 2));
        assert_eq!(counts("a\n", "a\n"), (0, 0));
    }

    #[test]
    fn very_different_files_are_counted_whole() {
        let old: String = (0..5000).map(|i| format!("a{i}\n")).collect();
        let new: String = (0..5000).map(|i| format!("b{i}\n")).collect();
        assert_eq!(counts(&old, &new), (5000, 5000));
    }
}
