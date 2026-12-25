use preci_core::proc::{Held, Input};
use std::collections::{BTreeMap, HashMap, HashSet};

use globset::{Glob, GlobSet, GlobSetBuilder};
use preci_core::git::Repo;
use preci_core::report::{GuardFlag, GuardRule};
use tempfile::TempDir;

use crate::markers::{Lang, assertion_count, declaration_count, is_skip_marker, is_suppression};
use crate::{ByName, Changed, GuardConfig};

const TEST_GLOBS: [&str; 4] = [
    "**/*test*.*",
    "**/*spec*.*",
    "**/tests/**",
    "**/__tests__/**",
];

/// What a diff did to one file. Only added and removed lines are kept.
#[derive(Debug, Default)]
pub struct FileChange {
    pub path: String,
    /// Where the file was before, when it was renamed or moved.
    pub old_path: Option<String>,
    pub deleted: bool,
    /// `(new line number, text)`
    pub added: Vec<(u32, String)>,
    /// `(base line number, text)`
    pub removed: Vec<(u32, String)>,
}

pub fn is_test_file(path: &str) -> bool {
    glob_set(TEST_GLOBS.iter().copied()).is_match(path)
}

pub fn evaluate_with_note(
    repo: &Repo,
    base: Option<&str>,
    cfg: &GuardConfig,
    tests_run_now: Option<u32>,
    tests_run_base: Option<u32>,
) -> (Vec<GuardFlag>, Option<String>) {
    let mut flags = Vec::new();
    // Why git gave no answer to one of the guard's questions. Never read as "no changes".
    let mut blind = None;
    // Without a usable base only the checks that need no base run: compare to HEAD.
    let mut note = None;
    let mut origin = |b| {
        diff_origin(repo, b).unwrap_or_else(|why| {
            blind.get_or_insert(why);
            None
        })
    };
    let (from, full) = match base.map(|b| (b, origin(b))) {
        Some((_, Some(origin))) => (origin, true),
        Some((b, None)) => {
            note = Some(format!(
                "base {b} not found; guard compared against HEAD only"
            ));
            ("HEAD".to_string(), false)
        }
        None => ("HEAD".to_string(), false),
    };
    let (changes, links) = collect_changes(repo, &from, &mut blind);
    let tests = glob_set(TEST_GLOBS.iter().copied());

    if full {
        if let (Some(now), Some(before)) = (tests_run_now, tests_run_base)
            && now < before
        {
            flags.push(GuardFlag {
                rule: GuardRule::TestCountDrop,
                file: None,
                line: None,
                message: format!("test count {before} → {now} vs base"),
            });
        }
        for c in &changes {
            let is_test =
                tests.is_match(&c.path) || c.old_path.as_deref().is_some_and(|p| tests.is_match(p));
            if is_test {
                test_file_flags(c, &mut flags);
            }
        }
    }
    protected_flags(repo, &from, cfg, &changes, &links, &mut blind, &mut flags);
    for c in &changes {
        suppression_flags(c, &mut flags);
    }
    if let Some(why) = blind {
        flags.push(GuardFlag {
            rule: GuardRule::CouldNotLook,
            file: None,
            line: None,
            message: format!(
                "the guard could not look at the whole change, so it may miss a weakened test: {why}"
            ),
        });
    }
    (flags, note)
}

pub fn is_test(path: &str) -> bool {
    glob_set(TEST_GLOBS.iter().copied()).is_match(path)
}

pub fn by_name(changes: &[Changed], cfg: &GuardConfig) -> ByName {
    let mut found = ByName::default();
    let tests = glob_set(TEST_GLOBS.iter().copied());
    for c in changes {
        // A test file that moves to where no test is looked for is gone as a test.
        let old = c.old_path.as_deref().filter(|_| !tests.is_match(&c.path));
        let gone = c.deleted.then_some(c.path.as_str()).or(old);
        if let Some(path) = gone.filter(|path| tests.is_match(path)) {
            found.flags.push(deleted_test(path));
        }
    }
    let (whole, sections) = protected_globs(cfg, &mut found.flags);
    for c in changes {
        let hit = |glob: &GlobSet| {
            glob.is_match(&c.path) || c.old_path.as_deref().is_some_and(|old| glob.is_match(old))
        };
        if whole.iter().any(hit) {
            found.flags.push(protected_edit(&c.path));
            continue;
        }
        for (_, section) in sections.iter().filter(|(glob, _)| hit(glob)) {
            found.sections.push((c.clone(), section.to_string()));
        }
    }
    found
}

