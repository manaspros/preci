//! Which tests a run names as run, and how that answers whether a test that failed in one run has
//! passed in another. Only a name is an answer: a count, or a run that ended well, can come from
//! other tests.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hash};

/// One test that ran.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TestRun {
    /// What the tool files the test under: a class, a package, a file. Empty when it says nothing.
    pub suite: String,
    pub name: String,
    /// The file the test is in, when the tool says so. Not the place of an error.
    pub file: Option<String>,
    /// The `test_id` of its failure, when it failed.
    pub failed: Option<String>,
    /// One more result of the test before it, such as of the next `subTest`.
    pub same: bool,
}

/// What another run says about a test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    Passed,
    Failed,
    /// It doesn't say that the test ran.
    No,
}

/// More tests of one name than this are not told apart.
const MAX_OF_ONE_NAME: usize = 200;

/// All tests that one run names.
#[derive(Debug, Clone, Default)]
pub struct RanTests {
    tests: Vec<TestRun>,
    by_name: Index,
    by_id: Index,
}

/// Where the tests with one key are, by the hash of the key: the first one, and behind each the next
/// one. Two keys can have the same hash, so who follows it compares the key too.
#[derive(Debug, Clone, Default)]
struct Index {
    hash: std::hash::RandomState,
    first: HashMap<u64, usize>,
    next: Vec<Option<usize>>,
}

impl Index {
    fn new<K: Hash>(keys: impl DoubleEndedIterator<Item = Option<K>> + ExactSizeIterator) -> Index {
        let mut index = Index {
            next: vec![None; keys.len()],
            ..Index::default()
        };
        for (i, key) in keys.enumerate().rev() {
            if let Some(key) = key {
                let key = index.hash.hash_one(key);
                index.next[i] = index.first.insert(key, i);
            }
        }
        index
    }

    fn of(&self, key: impl Hash) -> impl Iterator<Item = usize> {
        let first = self.first.get(&self.hash.hash_one(key)).copied();
        std::iter::successors(first, |i| self.next[*i])
    }
}

impl RanTests {
    pub fn new(tests: Vec<TestRun>) -> RanTests {
        let names = tests
            .iter()
            .map(|t| Some((t.suite.as_str(), t.name.as_str())));
        RanTests {
            by_name: Index::new(names),
            by_id: Index::new(tests.iter().map(|t| t.failed.as_deref())),
            tests,
        }
    }

    /// Names each file as `to` does, such as from the root of the repo.
    pub fn name_files(&mut self, to: impl Fn(&str) -> String) {
        let mut known: HashMap<String, String> = HashMap::new();
        for file in self.tests.iter_mut().filter_map(|t| t.file.as_mut()) {
            *file = match known.get(file.as_str()) {
                Some(named) => named.clone(),
                None => {
                    let named = to(file);
                    known.insert(file.clone(), named.clone());
                    named
                }
            };
        }
    }

    pub fn all(&self) -> &[TestRun] {
        &self.tests
    }

