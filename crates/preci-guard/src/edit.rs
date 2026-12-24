//! What a program did to one test file, given its text before and after. `preci fix` asks, so that
//! a repair command can't weaken a test without anybody noticing.

use preci_core::report::{GuardFlag, GuardRule};

use crate::markers::assertion_count;
use crate::rules::{FileChange, is_test_file, line_diff, test_file_flags};
use crate::tokens::differs_at;

/// The flags for one file. `None` as text means that the file was not there. Empty for a file that
/// holds no tests, and for one that was only laid out differently.
pub fn edited(path: &str, before: Option<&str>, after: Option<&str>) -> Vec<GuardFlag> {
    let mut flags = Vec::new();
    let Some(before) = before.filter(|_| is_test_file(path)) else {
        return flags;
    };
    let (removed, added) = line_diff(before, after.unwrap_or_default());
    let change = FileChange {
        path: path.to_string(),
        old_path: None,
        deleted: after.is_none(),
        added,
        removed,
    };
    let Some(after) = after else {
        test_file_flags(&change, &mut flags);
        return flags;
    };
    let Some(line) = differs_at(path, before, after) else {
        return flags;
    };
    test_file_flags(&change, &mut flags);
    if !flags.is_empty() {
        return flags;
    }
    let text = before.lines().nth(line as usize - 1).unwrap_or_default();
    let what = if path.ends_with(".snap") || path.contains("__snapshots__/") {
        "is a snapshot of expected output and was rewritten"
    } else if assertion_count(text) > 0 {
        "has an assertion that was rewritten"
    } else {
        "says something else now, not only in another layout"
    };
    flags.push(changed(path, line, what));
    flags
}

fn changed(path: &str, line: u32, what: &str) -> GuardFlag {
    GuardFlag {
        rule: GuardRule::AssertionsReduced,
        file: Some(path.to_string()),
        line: Some(line),
        message: format!("{path}:{line} {what}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST: &str =
        "it('adds', () => {\n  expect(add(1, 2)).toBe(3)\n  expect(add(2, 2)).toBe(4)\n})\n";

    fn rules(before: &str, after: Option<&str>) -> Vec<GuardRule> {
        let flags = edited("src/a.test.ts", Some(before), after);
        flags.into_iter().map(|f| f.rule).collect()
    }

    #[test]
    fn laying_a_test_out_differently_is_no_flag() {
        let formatted = "it(\"adds\", () => {\n  expect(\n    add(1, 2),\n  ).toBe(3);\n  expect(add(2, 2)).toBe(4);\n});\n";
        assert!(rules(TEST, Some(formatted)).is_empty());
        // Next to a change of another line it is named: what a test sets up decides what it proves.
        let more = format!("const x = 1;\n{formatted}");
        assert_eq!(rules(&format!("var x = 1\n{TEST}"), Some(&more)).len(), 1);
    }

    #[test]
    fn a_weakened_test_is_flagged() {
        let other = TEST.replace("toBe(3)", "toBe(4)");
        assert_eq!(rules(TEST, Some(&other)), [GuardRule::AssertionsReduced]);
        let fewer = TEST.replace("  expect(add(2, 2)).toBe(4)\n", "");
        assert_eq!(rules(TEST, Some(&fewer)), [GuardRule::AssertionsReduced]);
        let skipped = TEST.replace("it(", "it.skip(");
        assert!(rules(TEST, Some(&skipped)).contains(&GuardRule::SkipMarkerAdded));
        assert_eq!(rules(TEST, None), [GuardRule::TestFileDeleted]);
    }

    #[test]
    fn snapshots_count_and_other_files_do_not() {
        let snap = edited("src/__snapshots__/a.test.ts.snap", Some("a"), Some("b"));
        assert_eq!(snap.len(), 1);
        assert!(edited("src/a.ts", Some(TEST), None).is_empty());
        assert!(edited("src/new.test.ts", None, Some(TEST)).is_empty());
    }
}