fn deleted_test(path: &str) -> GuardFlag {
    GuardFlag {
        rule: GuardRule::TestFileDeleted,
        file: Some(path.to_string()),
        line: None,
        message: format!("test file {path} was deleted"),
    }
}

fn protected_edit(path: &str) -> GuardFlag {
    GuardFlag {
        rule: GuardRule::ProtectedFileEdited,
        file: Some(path.to_string()),
        line: None,
        message: format!("{path} is a protected file and was edited"),
    }
}

pub fn test_file_flags(c: &FileChange, flags: &mut Vec<GuardFlag>) {
    if c.deleted {
        flags.push(deleted_test(&c.path));
        return;
    }
    let Some(lang) = Lang::from_path(&c.path) else {
        return;
    };
    // A skip that was already there and only got edited is not new: forgive as many added
    // marker lines as there are removed ones.
    let mut forgiven = c
        .removed
        .iter()
        .filter(|(_, l)| is_skip_marker(lang, l))
        .count();
    for (line, text) in &c.added {
        if !is_skip_marker(lang, text) {
            continue;
        }
        if forgiven > 0 {
            forgiven -= 1;
            continue;
        }
        flags.push(GuardFlag {
            rule: GuardRule::SkipMarkerAdded,
            file: Some(c.path.clone()),
            line: Some(*line),
            message: format!("{}:{line} now skips a test", c.path),
        });
    }

    let declared_added: usize = c
        .added
        .iter()
        .map(|(_, t)| declaration_count(lang, t))
        .sum();
    let declared_removed: usize = c
        .removed
        .iter()
        .map(|(_, t)| declaration_count(lang, t))
        .sum();
    if declared_removed > declared_added {
        let n = declared_removed - declared_added;
        let first = c
            .removed
            .iter()
            .find(|(_, t)| declaration_count(lang, t) > 0)
            .map(|(l, _)| *l);
        flags.push(GuardFlag {
            rule: GuardRule::TestFileDeleted,
            file: Some(c.path.clone()),
            line: first,
            message: format!(
                "{n} {} removed from {}",
                if n == 1 { "test" } else { "tests" },
                c.path
            ),
        });
    }

    let added: usize = c.added.iter().map(|(_, t)| assertion_count(t)).sum();
    let removed: usize = c.removed.iter().map(|(_, t)| assertion_count(t)).sum();
    if added < removed {
        flags.push(GuardFlag {
            rule: GuardRule::AssertionsReduced,
            file: Some(c.path.clone()),
            line: None,
            message: format!("{} has fewer assertions ({removed} → {added})", c.path),
        });
    }
}

fn suppression_flags(c: &FileChange, flags: &mut Vec<GuardFlag>) {
    let mut forgiven = c.removed.iter().filter(|(_, l)| is_suppression(l)).count();
    for (line, text) in &c.added {
        if !is_suppression(text) {
            continue;
        }
        if forgiven > 0 {
            forgiven -= 1;
            continue;
        }
        flags.push(GuardFlag {
            rule: GuardRule::SuppressionAdded,
            file: Some(c.path.clone()),
            line: Some(*line),
            message: format!("{}:{line} adds a lint or type suppression", c.path),
        });
    }
}

/// The globs of whole files, and those of files with one protected section.
type Protected<'a> = (Vec<GlobSet>, Vec<(GlobSet, &'a str)>);