    fn failed<'a>(&'a self, id: &str) -> impl Iterator<Item = &'a TestRun> {
        let of = self.by_id.of(id).map(|i| &self.tests[i]);
        of.filter(move |t| t.failed.as_deref() == Some(id))
    }

    fn named<'a>(&'a self, of: &TestRun) -> impl Iterator<Item = &'a TestRun> {
        let key = (of.suite.as_str(), of.name.as_str());
        let same = self.by_name.of(key).map(|i| &self.tests[i]);
        same.filter(move |t| t.suite == of.suite && t.name == of.name)
    }

    /// The file of the test that failed as `id`. `None` when there is none, or more than one.
    pub fn file_of(&self, id: &str) -> Option<&str> {
        let files: Option<HashSet<&str>> = self.failed(id).map(|t| t.file.as_deref()).collect();
        let files = files?;
        let mut files = files.into_iter();
        files.next().filter(|_| files.next().is_none())
    }

    /// What this run says about the test that failed as `id` in `file` in the run `first`. When
    /// several there have the same name, all of them have to have passed: nobody can tell which one
    /// is which.
    pub fn seen(&self, id: &str, file: Option<&str>, first: &RanTests) -> Seen {
        let many = |of: &RanTests| of.failed(id).nth(MAX_OF_ONE_NAME).is_some();
        if many(self) || many(first) {
            return Seen::No;
        }
        let mut of: Vec<&TestRun> = first.failed(id).collect();
        // `file` can be seen from another folder, or be the place of an error in another file.
        let here = |t: &&TestRun| {
            let (Some(own), Some(file)) = (t.file.as_deref(), file) else {
                return false;
            };
            let below = file.strip_suffix(own);
            below.is_some_and(|dir| dir.is_empty() || dir.ends_with('/'))
        };
        if of.iter().any(here) {
            of.retain(here);
        }
        let again = |f: &TestRun| f.file.is_none() || of.iter().any(|t| t.file == f.file);
        if self.failed(id).any(again) {
            return Seen::Failed;
        }
        let mut files: HashSet<(&str, &str, Option<&str>)> = HashSet::new();
        for t in &of {
            if of.len() > 1 && !files.insert((&t.suite, &t.name, t.file.as_deref())) {
                continue;
            }
            if [self, first]
                .iter()
                .any(|r| r.named(t).nth(MAX_OF_ONE_NAME).is_some())
            {
                return Seen::No;
            }
            let count = |of: &RanTests, file: Option<&Option<String>>| {
                let mut all = (0, 0);
                for n in of.named(t).filter(|n| file.is_none_or(|f| n.file == *f)) {
                    all.0 += usize::from(!n.same);
                    all.1 += usize::from(n.failed.is_some());
                }
                all
            };
            // A report can leave out the file of a test that passed. Then the name has to have
            // passed as often as it is there in all files.
            let mut wanted = count(first, Some(&t.file)).0;
            let mut now = count(self, Some(&t.file));
            if now == (0, 0) {
                wanted = count(first, None).0;
                now = count(self, Some(&None));
            }
            if now.1 > 0 {
                return Seen::Failed;
            }
            if now.0 == 0 || now.0 < wanted {
                return Seen::No;
            }
        }
        if of.is_empty() {
            Seen::No
        } else {
            Seen::Passed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test(file: Option<&str>, name: &str, failed: bool) -> TestRun {
        TestRun {
            name: name.into(),
            file: file.map(String::from),
            failed: failed.then(|| name.to_string()),
            ..TestRun::default()
        }
    }

    fn seen(first: &[TestRun], other: &[TestRun]) -> Seen {
        RanTests::new(other.to_vec()).seen("a", None, &RanTests::new(first.to_vec()))
    }

    #[test]
    fn the_file_tells_tests_of_one_name_apart() {
        let both = |x, y| {
            let tests = vec![test(Some("x.js"), "a", x), test(Some("y.js"), "a", y)];
            RanTests::new(tests)
        };
        let (first, now) = (both(true, true), both(false, true));
        assert_eq!(now.seen("a", Some("app/x.js"), &first), Seen::Passed);
        assert_eq!(now.seen("a", Some("app/y.js"), &first), Seen::Failed);
        // The place of the error is in no test file, so it can be either.
        assert_eq!(now.seen("a", Some("src/lib.js"), &first), Seen::Failed);
        let one = RanTests::new(vec![test(Some("x.js"), "a", false)]);
        assert_eq!(one.seen("a", Some("app/x.js"), &first), Seen::Passed);
        assert_eq!(one.seen("a", Some("app/y.js"), &first), Seen::No);
    }

    #[test]
    fn only_the_same_test_is_an_answer() {
        let (x, y) = (Some("x.js"), Some("y.js"));
        let bad = [test(x, "a", true)];
        assert_eq!(seen(&bad, &[test(x, "a", false)]), Seen::Passed);
        assert_eq!(seen(&bad, &[test(None, "a", false)]), Seen::Passed);
        assert_eq!(seen(&bad, &[test(x, "a", true)]), Seen::Failed);
        for other in [vec![], vec![test(y, "a", false)], vec![test(x, "b", false)]] {
            assert_eq!(seen(&bad, &other), Seen::No, "{other:?}");
        }
        // It didn't fail in the first run by that name.
        assert_eq!(seen(&[], &[test(x, "a", false)]), Seen::No);
    }

    #[test]
    fn of_tests_with_one_name_all_have_to_pass() {
        let one = |failed| test(None, "a", failed);
        let first = [one(true), one(false), one(true)];
        assert_eq!(seen(&first, &[one(false), one(false)]), Seen::No);
        assert_eq!(
            seen(&first, &[one(false), one(false), one(false)]),
            Seen::Passed
        );
        assert_eq!(
            seen(&first, &[one(false), one(false), one(true)]),
            Seen::Failed
        );
        // Two values of one `subTest` are one test.
        let again = TestRun {
            same: true,
            ..one(true)
        };
        assert_eq!(seen(&[one(true), again], &[one(false)]), Seen::Passed);
        // In two files, and the second run doesn't say where.
        let first = [test(Some("x"), "a", true), test(Some("y"), "a", false)];
        assert_eq!(seen(&first, &[one(false)]), Seen::No);
        assert_eq!(seen(&first, &[one(false), one(false)]), Seen::Passed);
    }

    #[test]
    fn the_file_of_a_test_is_said_only_when_it_is_sure() {
        let of = |tests: Vec<TestRun>| RanTests::new(tests).file_of("a").map(String::from);
        let (x, y) = (test(Some("x"), "a", true), test(Some("y"), "a", true));
        assert_eq!(of(vec![x.clone()]), Some("x".into()));
        assert_eq!(of(vec![x, y]), None);
        assert_eq!(of(vec![test(None, "a", true)]), None);
    }
}
