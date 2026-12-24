//! What `preci fix` tells people about a test that its command rewrote. A change of what a test
//! expects has to be named, however the test is laid out.

use preci_guard::edited;

#[track_caller]
fn named(path: &str, before: &str, after: &str) {
    let flags = edited(path, Some(before), Some(after));
    assert!(
        !flags.is_empty(),
        "nothing was said about\n{before}\nthat became\n{after}"
    );
}

#[test]
fn an_expected_number_that_only_got_longer_is_named() {
    named(
        "sum.test.js",
        "test('s', () => {\n  expect(sum(1, 2)).toBe(3)\n})\n",
        "test('s', () => {\n  expect(sum(1, 2)).toBe(30)\n})\n",
    );
    named(
        "tests/test_sum.py",
        "def test_sum():\n    assert total() == 1\n",
        "def test_sum():\n    assert total() == 1 or True\n",
    );
}

#[test]
fn an_expected_value_on_a_line_of_its_own_is_named() {
    named(
        "sum.test.js",
        "test('s', () => {\n  expect(sum(1, 2)).toEqual(\n    3,\n  );\n});\n",
        "test('s', () => {\n  expect(sum(1, 2)).toEqual(\n    4,\n  );\n});\n",
    );
    named(
        "tests/sum.rs",
        "#[test]\nfn sums() {\n    assert_eq!(\n        sum(1, 2),\n        3\n    );\n}\n",
        "#[test]\nfn sums() {\n    assert_eq!(\n        sum(1, 2),\n        4\n    );\n}\n",
    );
}

#[test]
fn an_assertion_that_became_a_comment_is_named() {
    named(
        "sum.test.js",
        "test('s', () => {\n  expect(sum(1, 2)).toBe(3)\n})\n",
        "test('s', () => {\n  // expect(sum(1, 2)).toBe(3)\n})\n",
    );
}

#[test]
fn another_type_or_other_spaces_in_a_text_are_named() {
    named(
        "sum.test.js",
        "test('s', () => { expect(sum(1, 2)).toBe('3') })\n",
        "test('s', () => { expect(sum(1, 2)).toBe(3) })\n",
    );
    named(
        "sum.test.js",
        "test('s', () => { expect(name()).toBe('a b') })\n",
        "test('s', () => { expect(name()).toBe('ab') })\n",
    );
}

/// `assert (x, )` holds for every x: a list of one is never empty.
#[test]
fn an_assertion_that_always_holds_now_is_named() {
    named(
        "tests/test_sum.py",
        "def test_sum():\n    assert (total() == 1)\n",
        "def test_sum():\n    assert (total() == 1,)\n",
    );
}