fn protected_globs<'a>(cfg: &'a GuardConfig, flags: &mut Vec<GuardFlag>) -> Protected<'a> {
    // Each pattern is `glob` or `glob#section` (a TOML table prefix such as `tool.pytest`).
    let mut whole = Vec::new();
    let mut sections: Vec<(GlobSet, &str)> = Vec::new();
    for pattern in &cfg.protected {
        let (glob, section) = match pattern.split_once('#') {
            Some((glob, section)) => (glob, Some(section)),
            None => (pattern.as_str(), None),
        };
        match (one_glob(glob), section) {
            (Ok(glob), Some(section)) => sections.push((glob, section)),
            (Ok(glob), None) => whole.push(glob),
            // Nobody can say which files it should cover, so this counts as an edit of one.
            (Err(e), _) => flags.push(GuardFlag {
                rule: GuardRule::ProtectedFileEdited,
                file: None,
                line: None,
                message: format!(
                    "the protected pattern `{pattern}` is not a valid glob ({}), so the files it names are not protected; fix it where `protected` lists it",
                    e.kind()
                ),
            }),
        }
    }
    (whole, sections)
}

fn protected_flags(
    repo: &Repo,
    from: &str,
    cfg: &GuardConfig,
    changes: &[FileChange],
    links: &Submodules,
    blind: &mut Option<String>,
    flags: &mut Vec<GuardFlag>,
) {
    let (whole, sections) = protected_globs(cfg, flags);
    // The first config of a repo replaces none, so it can't weaken one. The author picks the commit
    // where a branch starts, so the default branch must have none either.
    let has_none = |rev: &str| matches!(repo.show(rev, ".preci.yml"), Ok(None));
    let is_first = |c: &FileChange| {
        c.path == ".preci.yml"
            && c.old_path.is_none()
            && has_none(from)
            && match repo.default_branch() {
                Ok(Some(main)) => has_none(&main),
                Ok(None) => true,
                Err(_) => false,
            }
    };
    let whole = |path: &str| whole.iter().any(|glob| glob.is_match(path));
    for c in changes.iter().filter(|c| !is_first(c)) {
        let hit = whole(&c.path)
            || c.old_path.as_deref().is_some_and(whole)
            || sections.iter().any(|(g, section)| {
                g.is_match(&c.path) && section_changed(repo, from, c, links, section, blind)
            });
        if hit {
            flags.push(protected_edit(&c.path));
        }
    }
}

fn section_changed(
    repo: &Repo,
    from: &str,
    c: &FileChange,
    links: &Submodules,
    section: &str,
    blind: &mut Option<String>,
) -> bool {
    let before_path = c.old_path.as_deref().unwrap_or(&c.path);
    let before = if links.before.contains(before_path) {
        None
    } else {
        repo.show_lossy(from, before_path).unwrap_or_else(|e| {
            if !no_commit(repo) {
                blind.get_or_insert_with(|| e.in_short());
            }
            None
        })
    };
    let before = before.unwrap_or_default();
    let now = std::fs::read_to_string(repo.root.join(&c.path)).unwrap_or_default();
    crate::section_changed(&before, &now, section)
}

/// The lines of every table whose name is `section` or starts with `section.`, in order.
pub fn toml_section(text: &str, section: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            let name = t
                .trim_start_matches('[')
                .split(']')
                .next()
                .unwrap_or("")
                .trim();
            inside = name == section || name.starts_with(&format!("{section}."));
        }
        if inside && !t.is_empty() {
            out.push(t.to_string());
        }
    }
    out
}

fn one_glob(pattern: &str) -> Result<GlobSet, globset::Error> {
    GlobSetBuilder::new().add(Glob::new(pattern)?).build()
}

fn glob_set<'a>(patterns: impl IntoIterator<Item = &'a str>) -> GlobSet {
    let mut b = GlobSetBuilder::new();
    for p in patterns {
        if let Ok(g) = Glob::new(p) {
            b.add(g);
        }
    }
    b.build().unwrap_or_else(|_| GlobSet::empty())
}

/// A repo without a commit has nothing to compare with: git then has no diff and no old file to
/// give, which is not the same as giving no answer.
fn no_commit(repo: &Repo) -> bool {
    matches!(repo.head_if_any(), Ok(None))
}

fn git(repo: &Repo, args: &[&str]) -> Result<Vec<u8>, String> {
    git_with_index(repo, args, None)
}

/// What git prints. An error says why there is no answer.
fn git_with_index(repo: &Repo, args: &[&str], index: Option<&TempDir>) -> Result<Vec<u8>, String> {
    let mut git = repo.command();
    git.args(args).env("LC_ALL", "C");
    if let Some(index) = index {
        git.env("GIT_INDEX_FILE", index.path().join("index"));
    }
    let out = git.held_output(Input::Nothing).map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(out.stdout);
    }
    let said = String::from_utf8_lossy(&out.stderr);
    let said = said.lines().next().unwrap_or("it does not say why");
    Err(format!("`git {}` failed: {said}", args[0]))
}

/// A copy of the index without the marks that keep an edited file out of every diff. A diff also
/// writes to the index, whose lock would make a `git add` fail that runs right now.
fn index_that_hides_nothing(repo: &Repo) -> Result<TempDir, String> {
    let place = tempfile::tempdir().map_err(|e| e.to_string())?;
    let index = place.path().join("index");
    repo.index_that_hides_nothing(&index, false)
        .map_err(|e| e.in_short())?;
    Ok(place)
}

/// The commit to diff the working tree against: the merge-base with `base`, else `base` itself.
/// `None` when `base` does not name a commit.
fn diff_origin(repo: &Repo, base: &str) -> Result<Option<String>, String> {
    if repo.commit_of(base).map_err(|e| e.in_short())?.is_none() {
        return Ok(None);
    }
    let shared = repo.merge_base(base).map_err(|e| e.in_short())?;
    Ok(Some(shared.unwrap_or_else(|| base.to_string())))
}

/// The paths that are a submodule before the change, and after it. The id of one is a commit of
/// another repo, so there are no contents to look at.
#[derive(Default)]
struct Submodules {
    before: HashSet<String>,
    after: HashSet<String>,
}

/// The mode of a submodule, as git writes it.
const SUBMODULE: &str = "160000";

impl Submodules {
    /// Takes a line of `git diff --raw`: `:<mode> <mode> <id> <id> <status>\t<path>[\t<new path>]`.
    fn read(&mut self, line: &str) {
        let Some((about, paths)) = line.strip_prefix(':').and_then(|l| l.split_once('\t')) else {
            return;
        };
        let mut modes = about.split(' ');
        let (before, after) = (modes.next(), modes.next());
        let mut paths = paths.split('\t');
        let Some(old) = paths.next() else {
            return;
        };
        let new = paths.next().unwrap_or(old);
        if before == Some(SUBMODULE) {
            self.before.insert(old.to_string());
        }
        if after == Some(SUBMODULE) {
            self.after.insert(new.to_string());
        }
    }
}

/// Added and removed lines of the working tree (staged, unstaged and untracked) versus `from`.
fn collect_changes(
    repo: &Repo,
    from: &str,
    blind: &mut Option<String>,
) -> (Vec<FileChange>, Submodules) {
    let mut links = Submodules::default();
    let mut by_path: BTreeMap<String, FileChange> = BTreeMap::new();
    // Nothing in someone's git settings or in `.gitattributes` may change what is read here: another
    // diff program, a converter, other prefixes, or `-diff`, which shows a file as binary.
    let args = [
        "diff",
        // The modes, also of a file that only moved.
        "--raw",
        "--patch",
        "--text",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--no-relative",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--submodule=short",
        "--inter-hunk-context=0",
        "-O/dev/null",
        "-U0",
        "-M",
        from,
    ];
    // The copy is gone when `shown` goes out of scope.
    let shown = index_that_hides_nothing(repo)
        .map_err(|why| {
            blind.get_or_insert(why);
        })
        .ok();
    match git_with_index(repo, &args, shown.as_ref()) {
        Ok(out) => {
            let out = String::from_utf8_lossy(&out);
            out.lines()
                .take_while(|line| !line.starts_with("diff --git "))
                .for_each(|line| links.read(line));
            for mut c in parse_diff(&out) {
                // What git prints for a submodule is its id, which is not contents.
                if links
                    .before
                    .contains(c.old_path.as_deref().unwrap_or(&c.path))
                {
                    c.removed.clear();
                }
                if links.after.contains(&c.path) {
                    c.added.clear();
                }
                // A file that changes its type is there twice: as deleted, then as new.
                if let Some(old) = by_path.remove(&c.path) {
                    c.removed.splice(0..0, old.removed);
                    // For what was a file, a submodule in its place is no file.
                    c.deleted = links.after.contains(&c.path);
                }
                by_path.insert(c.path.clone(), c);
            }
        }
        Err(why) => {
            if !no_commit(repo) {
                blind.get_or_insert(why);
            }
        }
    }
    let mut untracked = Vec::new();
    let others = git(repo, &["ls-files", "--others", "--exclude-standard", "-z"]);
    {
        let out = others.unwrap_or_else(|why| {
            blind.get_or_insert(why);
            Vec::new()
        });
        for path in String::from_utf8_lossy(&out)
            .split('\0')
            .filter(|p| !p.is_empty())
        {
            if let Ok(bytes) = std::fs::read(repo.root.join(path)) {
                untracked.push((
                    path.to_string(),
                    String::from_utf8_lossy(&bytes).into_owned(),
                ));
            }
        }
    }
    // `git mv` was not run: a moved file shows up as a deletion plus an untracked file. Pair
    // them when the new file still holds at least half of the old lines.
    let deleted: Vec<String> = by_path
        .values()
        .filter(|c| c.deleted)
        .map(|c| c.path.clone())
        .collect();
    for old in deleted {
        if links.before.contains(&old) {
            continue;
        }
        let old_text = repo.show_lossy(from, &old).unwrap_or_else(|e| {
            blind.get_or_insert_with(|| e.in_short());
            None
        });
        let Some(old_text) = old_text else {
            continue;
        };
        let pos = untracked.iter().position(|(_, new_text)| {
            let (old_n, shared) = shared_lines(&old_text, new_text);
            old_n > 0 && shared * 2 >= old_n
        });
        if let Some(i) = pos {
            let (new_path, new_text) = untracked.remove(i);
            by_path.remove(&old);
            let (removed, added) = line_diff(&old_text, &new_text);
            by_path.insert(
                new_path.clone(),
                FileChange {
                    path: new_path,
                    old_path: Some(old),
                    deleted: false,
                    added,
                    removed,
                },
            );
        }
    }
    for (path, text) in untracked {
        let added = text
            .lines()
            .enumerate()
            .map(|(i, l)| (i as u32 + 1, l.to_string()))
            .collect();
        by_path.insert(
            path.clone(),
            FileChange {
                path,
                added,
                ..FileChange::default()
            },
        );
    }
    (by_path.into_values().collect(), links)
}

fn counts(text: &str) -> HashMap<&str, usize> {
    let mut m = HashMap::new();
    for l in text.lines() {
        *m.entry(l).or_insert(0) += 1;
    }
    m
}

/// `(number of old lines, how many of them also appear in new)`.
fn shared_lines(old: &str, new: &str) -> (usize, usize) {
    let mut avail = counts(new);
    let mut total = 0;
    let mut shared = 0;
    for l in old.lines() {
        total += 1;
        if let Some(n) = avail.get_mut(l)
            && *n > 0
        {
            *n -= 1;
            shared += 1;
        }
    }
    (total, shared)
}

/// Lines only in `old` (with their line numbers) and lines only in `new`, order-insensitive.
type Lines = Vec<(u32, String)>;

pub fn line_diff(old: &str, new: &str) -> (Lines, Lines) {
    let mut in_new = counts(new);
    let mut in_old = counts(old);
    let mut removed = Vec::new();
    for (i, l) in old.lines().enumerate() {
        match in_new.get_mut(l) {
            Some(n) if *n > 0 => *n -= 1,
            _ => removed.push((i as u32 + 1, l.to_string())),
        }
    }
    let mut added = Vec::new();
    for (i, l) in new.lines().enumerate() {
        match in_old.get_mut(l) {
            Some(n) if *n > 0 => *n -= 1,
            _ => added.push((i as u32 + 1, l.to_string())),
        }
    }
    (removed, added)
}

/// `a/P b/P` (same path both sides) or, failing that, the first ` b/` split.
fn header_paths(rest: &str) -> Option<(String, String)> {
    if let Some(r) = rest.strip_prefix("a/")
        && r.len() >= 3
        && (r.len() - 3) % 2 == 0
    {
        let l = (r.len() - 3) / 2;
        if r.get(l..l + 3) == Some(" b/") && r.get(..l) == r.get(l + 3..) {
            return Some((r[..l].to_string(), r[..l].to_string()));
        }
    }
    let (a, b) = rest.split_once(" b/")?;
    Some((a.strip_prefix("a/")?.to_string(), b.to_string()))
}

fn finish(mut f: FileChange, files: &mut Vec<FileChange>) {
    if f.deleted
        && let Some(old) = f.old_path.take()
    {
        f.path = old;
    }
    if f.old_path.as_deref() == Some(f.path.as_str()) {
        f.old_path = None;
    }
    if !f.path.is_empty() {
        files.push(f);
    }
}

fn parse_diff(diff: &str) -> Vec<FileChange> {
    let mut files: Vec<FileChange> = Vec::new();
    let mut cur: Option<FileChange> = None;
    let mut in_hunk = false;
    let mut new_line = 0u32;
    let mut old_line = 0u32;
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(f) = cur.take() {
                finish(f, &mut files);
            }
            let mut f = FileChange::default();
            // Mode-only and binary changes have no `---`/`+++` lines: the header is all we get.
            if let Some((a, b)) = header_paths(rest) {
                f.old_path = Some(a);
                f.path = b;
            }
            cur = Some(f);
            in_hunk = false;
            continue;
        }
        let Some(file) = cur.as_mut() else { continue };
        if !in_hunk {
            if let Some(p) = line.strip_prefix("rename from ") {
                file.old_path = Some(p.to_string());
            } else if let Some(p) = line.strip_prefix("rename to ") {
                file.path = p.to_string();
            } else if line.starts_with("deleted file mode") {
                file.deleted = true;
            } else if let Some(p) = line.strip_prefix("--- ") {
                if let Some(p) = p.strip_prefix("a/") {
                    file.old_path = Some(p.trim_end_matches('\t').to_string());
                }
            } else if let Some(p) = line.strip_prefix("+++ ") {
                if p == "/dev/null" {
                    file.deleted = true;
                } else if let Some(p) = p.strip_prefix("b/") {
                    file.path = p.trim_end_matches('\t').to_string();
                }
            }
        }
        if let Some(rest) = line.strip_prefix("@@ ") {
            in_hunk = true;
            let (o, n) = parse_starts(rest).unwrap_or((1, 1));
            old_line = o;
            new_line = n;
        } else if in_hunk {
            if let Some(text) = line.strip_prefix('+') {
                file.added.push((new_line, text.to_string()));
                new_line += 1;
            } else if let Some(text) = line.strip_prefix('-') {
                file.removed.push((old_line, text.to_string()));
                old_line += 1;
            }
        }
    }
    if let Some(f) = cur {
        finish(f, &mut files);
    }
    files
}

/// `-a,b +c,d @@ ...` → `(a, c)`.
fn parse_starts(rest: &str) -> Option<(u32, u32)> {
    let start = |sigil: char| -> Option<u32> {
        let tok = rest.split_whitespace().find(|t| t.starts_with(sigil))?;
        tok[1..].split(',').next()?.parse().ok()
    };
    Some((start('-')?, start('+')?))
}
