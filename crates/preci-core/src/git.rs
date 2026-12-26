//! Git access by shelling out to `git`. No git library, so behavior matches what the user's
//! own `git` does (config, hooks-free plumbing, worktrees).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock, PoisonError};

use sha2::{Digest, Sha256};

use crate::proc::{Held, Input, NeverStarted, command, git_as_called};
use crate::retry::{PAUSE, again_unless};

/// Settings that keep `git commit`, `git fetch` and others from cleaning up the user's repo on the
/// side. That clean-up also forgets worktrees whose folder can't be seen right now.
pub const NO_UPKEEP: [&str; 4] = ["-c", "gc.auto=0", "-c", "maintenance.auto=false"];

/// Settings of a person that change what git prints or which files it names. preci reads the
/// output, so every call in a [`Repo`] turns them off. A diff that is read line by line needs
/// `--no-ext-diff` and `--no-textconv` as well, for which there is no setting.
pub const PLAIN_OUTPUT: [&str; 28] = [
    // A broken one makes git complain in calls that work. Not `false`: before git 2.36 the value is
    // the name of a program to start.
    "-c",
    "core.fsmonitor=",
    "-c",
    "core.quotepath=off",
    "-c",
    "color.ui=false",
    "-c",
    "color.diff=false",
    "-c",
    "color.status=false",
    "-c",
    "color.branch=false",
    "-c",
    "column.ui=never",
    "-c",
    "diff.noprefix=false",
    "-c",
    "diff.mnemonicPrefix=false",
    "-c",
    "diff.relative=false",
    "-c",
    "diff.submodule=short",
    "-c",
    "diff.ignoreSubmodules=none",
    "-c",
    "log.showSignature=false",
    "-c",
    "i18n.logOutputEncoding=UTF-8",
];

/// The names of changed files. The last option: `.gitmodules` can hide a submodule from a diff, and
/// wins over the setting in [`PLAIN_OUTPUT`].
const DIFF_NAMES: [&str; 5] = [
    "diff",
    "--raw",
    "--no-renames",
    "-z",
    "--ignore-submodules=none",
];

pub type Result<T> = std::result::Result<T, GitError>;

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error(
        "could not start `git` ({0}). Install git and make sure it is on your PATH, then run `git --version`."
    )]
    Spawn(#[from] std::io::Error),
    /// See [`crate::proc::Held`].
    #[error("{0}")]
    NeverStarted(String),
    /// Without a next step: whoever shows it knows a better one than to run git by hand.
    #[error("`git {args}` failed (exit {code}): {}", said(.stderr))]
    Failed {
        args: String,
        code: i32,
        stderr: String,
    },
    #[error(
        "`git {args}` printed text that is not UTF-8. Rename the odd file or branch, then run `git status`."
    )]
    NotUtf8 { args: String },
    /// git's `safe.directory` protection. `fix` is the command git itself suggests.
    #[error(
        "git refuses to use this repo, because another user owns the folder `{dir}`. If you trust it, run `{fix}`."
    )]
    NotTrusted { dir: String, fix: String },
    /// Only that program knows which files a commit would have.
    #[error(
        "git could not run the filter `{program}`, which `.gitattributes` asks for, so preci can't know what a commit would hold. Install that program, then run `git status`."
    )]
    Filter { program: String },
}

/// What git said in one line, each thing once. git often says the same thing several times, and what
/// it says about an object a second time is no news.
pub fn said(stderr: &str) -> String {
    let mut said: Vec<&str> = Vec::new();
    for line in stderr.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let id = line
            .split(|c: char| !c.is_ascii_hexdigit())
            .find(|word| word.len() >= 40);
        if !said
            .iter()
            .any(|before| before.contains(id.unwrap_or(line)))
        {
            said.push(line);
        }
    }
    match said.is_empty() {
        true => "it does not say why".to_string(),
        false => said.join("; ").trim_end_matches('.').to_string(),
    }
}

/// `text` as a sentence that ends with what to do next: `step`, unless it names a command itself.
pub fn with_next_step(text: &str, step: &str) -> String {
    let text = text.trim_end().trim_end_matches('.');
    let has_one = ["Run `", "run `"].iter().any(|run| text.contains(run));
    match has_one || text.ends_with('`') && text.contains(". ") {
        true => format!("{text}."),
        false => format!("{text}. {step}"),
    }
}

impl GitError {
    /// What went wrong in one line.
    pub fn in_short(&self) -> String {
        self.to_string().replace('\n', " ")
    }
}

/// The remote branches that this process has seen, by repo: see [`Repo::exact`].
static REMOTE_BRANCHES: Mutex<BTreeSet<(PathBuf, String)>> = Mutex::new(BTreeSet::new());

/// [`crate::retry::again`] for git. [`crate::proc::Held`] has started a frozen one twice already.
fn again_git<T>(read: impl FnMut() -> Result<T>) -> Result<T> {
    again_unless(|e| matches!(e, GitError::NeverStarted(_)), read)
}

/// A discovered repository: the working tree root and the shared `.git` directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    pub root: PathBuf,
    pub common_dir: PathBuf,
    /// Set when git cannot find the repo from `root` by itself, because it was named with
    /// `GIT_DIR` and `GIT_WORK_TREE` (or `git --git-dir=... --work-tree=...`).
    git_dir: Option<PathBuf>,
    /// See [`Repo::offline`].
    offline: bool,
    /// Where the index is, once git was asked: a `git` for each look at it is one too many.
    index: OnceLock<PathBuf>,
}

/// What [`Repo::objects`] finds for a name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    pub id: String,
    /// `commit`, `tree`, `blob` or `tag`.
    pub kind: String,
    pub content: Vec<u8>,
}

/// An entry of a commit's file list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub path: String,
    /// `100644`, `100755` for a file that may be run, `120000` for a link, `160000` for a submodule.
    pub mode: String,
    /// The blob id, or for a submodule the commit it is pinned to.
    pub id: String,
    pub submodule: bool,
}

/// In bytes. See [`Repo::files_id`].
pub const LARGE_FILE: u64 = 50 * 1024 * 1024;

/// See [`Repo::hidden_changes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HiddenChange {
    pub path: String,
    /// The file is missing, as those that a sparse checkout leaves out.
    pub not_here: bool,
    /// A submodule or a link: see [`Changed::folders`].
    pub folder: bool,
}

/// See [`Repo::changed`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changed {
    pub files: BTreeSet<String>,
    /// Those of `files` that can stand for a whole folder, because they are a submodule or a link,
    /// or were one before, or a repo that git doesn't track. git names them and not what changed
    /// under them.
    pub folders: BTreeSet<String>,
}

impl Changed {
    /// Take in what `git diff --raw -z` says.
    fn read(&mut self, raw: &str) {
        let mut fields = split_nul(raw);
        // `:<mode before> <mode after> <id> <id> <status>`, then the path.
        while let (Some(about), Some(path)) = (fields.next(), fields.next()) {
            let mut modes = about.trim_start_matches(':').split(' ').take(2);
            self.add(path, modes.any(is_folder));
        }
    }

    fn add(&mut self, path: &str, folder: bool) {
        self.files.insert(path.to_string());
        if folder {
            self.folders.insert(path.to_string());
        }
    }
}

/// Whether `text` is a full object id, as a server gives them.
pub fn is_object_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether git's mode is that of a submodule or a link.
fn is_folder(mode: &str) -> bool {
    matches!(mode, "160000" | "120000")
}

/// An entry of `git ls-files -v` for a file that git was told not to look at: a small letter for
/// "assume unchanged", `S` or `s` for "skip worktree".
fn hidden(entry: &str) -> Option<(char, &str)> {
    let (flag, rest) = entry.split_once(' ')?;
    let flag = flag.chars().next()?;
    (flag == 'S' || flag.is_ascii_lowercase()).then(|| (flag.to_ascii_uppercase(), rest))
}

/// A file or submodule in the index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tracked {
    pub path: String,
    /// See [`TreeEntry::mode`].
    pub mode: String,
    /// git was told not to look at the file (`skip-worktree`, also in a sparse checkout, or
    /// `assume-unchanged`), so it names no edit of it.
    pub hidden: bool,
}

struct Output {
    code: i32,
    stdout: Vec<u8>,
    stderr: String,
}

fn in_dir(mut git: Command, dir: &Path) -> Command {
    // preci looks while checks run, and one of them may want to write the index.
    git.arg("--no-optional-locks");
    git.arg("-C").arg(dir).args(PLAIN_OUTPUT);
    git
}

fn run(git: Command, args: &[&str]) -> Result<Output> {
    run_reading(git, args, Input::Nothing)
}

fn run_reading(mut git: Command, args: &[&str], input: Input<'_>) -> Result<Output> {
    let out = git
        .args(args)
        // Stable English messages: we match on a few of them below.
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .held_output(input)
        .map_err(
            |e| match e.get_ref().is_some_and(|e| e.is::<NeverStarted>()) {
                true => GitError::NeverStarted(e.to_string()),
                false => e.into(),
            },
        )?;
    Ok(Output {
        code: out.status.code().unwrap_or(-1),
        stdout: out.stdout,
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
    })
}

/// [`run`] with `stdin`. A git that is started again gets all of it again.
fn run_with(git: Command, args: &[&str], stdin: &str) -> Result<Output> {
    run_reading(git, args, Input::Bytes(stdin.as_bytes()))
}

fn failed(args: &[&str], out: &Output) -> GitError {
    if let Some(program) = broken_filter(&out.stderr) {
        return GitError::Filter { program };
    }
    GitError::Failed {
        args: args.join(" "),
        code: out.code,
        stderr: out.stderr.clone(),
    }
}

/// `error: external filter 'nbstripout' failed`, or for one that stays open
/// `error: initialization for subprocess 'git-lfs filter-process' failed`.
fn broken_filter(stderr: &str) -> Option<String> {
    stderr.lines().find_map(|line| {
        let starts = [
            "error: external filter '",
            "error: initialization for subprocess '",
        ];
        let rest = starts.iter().find_map(|start| line.strip_prefix(start))?;
        Some(rest.rsplit_once('\'')?.0.to_string())
    })
}

/// The commit or the files that `git rev-parse --verify` found. Its full id is the whole answer, so a
/// complaint next to it is about something else, unless git left a ref out. Without an id a complaint
/// says that nobody knows.
fn id_in(args: &[&str], out: &Output) -> Result<Option<String>> {
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let left_out = out
        .stderr
        .lines()
        .any(|l| l.starts_with("warning: ignoring "));
    if out.code == 0 && is_object_id(&id) && !left_out {
        return Ok(Some(id));
    }
    match has_answer(args, out)? {
        // It never ends with 0 and without an id.
        true => Err(failed(args, out)),
        false => Ok(None),
    }
}

/// Whether git has an answer, for a question asked with `--quiet`: it says "there is none" with
/// exit code 1 and no complaint. Whatever else goes wrong says nothing about the question.
fn has_answer(args: &[&str], out: &Output) -> Result<bool> {
    match out.code {
        0 | 1 if !complains(&out.stderr) => Ok(out.code == 0),
        _ => Err(failed(args, out)),
    }
}

/// The `wanted` answers of `cat-file --batch`. git 2.46 calls an object "missing" that it
/// could not open, with exit code 0, and only its complaint tells the two apart.
fn objects_in(args: &[&str], out: &Output, wanted: usize) -> Result<Vec<Option<Object>>> {
    let mut rest = out.stdout.as_slice();
    let mut found = Vec::new();
    for _ in 0..wanted {
        let Some(end) = rest.iter().position(|b| *b == b'\n') else {
            return Err(failed(args, out));
        };
        let head = String::from_utf8_lossy(&rest[..end]).into_owned();
        rest = &rest[end + 1..];
        // `<id> <kind> <size>`, else the name and what is wrong with it.
        let mut parts = head.split(' ');
        let (id, kind, size) = (parts.next(), parts.next(), parts.next());
        let size = size.and_then(|size| size.parse::<usize>().ok());
        let (Some(id), Some(kind), Some(size), None) = (id, kind, size, parts.next()) else {
            if complains(&out.stderr) {
                return Err(failed(args, out));
            }
            found.push(None);
            continue;
        };
        if rest.len() < size + 1 {
            return Err(failed(args, out));
        }
        found.push(Some(Object {
            id: id.to_string(),
            kind: kind.to_string(),
            content: rest[..size].to_vec(),
        }));
        rest = &rest[size + 1..];
    }
    Ok(found)
}

/// What git printed. An exit code of 0 is not enough: `for-each-ref` ends with it after a ref that it
/// could not read, and only warns that it left the ref out.
fn worked(args: &[&str], out: Output) -> Result<String> {
    match out.code {
        0 if !complains(&out.stderr) => text(args, out.stdout),
        _ => Err(failed(args, &out)),
    }
}

/// Other lines come from `GIT_TRACE`, or are about something else.
fn complains(stderr: &str) -> bool {
    // git says these next to every answer, and answers without the file: the first only saves time, and
    // an object that is missing with the other gets a complaint of its own.
    let is_about_a_helper = |line: &str| {
        line.starts_with("error: commit-graph ")
            || line.starts_with("error: unable to normalize alternate object path: ")
            || (line.starts_with("error: object directory ")
                && line.ends_with("check .git/objects/info/alternates"))
    };
    let is_one = |line: &str| {
        let starts = ["fatal: ", "error: ", "warning: ignoring "];
        starts.iter().any(|start| line.starts_with(start)) && !is_about_a_helper(line)
    };
    stderr.lines().any(is_one)
}

fn text(args: &[&str], bytes: Vec<u8>) -> Result<String> {
    String::from_utf8(bytes).map_err(|_| GitError::NotUtf8 {
        args: args.join(" "),
    })
}

fn split_nul(s: &str) -> impl Iterator<Item = &str> {
    s.split('\0').filter(|p| !p.is_empty())
}

/// The refusal of `safe.directory`, with the command git prints for it.
fn not_trusted(stderr: &str) -> Option<GitError> {
    let (_, rest) = stderr.split_once("detected dubious ownership in repository at '")?;
    let dir = rest.split('\'').next()?.to_string();
    let fix = stderr
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("git config "))
        .map_or_else(
            || format!("git config --global --add safe.directory '{dir}'"),
            str::to_string,
        );
    Some(GitError::NotTrusted { dir, fix })
}

/// The repo that `git` finds, and its own git folder (a linked worktree has one of its own).
fn find(git: impl Fn() -> Command, start: &Path) -> Result<Option<(Repo, PathBuf)>> {
    let found = find_once(&git, start);
    match found {
        // This won't change by itself, and a git that never started was tried twice already.
        Err(GitError::NotTrusted { .. } | GitError::NeverStarted(_)) | Ok(_) => found,
        Err(_) => {
            std::thread::sleep(PAUSE);
            find_once(&git, start)
        }
    }
}

fn find_once(git: &dyn Fn() -> Command, start: &Path) -> Result<Option<(Repo, PathBuf)>> {
    // Not `--path-format=absolute`: git before 2.31 prints an option back that it doesn't know.
    let args = [
        "rev-parse",
        "--show-toplevel",
        "--absolute-git-dir",
        "--git-common-dir",
    ];
    let out = run(git(), &args)?;
    if out.code != 0 {
        // A bare repo has no files to work with, and neither has the inside of a git folder.
        let about = run(
            git(),
            &["rev-parse", "--is-bare-repository", "--is-inside-git-dir"],
        )?;
        if about.code == 0 && about.stdout.windows(4).any(|word| word == b"true") {
            return Ok(None);
        }
        // git says the same when it can't read the `HEAD` of a repo that is there.
        if out.stderr.contains("not a git repository") && !has_git_folder(start) {
            return Ok(None);
        }
        return Err(not_trusted(&out.stderr).unwrap_or_else(|| failed(&args, &out)));
    }
    let stdout = text(&args, out.stdout.clone())?;
    let mut lines = stdout.lines().map(PathBuf::from);
    let (Some(root), Some(git_dir), Some(common)) = (lines.next(), lines.next(), lines.next())
    else {
        return Err(failed(&args, &out));
    };
    let common_dir = absolute(common, start, &git_dir)?;
    let repo = Repo {
        root,
        common_dir,
        git_dir: None,
        offline: false,
        index: OnceLock::new(),
    };
    Ok(Some((repo, git_dir)))
}

/// The folder `common`, as git printed it when it was asked in `start`: a relative one is relative to
/// that. Mostly it is `git_dir`, and then it is written the same way.
fn absolute(common: PathBuf, start: &Path, git_dir: &Path) -> Result<PathBuf> {
    if common.is_absolute() {
        return Ok(common);
    }
    let real = start.join(&common).canonicalize()?;
    if git_dir.canonicalize().is_ok_and(|dir| dir == real) {
        return Ok(git_dir.to_path_buf());
    }
    // As git writes it.
    let text = real.to_string_lossy();
    Ok(match text.strip_prefix(r"\\?\") {
        Some(text) => match text.strip_prefix(r"UNC\") {
            Some(share) => format!("//{}", share.replace('\\', "/")).into(),
            None => text.replace('\\', "/").into(),
        },
        None => real,
    })
}

/// Whether `start`, or a folder above it where git looks too, has a `.git`, or `GIT_DIR` names a
/// folder that is there.
fn has_git_folder(start: &Path) -> bool {
    let start = std::path::absolute(start).unwrap_or_else(|_| start.to_path_buf());
    if let Some(dir) = std::env::var_os("GIT_DIR").filter(|dir| !dir.is_empty())
        && start.join(dir).exists()
    {
        return true;
    }
    let ceilings = std::env::var_os("GIT_CEILING_DIRECTORIES").unwrap_or_default();
    let ceilings: Vec<PathBuf> = std::env::split_paths(&ceilings).collect();
    start
        .ancestors()
        .take_while(|dir| *dir == start || !ceilings.iter().any(|ceiling| ceiling == dir))
        .take_while(|dir| same_disk(dir, &start))
        .any(|dir| dir.join(".git").symlink_metadata().is_ok())
}

/// Whether git can look everywhere for `id` that belongs to the folder `objects`, also in those that
/// its `info/alternates` names, up to `depth` folders on, as git does. A folder that is gone has
/// nothing that git could send.
fn packs_can_be_read(objects: &Path, id: &str, depth: u8) -> bool {
    let list = |dir: PathBuf| match std::fs::read_dir(dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => Some(vec![]),
        read => read.ok()?.map(|entry| Some(entry.ok()?.path())).collect(),
    };
    let (Some(packs), Some(_)) = (
        list(objects.join("pack")),
        list(objects.join(id.get(..2).unwrap_or_default())),
    ) else {
        return false;
    };
    if packs.iter().any(|pack| std::fs::File::open(pack).is_err()) {
        return false;
    }
    let others = match std::fs::read_to_string(objects.join("info/alternates")) {
        Ok(text) => text,
        Err(e) => return e.kind() == ErrorKind::NotFound,
    };
    let mut others = others
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'));
    // git takes a name in quotes apart, and preci doesn't.
    let plain = |other: &str| depth > 0 && !other.starts_with('"');
    others.all(|other| plain(other) && packs_can_be_read(&objects.join(other), id, depth - 1))
}

/// git doesn't look for a repo on another disk than the one it starts on.
#[cfg(unix)]
fn same_disk(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let disk = |path: &Path| std::fs::metadata(path).map(|about| about.dev()).ok();
    disk(a) == disk(b)
}

#[cfg(not(unix))]
fn same_disk(_: &Path, _: &Path) -> bool {
    true
}

impl Repo {
    /// Find the repo containing `start`, or the one that `GIT_DIR` and `GIT_WORK_TREE` name: git
    /// sets them for its hooks, and a caller may have. `Ok(None)` when there is none, or when it
    /// is bare, which has no working tree.
    pub fn discover(start: &Path) -> Result<Option<Repo>> {
        let set = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty());
        if !["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR"]
            .into_iter()
            .any(set)
        {
            return Ok(find(|| in_dir(command("git"), start), start)?.map(|(repo, _)| repo));
        }
        let Some((named, git_dir)) = find(|| in_dir(git_as_called(), start), start)? else {
            return Ok(None);
        };
        // Usually the variables name the repo git would find anyway. Then nothing is special about
        // it. With `GIT_DIR` alone git takes any folder for the root of the working tree, so a
        // subfolder of the repo is not believed.
        if let Ok(Some((plain, plain_dir))) =
            find(|| in_dir(command("git"), &named.root), &named.root)
            && plain_dir == git_dir
            && (plain.root == named.root || !set("GIT_WORK_TREE"))
        {
            return Ok(Some(plain));
        }
        Ok(Some(Repo {
            git_dir: Some(git_dir),
            ..named
        }))
    }

    /// `git` in this repo, without the caller's variables. Every git call of preci starts here.
    pub fn command(&self) -> Command {
        let mut git = in_dir(command("git"), &self.root);
        git.args(NO_UPKEEP);
        if self.offline {
            // The first needs git 2.45. The second makes an older one fail instead of asking anyone.
            git.env("GIT_NO_LAZY_FETCH", "1")
                .env("GIT_ALLOW_PROTOCOL", "none");
        }
        if let Some(dir) = &self.git_dir {
            git.arg("--git-dir").arg(dir);
            git.arg("--work-tree").arg(&self.root);
        }
        git
    }

    /// The same repo for reading only what is on this computer. In a clone without all files git
    /// would otherwise fetch a missing one on its own, for as long as it takes and with a question
    /// for a password.
    pub fn offline(&self) -> Repo {
        Repo {
            offline: true,
            ..self.clone()
        }
    }

    /// What each of `names` stands for, such as `<commit>:<path>`, from one git. `None` for one that
    /// is not there, and also for one that a clone without all files lacks.
    pub fn objects(&self, names: &[&str]) -> Result<Vec<Option<Object>>> {
        let args = ["cat-file", "--batch"];
        let names_in = names.join("\n") + "\n";
        again_git(|| {
            let out = run_with(self.command(), &args, &names_in)?;
            objects_in(&args, &out, names.len())
        })
    }

    /// Whether the commit `rev` has the file `path`, also when its text is not here. An error when
    /// the list of files isn't here either.
    pub fn has_file(&self, rev: &str, path: &str) -> Result<bool> {
        Ok(!self.git_ok(&["ls-tree", "-z", rev, "--", path])?.is_empty())
    }

    /// The checkout that `git worktree add` made of this repo in `root`. It has a git folder and an
    /// index of its own, which git finds from there, also when this repo was named with `GIT_DIR`.
    pub fn linked_worktree(&self, root: PathBuf) -> Repo {
        Repo {
            root,
            common_dir: self.common_dir.clone(),
            git_dir: None,
            offline: self.offline,
            index: OnceLock::new(),
        }
    }

    /// Make `cmd`, another preci started in `root`, find this same repo.
    pub fn hand_over(&self, cmd: &mut Command) {
        if let Some(dir) = &self.git_dir {
            cmd.env("GIT_DIR", dir).env("GIT_WORK_TREE", &self.root);
        }
    }

    fn git(&self, args: &[&str]) -> Result<Output> {
        run(self.command(), args)
    }

    /// Ask git, and once more when `answer` finds none in what it said. See [`again`].
    fn ask<T>(&self, args: &[&str], answer: impl Fn(Output) -> Result<T>) -> Result<T> {
        again_git(|| answer(self.git(args)?))
    }

    /// What git prints. A complaint is an error, also with exit code 0.
    pub fn git_ok(&self, args: &[&str]) -> Result<String> {
        self.ask(args, |out| worked(args, out))
    }

    /// [`Repo::git_ok`] for a question that can have the answer "there is none".
    pub fn git_if_any(&self, args: &[&str]) -> Result<Option<String>> {
        self.ask(args, |out| match has_answer(args, &out)? {
            true => Ok(Some(text(args, out.stdout)?.trim().to_string())),
            false => Ok(None),
        })
    }

    /// The full id that `rev` stands for.
    fn id_if_any(&self, rev: &str) -> Result<Option<String>> {
        let args = ["rev-parse", "--verify", "--quiet", rev];
        self.ask(&args, |out| id_in(&args, &out))
    }

    /// Whether `name`, as a server sent it, is a branch's full name by git's own rules. Anything
    /// else must not become part of a refspec, where `a:b` writes the ref `b`.
    pub fn is_branch_ref(&self, name: &str) -> bool {
        name.starts_with("refs/heads/")
            && self
                .git(&["check-ref-format", name])
                .is_ok_and(|out| out.code == 0)
    }

    /// Whether git knows the file at `path`, relative to the root, or files below it.
    pub fn knows(&self, path: &str) -> Result<bool> {
        // Where the file system doesn't tell `A` from `a`, neither may this.
        let magic = if cfg!(any(windows, target_os = "macos")) {
            ":(literal,icase)"
        } else {
            ":(literal)"
        };
        let spec = format!("{magic}{path}");
        Ok(!self.git_ok(&["ls-files", "-z", "--", &spec])?.is_empty())
    }

    /// The commit id `HEAD` points at. Errors in a repo with no commits yet.
    pub fn head(&self) -> Result<String> {
        let args = ["rev-parse", "--verify", "HEAD"];
        let id = self.ask(&args, |out| id_in(&args, &out).map(|id| id.ok_or(out)))?;
        id.map_err(|out| failed(&args, &out))
    }

    /// A setting of git. `Ok(None)` when it is not set, or empty.
    pub fn setting(&self, name: &str) -> Result<Option<String>> {
        let value = self.git_if_any(&["config", "--get", name])?;
        Ok(value.filter(|value| !value.is_empty()))
    }

    /// The commit id `HEAD` points at. `Ok(None)` in a repo with no commits yet.
    pub fn head_if_any(&self) -> Result<Option<String>> {
        let head = self.id_if_any("HEAD")?;
        if head.is_some() {
            return Ok(head);
        }
        // git gives the same silent answer when the file of the branch is damaged.
        if let Some(branch) = self.current_branch()? {
            let branch = format!("refs/heads/{branch}");
            if self.is_branch(&branch)? {
                return self.commit_of(&branch);
            }
        }
        Ok(None)
    }

    /// The branch to compare against, as a name usable with `merge_base` and `changed_files`.
    /// In order: what `origin/HEAD` names, `origin/main` or `origin/master` (a pushed repo often
    /// has no `origin/HEAD`), the remote branch that the local `main` or `master` follows, that
    /// local branch, `None`. A remote name that does not resolve to a commit is skipped, but one of
    /// the branches that is there and can't be read is an error.
    pub fn default_branch(&self) -> Result<Option<String>> {
        let args = ["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"];
        if let Some(full) = self.git_if_any(&args)?
            && let Some(name) = full.strip_prefix("refs/remotes/")
            && self.is_branch(&full)?
        {
            let name = name.to_string();
            self.keep_remote_branch(full);
            return Ok(Some(name));
        }
        for candidate in ["main", "master"] {
            let full = format!("refs/remotes/origin/{candidate}");
            if self.is_branch(&full)? {
                self.keep_remote_branch(full);
                return Ok(Some(format!("origin/{candidate}")));
            }
        }
        for candidate in ["main", "master"] {
            let refname = format!("refs/heads/{candidate}");
            if self.is_branch(&refname)? {
                let upstream = self.remote_upstream(&refname)?;
                return Ok(Some(upstream.unwrap_or_else(|| candidate.to_string())));
            }
        }
        Ok(None)
    }

    /// The remote branch that the local branch `refname` follows, such as `company/main`, when
    /// it has been fetched.
    fn remote_upstream(&self, refname: &str) -> Result<Option<String>> {
        let full = self.git_ok(&["for-each-ref", "--format=%(upstream)", refname])?;
        let full = full.trim().to_string();
        match full.strip_prefix("refs/remotes/") {
            Some(name) if self.is_branch(&full)? => {
                let name = name.to_string();
                self.keep_remote_branch(full);
                Ok(Some(name))
            }
            _ => Ok(None),
        }
    }

    /// The branch that is checked out, without `refs/heads/`. `None` when `HEAD` is detached.
    pub fn current_branch(&self) -> Result<Option<String>> {
        let full = self.git_if_any(&["symbolic-ref", "--quiet", "HEAD"])?;
        Ok(full.and_then(|full| Some(full.strip_prefix("refs/heads/")?.to_string())))
    }

    /// `rev` in full when it is the short name of a remote's branch: a tag or a local branch called
    /// `origin/main` would take its place otherwise.
    pub fn exact(&self, rev: &str) -> Result<String> {
        if !rev.contains('/') || rev.starts_with("refs/") {
            return Ok(rev.to_string());
        }
        let full = format!("refs/remotes/{rev}");
        if self.is_remote_branch(&full) {
            return Ok(full);
        }
        let args = ["show-ref", "--verify", "--quiet", &full];
        if !self.ask(&args, |out| has_answer(&args, &out))? {
            return Ok(rev.to_string());
        }
        self.keep_remote_branch(full.clone());
        Ok(full)
    }

    fn is_remote_branch(&self, full: &str) -> bool {
        let seen = REMOTE_BRANCHES
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        seen.contains(&(self.common_dir.clone(), full.to_string()))
    }

    /// `full` exists, so the next [`Repo::exact`] doesn't have to ask git.
    fn keep_remote_branch(&self, full: String) {
        let mut seen = REMOTE_BRANCHES
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        seen.insert((self.common_dir.clone(), full));
    }

    fn resolves_to_commit(&self, name: &str) -> Result<bool> {
        Ok(self.commit_of(name)?.is_some())
    }

    /// Whether the branch `refname` is there. An error when it is, but its commit can't be read.
    fn is_branch(&self, refname: &str) -> Result<bool> {
        if self.resolves_to_commit(refname)? {
            return Ok(true);
        }
        // git gives the same silent answer for a branch whose commit is missing.
        let named = self.git_ok(&["for-each-ref", "--format=%(refname)", refname])?;
        // The pattern also finds `main/x`.
        if !named.lines().any(|name| name == refname) {
            return Ok(false);
        }
        // Fails when the commit can't be read, and git says why. Else the branch was locked a moment ago.
        self.git_ok(&["cat-file", "-e", &format!("{refname}^{{commit}}")])?;
        Ok(true)
    }

    /// The address that a push to `remote` goes to, after `insteadOf`.
    pub fn push_url(&self, remote: &str) -> Result<String> {
        let url = self.git_ok(&["remote", "get-url", "--push", remote])?;
        Ok(url.lines().next().unwrap_or_default().trim().to_string())
    }

    /// The commit `rev` names, looking through annotated tags. `Ok(None)` when it names none.
    pub fn commit_of(&self, rev: &str) -> Result<Option<String>> {
        self.object_of(rev, "commit")
    }

    /// The id of the files `rev` holds. Two commits with the same tree have the same files.
    pub fn tree_of(&self, rev: &str) -> Result<Option<String>> {
        self.object_of(rev, "tree")
    }

    fn object_of(&self, rev: &str, kind: &str) -> Result<Option<String>> {
        let rev = self.exact(rev)?;
        let spec = format!("{rev}^{{{kind}}}");
        let found = self.id_if_any(&spec);
        // `HEAD:file` is there, but it is no commit.
        if found.is_err()
            && let Ok(there) = self.git_ok(&["cat-file", "-t", &format!("{rev}^{{}}")])
            && (there.trim() == "blob" || (there.trim() == "tree" && kind == "commit"))
        {
            return Ok(None);
        }
        found
    }

    /// Whether the object `id` is surely not in this repo. git says the same about one whose pack it
    /// can't open, so that counts only when every pack can be read.
    pub fn surely_lacks(&self, id: &str) -> Result<bool> {
        let args = ["cat-file", "-e", id];
        self.ask(&args, |out| {
            if out.code != 1 || !out.stdout.is_empty() || complains(&out.stderr) {
                return Ok(false);
            }
            Ok(packs_can_be_read(&self.common_dir.join("objects"), id, 5))
        })
    }

    /// The files that differ from `HEAD`, also staged ones, and the new ones that git doesn't ignore.
    /// A new folder is named once, with a `/` at its end.
    pub fn not_committed(&self) -> Result<Vec<String>> {
        let out = self.git_ok(&[
            "-c",
            "core.fsmonitor=",
            "status",
            "--porcelain",
            "--no-renames",
            "--ignore-submodules=none",
            "--untracked-files=normal",
            "-z",
        ])?;
        // `XY <path>`
        Ok(split_nul(&out)
            .filter_map(|e| e.get(3..).map(str::to_string))
            .collect())
    }

    /// The tree id that the files would have in a commit made of all of them as they are now:
    /// edited, staged, deleted and new ones, without those that git ignores. When all of it is
    /// committed, it is [`Repo::tree_of`] `HEAD`. What no commit of this repo can hold adds a `+` and
    /// a hash: edits and new files in a submodule, and a repo without commits in a folder. New and
    /// edited files over [`LARGE_FILE`] do that, too, until they are committed.
    ///
    /// Works on a copy of the index and writes its objects to a temporary folder, so nothing in the
    /// repo changes.
    pub fn files_id(&self) -> Result<String> {
        again_git(|| self.files_id_now())
    }

    fn files_id_now(&self) -> Result<String> {
        let path_of = |what: &str| -> Result<PathBuf> {
            let out = self.git_ok(&["rev-parse", "--git-path", what])?;
            // A relative answer is one from `root`.
            Ok(self.root.join(out.trim_end_matches(['\r', '\n'])))
        };
        let place = tempfile::tempdir()?;
        let (index, objects) = (place.path().join("index"), place.path().join("objects"));
        std::fs::create_dir(&objects)?;
        let real = path_of("objects")?.to_string_lossy().replace('\\', "/");
        let ask = |args: &[&str]| -> Result<String> {
            let mut git = self.command();
            git.args([
                "-c",
                "core.fsmonitor=",
                "-c",
                "core.splitIndex=false",
                "-c",
                "core.untrackedCache=false",
                "-c",
                "core.safecrlf=false",
                "-c",
                "advice.addEmbeddedRepo=false",
                "-c",
                "core.sparseCheckout=false",
            ])
            .env("GIT_INDEX_FILE", &index)
            .env("GIT_OBJECT_DIRECTORY", &objects)
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &real);
            worked(args, run(git, args)?)
        };
        // The copy knows which files are as they were, so git reads only the others. In a fresh
        // index it would read them all.
        if self.index_path()?.exists() {
            self.index_that_hides_nothing(&index, true)?;
        } else if self.resolves_to_commit("HEAD")? {
            ask(&["read-tree", "HEAD"])?;
        }
        // git would copy all of a large file, for each run and each question of the Stop hook. These
        // count by size and time instead.
        let differ = ask(&[
            "ls-files",
            "--modified",
            "--others",
            "--exclude-standard",
            "-z",
        ])?;
        let mut large: BTreeMap<&str, String> = BTreeMap::new();
        for path in split_nul(&differ) {
            if let Ok(about) = std::fs::symlink_metadata(self.root.join(path))
                && about.is_file()
                && about.len() > LARGE_FILE
            {
                large.insert(path, format!("{} {:?}", about.len(), about.modified().ok()));
            }
        }
        let mut empty_repos: Vec<String> = Vec::new();
        while let Err(e) = {
            let without: Vec<String> = empty_repos
                .iter()
                .map(String::as_str)
                .chain(large.keys().copied())
                .map(|path| format!(":(exclude,top,literal){path}"))
                .collect();
            let mut args = vec!["add", "--all", "--", "."];
            args.extend(without.iter().map(String::as_str));
            ask(&args)
        } {
            // `error: 'inner/' does not have a commit checked out`
            let path = match &e {
                GitError::Failed { stderr, .. } => stderr.lines().find_map(|line| {
                    let line = line.strip_suffix("' does not have a commit checked out")?;
                    Some(line.split_once('\'')?.1.trim_end_matches('/').to_string())
                }),
                _ => None,
            };
            match path.filter(|path| !empty_repos.contains(path)) {
                Some(path) => empty_repos.push(path),
                None => return Err(e),
            }
        }
        let mut id = ask(&["write-tree"])?.trim().to_string();
        let mut edits = Sha256::new();
        let mut edited = false;
        let mut add = |path: &str, state: &str| {
            edited = true;
            for text in [path, state] {
                edits.update(text);
                edits.update([0]);
            }
        };
        for entry in split_nul(&ask(&["ls-files", "--stage", "-z"])?) {
            let Some((about, path)) = entry
                .strip_prefix("160000 ")
                .and_then(|e| e.split_once('\t'))
            else {
                continue;
            };
            // `git add` leaves out one that `.gitmodules` says to ignore.
            if let Some(state) = self.submodule_state(path)?
                && about.split(' ').next() != Some(&state)
            {
                add(path, &state);
            }
        }
        for (path, about) in &large {
            add(path, about);
        }
        for path in &empty_repos {
            let dir = self.root.join(path);
            if let Some((inner, _)) = find(|| in_dir(command("git"), &dir), &dir)? {
                add(path, &inner.files_id()?);
            }
        }
        if edited {
            id.push('+');
            id.push_str(&hex::encode(edits.finalize()));
        }
        Ok(id)
    }

    fn index_path(&self) -> Result<PathBuf> {
        if let Some(path) = self.index.get() {
            return Ok(path.clone());
        }
        let path = self.git_ok(&["rev-parse", "--git-path", "index"])?;
        // A relative answer is one from `root`.
        let path = self.root.join(path.trim_end_matches(['\r', '\n']));
        Ok(self.index.get_or_init(|| path).clone())
    }

    /// Copy the index to `to`. `Ok(false)` when there is none yet.
    fn copy_index(&self, to: &Path) -> Result<bool> {
        let index = self.index_path()?;
        match std::fs::copy(&index, to) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        // git reads a file again that is as new as the index. With a newer time on the copy it would
        // trust an entry for a file that was edited right after `git add`.
        let time = std::fs::metadata(&index)?.modified()?;
        let copy = std::fs::File::options().write(true).open(to)?;
        copy.set_modified(time)?;
        Ok(true)
    }

    /// What `git <args>` prints about the working copy, for a `git diff` that names files. git notes
    /// in the index which of them only have a new time, and its lock would make a `git add` fail that
    /// runs right now. Told not to, it names those files as changed. So it gets a copy.
    pub fn look(&self, args: &[&str]) -> Result<Vec<u8>> {
        again_git(|| {
            let place = tempfile::tempdir()?;
            let index = place.path().join("index");
            self.copy_index(&index)?;
            self.look_with(&index, args)
        })
    }

    fn look_with(&self, index: &Path, args: &[&str]) -> Result<Vec<u8>> {
        let mut git = self.command();
        git.args(["-c", "core.splitIndex=false"])
            .env("GIT_INDEX_FILE", index);
        let out = run(git, args)?;
        match out.code == 0 && !complains(&out.stderr) {
            true => Ok(out.stdout),
            false => Err(failed(args, &out)),
        }
    }

    /// Where the lines of `files` were in the commit `from`, for the files as they are now. All of
    /// `files` have to be files there.
    pub fn moved_lines(
        &self,
        from: &str,
        files: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, Moved>> {
        let mut moved = BTreeMap::new();
        for file in files {
            // As a checkout would write it, which is what a tool reads there.
            let spec = format!("{from}:{file}");
            let args = ["cat-file", "--filters", &spec];
            let out = self.git(&args)?;
            if out.code != 0 || complains(&out.stderr) {
                return Err(failed(&args, &out));
            }
            let now = std::fs::read(self.root.join(file))?;
            moved.insert(
                file.clone(),
                compare_lines(&out.stdout, &now, DIFF_ALGORITHM)?,
            );
        }
        Ok(moved)
    }

    /// The files that are the same as a file of the commit `from` under a new name, to the byte:
    /// new name to old name.
    pub fn renamed(&self, from: &str) -> Result<BTreeMap<String, String>> {
        let out = self.look(&[
            "diff",
            "--name-status",
            "--no-ext-diff",
            "--find-renames=100%",
            "--diff-filter=R",
            "--ignore-submodules=none",
            "-l0",
            "-z",
            from,
        ])?;
        let out = text(&["diff", "--name-status"], out)?;
        let mut fields = split_nul(&out);
        let mut renamed = BTreeMap::new();
        // `R100`, the old name, the new one.
        while let (Some(_), Some(old), Some(new)) = (fields.next(), fields.next(), fields.next()) {
            renamed.insert(new.to_string(), old.to_string());
        }
        Ok(renamed)
    }

    /// Write a copy of the index to `to`, without the marks that tell git not to look at a file
    /// (`git update-index --skip-worktree` and `--assume-unchanged`). The times in it stay, so git
    /// still reads only the files that were touched. Returns whether there was such a mark.
    ///
    /// A sparse checkout marks the files that it leaves out. Those count as deleted only with
    /// `also_missing`.
    pub fn index_that_hides_nothing(&self, to: &Path, also_missing: bool) -> Result<bool> {
        again_git(|| self.unhidden_index(to, also_missing))
    }

    fn unhidden_index(&self, to: &Path, also_missing: bool) -> Result<bool> {
        if !self.copy_index(to)? {
            return Ok(false);
        }
        let (mut skipped, mut assumed) = (String::new(), String::new());
        let listed = self.git_ok(&["ls-files", "-v", "-z"])?;
        // `<letter> <path>`: `S` for skip-worktree, a small letter for assume-unchanged, `s` for both.
        for (mark, path) in split_nul(&listed).filter_map(|e| e.split_once(' ')) {
            let skip = mark.eq_ignore_ascii_case("s");
            if skip && !also_missing && self.root.join(path).symlink_metadata().is_err() {
                continue;
            }
            for (is_set, paths) in [
                (skip, &mut skipped),
                (
                    mark.starts_with(|c: char| c.is_ascii_lowercase()),
                    &mut assumed,
                ),
            ] {
                if is_set {
                    paths.push_str(path);
                    paths.push('\0');
                }
            }
        }
        for (flag, paths) in [
            ("--no-skip-worktree", &skipped),
            ("--no-assume-unchanged", &assumed),
        ] {
            if !paths.is_empty() {
                let mut git = self.command();
                git.args([
                    "-c",
                    "core.sparseCheckout=false",
                    "-c",
                    "core.splitIndex=false",
                ])
                .env("GIT_INDEX_FILE", to);
                let args = ["update-index", flag, "-z", "--stdin"];
                let out = run_with(git, &args, paths)?;
                if out.code != 0 {
                    return Err(failed(&args, &out));
                }
            }
        }
        Ok(!(skipped.is_empty() && assumed.is_empty()))
    }

    /// The best common ancestor of `HEAD` and `other`. `Ok(None)` when the histories are
    /// unrelated; an error when `other` does not exist.
    pub fn merge_base(&self, other: &str) -> Result<Option<String>> {
        let other = self.exact(other)?;
        self.git_if_any(&["merge-base", "HEAD", &other])
    }

    /// Whether `old` is part of the history of `new`, or the same commit.
    pub fn is_ancestor(&self, old: &str, new: &str) -> Result<bool> {
        let (old, new) = (self.exact(old)?, self.exact(new)?);
        let args = ["merge-base", "--is-ancestor", &old, &new];
        self.ask(&args, |out| has_answer(&args, &out))
    }

    /// The contents of `path` at `rev`. `Ok(None)` when the file does not exist at that rev.
    pub fn show(&self, rev: &str, path: &str) -> Result<Option<String>> {
        let Some((_, id)) = self.entry_at(rev, path)? else {
            return Ok(None);
        };
        self.git_ok(&["cat-file", "blob", &id]).map(Some)
    }

    /// [`Repo::show`] for a file that need not be text, with what is not UTF-8 replaced. A folder
    /// or a submodule at `path` is no file.
    pub fn show_lossy(&self, rev: &str, path: &str) -> Result<Option<String>> {
        let Some((kind, id)) = self.entry_at(rev, path)? else {
            return Ok(None);
        };
        if kind != "blob" {
            return Ok(None);
        }
        let args = ["cat-file", "blob", &id];
        self.ask(&args, |out| match out.code {
            0 if !complains(&out.stderr) => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
            _ => Err(failed(&args, &out)),
        })
        .map(Some)
    }

    /// The type and the id that `rev` has for `path`.
    fn entry_at(&self, rev: &str, path: &str) -> Result<Option<(String, String)>> {
        // `git show <rev>:<path>` says that the file isn't there also when it can't read the list of
        // files. This says nothing then, and ends with 0 only when it could.
        let rev = self.exact(rev)?;
        let listed = self.git_ok(&["ls-tree", "-z", "--full-tree", &rev, "--", path])?;
        // `<mode> <type> <id>\t<path>`
        let Some((about, _)) = listed.split_once('\t') else {
            return Ok(None);
        };
        let mut words = about.split(' ').skip(1).map(str::to_string);
        Ok(words.next().zip(words.next()))
    }

    /// Files changed relative to `base`: committed since the merge-base with `base`, plus staged,
    /// unstaged and untracked. Paths are repo-relative with `/` separators, sorted, without
    /// duplicates. Renames appear as a delete plus an add.
    pub fn changed_files(&self, base: &str) -> Result<Vec<String>> {
        Ok(self.changed(base)?.files.into_iter().collect())
    }

    /// The same between two commits, without what isn't committed.
    pub fn changed_between(&self, base: &str, head: &str) -> Result<Changed> {
        let mut changed = Changed::default();
        changed.read(&self.git_ok(&[&DIFF_NAMES[..], &[base, head, "--"]].concat())?);
        Ok(changed)
    }

    /// [`Repo::changed_files`], and which of them stand for more files than git names.
    pub fn changed(&self, base: &str) -> Result<Changed> {
        let from = match self.merge_base(base)? {
            Some(from) => from,
            None => self.exact(base)?,
        };
        let mut changed = Changed::default();
        let diffs: [Vec<&str>; 2] = [
            [&DIFF_NAMES[..], &[&from, "HEAD"]].concat(),
            [&DIFF_NAMES[..], &["--cached"]].concat(),
        ];
        for args in &diffs {
            changed.read(&self.git_ok(args)?);
        }
        changed.read(&text(&DIFF_NAMES, self.look(&DIFF_NAMES)?)?);
        let new = self.git_ok(&["ls-files", "--others", "--exclude-standard", "-z"])?;
        for path in split_nul(&new) {
            // `inner/`: a repo in a folder that git doesn't track.
            changed.add(path, path.ends_with('/') || self.is_link(path));
        }
        for file in self.hidden_changes()?.into_iter().filter(|f| !f.not_here) {
            changed.add(&file.path, file.folder);
        }
        Ok(changed)
    }

    fn is_link(&self, path: &str) -> bool {
        let about = std::fs::symlink_metadata(self.root.join(path));
        about.is_ok_and(|is| is.is_symlink())
    }

    /// The files that differ from the index although git was told not to look at them, with
    /// `git update-index --skip-worktree` or `--assume-unchanged`, or with a sparse checkout.
    pub fn hidden_changes(&self) -> Result<Vec<HiddenChange>> {
        let listed = self.git_ok(&["ls-files", "-v", "--stage", "-z"])?;
        let mut changes = Vec::new();
        // The files that are there, with the blob id from the index.
        let mut there: Vec<(&str, &str)> = Vec::new();
        let mut folders: BTreeSet<&str> = BTreeSet::new();
        for entry in split_nul(&listed) {
            // `<flag> <mode> <id> <stage>\t<path>`
            let Some((flag, (about, path))) =
                hidden(entry).and_then(|(flag, rest)| Some((flag, rest.split_once('\t')?)))
            else {
                continue;
            };
            let mut about = about.split(' ');
            let (mode, id) = (about.next(), about.next().unwrap_or_default());
            if mode.is_some_and(is_folder) || self.is_link(path) {
                folders.insert(path);
            }
            let mut change = |not_here| {
                changes.push(HiddenChange {
                    path: path.to_string(),
                    not_here,
                    folder: folders.contains(path),
                });
            };
            match std::fs::symlink_metadata(self.root.join(path)) {
                Err(_) => change(flag == 'S'),
                Ok(_) if mode == Some("160000") => {
                    if self.submodule_state(path)?.is_some_and(|state| state != id) {
                        change(false);
                    }
                }
                Ok(is) if is.is_file() => there.push((path, id)),
                Ok(_) => change(false),
            }
        }
        // git reads one path per line here.
        let (there, odd): (Vec<_>, Vec<_>) = there
            .into_iter()
            .partition(|(path, _)| !path.contains(['\n', '"']));
        let mut differs: Vec<&str> = odd.into_iter().map(|(path, _)| path).collect();
        if !there.is_empty() {
            let paths: String = there.iter().map(|(path, _)| format!("{path}\n")).collect();
            let args = ["hash-object", "--stdin-paths"];
            let now = again_git(|| worked(&args, run_with(self.command(), &args, &paths)?))?;
            let pairs = now.lines().zip(&there);
            differs.extend(
                pairs
                    .filter(|(now, (_, id))| now != id)
                    .map(|(_, (path, _))| *path),
            );
        }
        changes.extend(differs.into_iter().map(|path| HiddenChange {
            path: path.to_string(),
            not_here: false,
            folder: folders.contains(path),
        }));
        Ok(changes)
    }

    /// Every file and submodule at `rev`.
    pub fn tree_entries(&self, rev: &str) -> Result<Vec<TreeEntry>> {
        let out = self.git_ok(&["ls-tree", "-r", "-z", rev])?;
        // Each entry: "<mode> <type> <id>\t<path>"
        Ok(split_nul(&out)
            .filter_map(|entry| {
                let (meta, path) = entry.split_once('\t')?;
                let mut parts = meta.split(' ');
                let mode = parts.next()?.to_string();
                let kind = parts.next()?;
                Some(TreeEntry {
                    path: path.to_string(),
                    mode,
                    id: parts.next()?.to_string(),
                    submodule: kind == "commit",
                })
            })
            .collect())
    }

    /// Every file and submodule in the index.
    pub fn tracked(&self) -> Result<Vec<Tracked>> {
        let out = self.git_ok(&["ls-files", "-v", "--stage", "-z"])?;
        // Each entry: "<tag> <mode> <id> <stage>\t<path>"
        Ok(split_nul(&out)
            .filter_map(|entry| {
                let (about, path) = entry.split_once('\t')?;
                let (tag, about) = about.split_once(' ')?;
                Some(Tracked {
                    path: path.to_string(),
                    mode: about.split(' ').next()?.to_string(),
                    hidden: tag == "S" || tag.starts_with(|c: char| c.is_ascii_lowercase()),
                })
            })
            .collect())
    }

    /// What is checked out in the submodule at `path`: its commit, followed by a hash of the edits
    /// to the files it tracks if there are any. New files don't count, as a build can leave some
    /// there. `Ok(None)` when it is not checked out.
    pub fn submodule_edits(&self, path: &str) -> Result<Option<String>> {
        let dir = self.root.join(path);
        // Without this, git would answer for the repo around it.
        if !dir.join(".git").exists() {
            return Ok(None);
        }
        let ask = |args: &[&str]| -> Result<Option<Vec<u8>>> {
            let out = run(in_dir(command("git"), &dir), args)?;
            Ok((out.code == 0).then_some(out.stdout))
        };
        let Some(head) = ask(&["rev-parse", "HEAD"])? else {
            return Ok(None);
        };
        let mut state = String::from_utf8_lossy(&head).trim().to_string();
        // A diff writes the index in spite of `--no-optional-locks`.
        let look = ["-c", "diff.autoRefreshIndex=false", "diff"];
        let how = ["--no-ext-diff", "--no-textconv", "--binary", "HEAD"];
        let edits = ask(&[&look[..], &how[..]].concat())?;
        if let Some(edits) = edits.filter(|e| !e.is_empty()) {
            state.push('+');
            state.push_str(&hex::encode(Sha256::digest(&edits)));
        }
        Ok(Some(state))
    }

    /// What is checked out in the submodule at `path`: its commit, followed by a `+` and the
    /// [`Repo::files_id`] if its files are not those of the commit. New files count, too, unless the
    /// submodule ignores them. `Ok(None)` when it is not checked out.
    pub fn submodule_state(&self, path: &str) -> Result<Option<String>> {
        let dir = self.root.join(path);
        // Without this, git would answer for the repo around it.
        if !dir.join(".git").exists() {
            return Ok(None);
        }
        let Some((inner, _)) = find(|| in_dir(command("git"), &dir), &dir)? else {
            return Ok(None);
        };
        let Some(mut state) = inner.commit_of("HEAD")? else {
            return Ok(None);
        };
        let files = inner.files_id()?;
        if inner.tree_of("HEAD")?.as_ref() != Some(&files) {
            state.push('+');
            state.push_str(&files);
        }
        Ok(Some(state))
    }

    /// What is at `path` now: a hash of a file's bytes, where a link leads and the file there, or
    /// the state of a submodule or another repo in this one. `Ok(None)` when none of these is there. An error means
    /// that something is there and can't be read, which is not the same.
    pub fn content_id(&self, path: &str) -> std::io::Result<Option<String>> {
        let full = self.root.join(path);
        let about = match std::fs::symlink_metadata(&full) {
            Ok(about) => about,
            // The second: a folder on the way is a file now.
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        if about.is_symlink() {
            let to = std::fs::read_link(&full)?;
            let to = Sha256::digest(to.as_os_str().as_encoded_bytes());
            // The file it leads to can be outside of the repo, where git sees no change.
            let behind = std::fs::read(&full).unwrap_or_default();
            let behind = hex::encode(Sha256::digest(behind));
            return Ok(Some(format!("link {} {behind}", hex::encode(to))));
        }
        if about.is_dir() {
            return self.submodule_state(path).map_err(std::io::Error::other);
        }
        Ok(Some(hex::encode(Sha256::digest(std::fs::read(&full)?))))
    }

    /// The ids of the bytes of these files, in the same order, without what git would change in them on
    /// `git add`. One question to git for all of them, however many there are.
    pub fn blob_ids(&self, paths: &[&str]) -> Result<Vec<String>> {
        // git reads one path per line, and one that starts with a quote in another way.
        let (lines, odd): (Vec<&str>, Vec<&str>) =
            paths.iter().partition(|path| !path.contains(['\n', '"']));
        let mut ids: HashMap<&str, String> = HashMap::new();
        if !lines.is_empty() {
            let args = ["hash-object", "--no-filters", "--stdin-paths"];
            let input = lines.join("\n") + "\n";
            let said = again_git(|| worked(&args, run_with(self.command(), &args, &input)?))?;
            ids.extend(lines.into_iter().zip(said.lines().map(str::to_string)));
        }
        for path in odd {
            let id = self.git_ok(&["hash-object", "--no-filters", "--", path])?;
            ids.insert(path, id.trim_end().to_string());
        }
        // Without one for each path the answer is not about these files.
        let found = paths.iter().map(|path| ids.get(path).cloned());
        Ok(found.map(Option::unwrap_or_default).collect())
    }

    /// The commit that the next commit pins each submodule to, by path.
    pub fn pinned_submodules(&self) -> Result<BTreeMap<String, String>> {
        let out = self.git_ok(&["ls-files", "--stage", "-z"])?;
        // Each entry: "<mode> <id> <stage>\t<path>"
        Ok(split_nul(&out)
            .filter_map(|entry| {
                let (about, path) = entry.strip_prefix("160000 ")?.split_once('\t')?;
                Some((path.to_string(), about.split(' ').next()?.to_string()))
            })
            .collect())
    }
}

/// What [`Repo::moved_lines`] asks git to compare with. Nothing that is said about a line depends on
/// which one it is.
const DIFF_ALGORITHM: &str = "histogram";

/// What happened to the lines of a file since a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Moved {
    /// A tool can count other lines than git does: a CR alone, or U+2028 or U+2029, ends a line
    /// for some of them.
    OtherLineEnds,
    /// For each line as it is now.
    Lines(Vec<Line>),
}

/// What is known of one line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Line {
    /// It was added or changed.
    Written,
    /// It is the line with this number in the commit.
    Was(u32),
    /// A diff pairs it with an old line, and nothing shows that it is that one: a new copy of old
    /// code can look the same.
    Unsure,
}

impl Moved {
    pub fn line(&self, line: u32) -> Line {
        let Moved::Lines(lines) = self else {
            return Line::Unsure;
        };
        let at = (line as usize).checked_sub(1);
        at.and_then(|at| lines.get(at))
            .copied()
            .unwrap_or(Line::Unsure)
    }
}

/// The lines of a file, without their ends. `None` when it has a line end that git doesn't count.
fn lines_of(text: &[u8]) -> Option<Vec<&[u8]>> {
    let other = |at: usize| match text[at] {
        b'\r' => text.get(at + 1) != Some(&b'\n'),
        // U+2028 and U+2029.
        0xE2 => matches!(text.get(at + 1..at + 3), Some([0x80, 0xA8 | 0xA9])),
        _ => false,
    };
    if (0..text.len()).any(other) {
        return None;
    }
    let text = text.strip_suffix(b"\n").unwrap_or(text);
    let lines = text.split(|b| *b == b'\n');
    Some(lines.map(|l| l.strip_suffix(b"\r").unwrap_or(l)).collect())
}

/// Follow each line of `now` back to `before`. A line is proven to be an old one only when it is in
/// a stretch without changes that has another line which the file had exactly once before and has
/// exactly once now.
fn compare_lines(before: &[u8], now: &[u8], algorithm: &str) -> Result<Moved> {
    let (Some(before), Some(now)) = (lines_of(before), lines_of(now)) else {
        return Ok(Moved::OtherLineEnds);
    };
    let number = |at: usize| u32::try_from(at + 1).unwrap_or(u32::MAX);
    if before == now {
        let all = (0..now.len()).map(|at| Line::Was(number(at)));
        return Ok(Moved::Lines(all.collect()));
    }
    // git compares two files of our own, so that no setting of the repo has a say, and with every
    // line ended, so that an added end of the last line changes nothing.
    let place = tempfile::tempdir()?;
    for (name, lines) in [("before", &before), ("now", &now)] {
        let mut text = lines.join(&b'\n');
        text.push(b'\n');
        std::fs::write(place.path().join(name), text)?;
    }
    let algorithm = format!("--diff-algorithm={algorithm}");
    let args = [
        "diff",
        "--no-index",
        "--text",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        &algorithm,
        "--no-indent-heuristic",
        "--inter-hunk-context=0",
        "-U0",
        "before",
        "now",
    ];
    let out = run(in_dir(command("git"), place.path()), &args)?;
    // 1: they differ.
    if out.code != 1 && out.code != 0 {
        return Err(failed(&args, &out));
    }
    let hunks = hunks(&String::from_utf8_lossy(&out.stdout));

    let once = |lines: &[&[u8]]| {
        let mut count: std::collections::HashMap<Vec<u8>, u32> = Default::default();
        for line in lines {
            *count.entry(line.to_vec()).or_default() += 1;
        }
        count
    };
    let (old_count, new_count) = (once(&before), once(&now));
    let mut lines = vec![Line::Written; now.len()];
    // Both count from 0: the next line that no change has been seen for.
    let (mut old, mut new) = (0, 0);
    let ends = hunks.iter().map(Some).chain([None]);
    for hunk in ends {
        let (end, gone, added) = match hunk {
            // Without new lines, `new` is the line above the gap.
            Some(h) => (
                (h.new + u32::from(h.added == 0)).saturating_sub(1) as usize,
                h.gone as usize,
                h.added as usize,
            ),
            None => (now.len(), 0, 0),
        };
        let length = end.saturating_sub(new);
        let same = before.get(old..old + length) == now.get(new..end);
        let anchors: Vec<usize> = (0..length)
            .filter(|at| {
                let line = now[new + at];
                same && old_count.get(line) == Some(&1) && new_count.get(line) == Some(&1)
            })
            .collect();
        for at in 0..length {
            // One above and one below. Where the finding's line is the first or the last of both
            // files, there is none, and the edge stands for it. So does the old end for a last
            // line that didn't move: lines were only added after it.
            let above = (old + at == 0 && new + at == 0) || anchors.iter().any(|a| *a < at);
            let last = old + at + 1 == before.len() && (new + at + 1 == now.len() || old == new);
            let below = last || anchors.iter().any(|a| *a > at);
            lines[new + at] = match above && below {
                true => Line::Was(number(old + at)),
                false => Line::Unsure,
            };
        }
        old += length + gone;
        new = end + added;
    }
    Ok(Moved::Lines(lines))
}

/// `@@ -<old>,<gone> +<new>,<added> @@`, without lines around it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Hunk {
    gone: u32,
    new: u32,
    added: u32,
}

/// The changes in a diff of one file with `-U0`. Every line of the file starts with `+` or `-` there.
fn hunks(diff: &str) -> Vec<Hunk> {
    let range = |text: &str| -> Option<(u32, u32)> {
        let (start, count) = text[1..].split_once(',').unwrap_or((&text[1..], "1"));
        Some((start.parse().ok()?, count.parse().ok()?))
    };
    diff.lines()
        .filter_map(|line| {
            let mut parts = line.strip_prefix("@@ ")?.split(' ');
            let (_, gone) = range(parts.next()?)?;
            let (new, added) = range(parts.next()?)?;
            Some(Hunk { gone, new, added })
        })
        .collect()
}

/// A program that Git for Windows brings along, such as `bin/bash.exe`. Asks git where it is.
#[cfg(windows)]
pub fn program_of_git(path: &str) -> Option<PathBuf> {
    let out = command("git")
        .arg("--exec-path")
        .held_output(Input::Nothing)
        .ok()?;
    let exec = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    // `Git\mingw64\libexec\git-core`, or without `mingw64`.
    let found = exec
        .ancestors()
        .skip(2)
        .take(2)
        .map(|root| root.join(path))
        .find(|p| p.is_file())?;
    Some(found.components().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_object_that_git_could_not_open_is_not_a_missing_one() {
        let ask = |stderr: &str| {
            let out = Output {
                code: 0,
                stdout: b"ab12 blob 2\nhi\nHEAD:x missing\n".to_vec(),
                stderr: stderr.into(),
            };
            objects_in(&["cat-file", "--batch"], &out, 2)
        };
        // A clone without all files: git says nothing more.
        let found = ask("").unwrap();
        assert_eq!(found[0].as_ref().unwrap().content, b"hi");
        assert_eq!(found[1], None);
        // git 2.46 for a file that another program holds. 2.56 ends with 128.
        let held = "error: unable to open loose object cd34: Permission denied";
        let error = ask(held).unwrap_err().to_string();
        assert!(error.contains("Permission denied"), "{error}");
    }

    #[test]
    fn a_complaint_spoils_what_can_be_incomplete_and_no_full_id() {
        let args = ["x"];
        let out = |code, stdout: &str, stderr: &str| Output {
            code,
            stdout: stdout.into(),
            stderr: stderr.into(),
        };
        let id = "ab".repeat(20);
        let other = "error: something is wrong";
        assert_eq!(id_in(&args, &out(0, &id, other)).unwrap(), Some(id.clone()));
        assert_eq!(id_in(&args, &out(1, "", "")).unwrap(), None);
        for bad in [
            out(0, "", other),
            out(0, "", ""),
            out(1, "", other),
            out(0, &id[1..], other),
            out(
                0,
                &id,
                "warning: ignoring broken ref refs/remotes/origin/main",
            ),
        ] {
            assert!(id_in(&args, &bad).is_err(), "{}: {}", bad.code, bad.stderr);
        }
        for list in ["", "a\nb\n"] {
            assert!(worked(&args, out(0, list, other)).is_err());
            for helper in [
                "error: commit-graph file is too small",
                "error: unable to normalize alternate object path: /gone",
                "error: object directory /gone does not exist; check .git/objects/info/alternates",
            ] {
                assert_eq!(worked(&args, out(0, list, helper)).unwrap(), list);
                let both = format!("{helper}\n{other}");
                assert!(worked(&args, out(0, list, &both)).is_err());
            }
        }
    }

    #[test]
    fn a_text_gets_one_next_step() {
        for (text, all) in [
            ("it broke", "it broke. Run `x`."),
            ("it broke.", "it broke. Run `x`."),
            ("it broke. Run `y`", "it broke. Run `y`."),
            ("it broke, so run `y`.", "it broke, so run `y`."),
            ("no `y`", "no `y`. Run `x`."),
        ] {
            assert_eq!(with_next_step(text, "Run `x`."), all);
        }
    }

    /// The proof must hold whichever lines a diff pairs.
    #[test]
    fn a_copy_of_old_code_is_never_proven_old_with_any_algorithm() {
        let f = "def f():\n    try:\n        print(1)\n    except:\n        pass\n";
        let g = f.replace("f()", "g()").replace("print(1)", "print(2)");
        let users = "def load_users():\n    try:\n        return read(\"users\")\n    except OSError as e:\n        return []\n";
        let orders = users.replace("users", "orders");
        for (before, repaired, copy, bad) in [
            (
                f,
                f.replace("except:", "except ValueError:"),
                g,
                "    except:",
            ),
            (
                users,
                users.replace(" as e:", ":"),
                orders,
                "    except OSError as e:",
            ),
        ] {
            let now = format!("{repaired}\n\n{copy}");
            let at = now.lines().position(|l| l == bad).unwrap() as u32 + 1;
            for algorithm in ["myers", "minimal", "patience", "histogram"] {
                let moved = compare_lines(before.as_bytes(), now.as_bytes(), algorithm).unwrap();
                assert!(
                    !matches!(moved.line(at), Line::Was(_)),
                    "{algorithm}: {moved:?}"
                );
                // What stayed as it was above the repair is still known.
                assert_eq!(moved.line(2), Line::Was(2), "{algorithm}: {moved:?}");
            }
        }
    }

    #[test]
    fn a_linked_worktree_has_its_own_git_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let (work, store) = (tmp.path().join("work"), tmp.path().join("store"));
        std::fs::create_dir(&work).unwrap();
        // As `GIT_DIR` and `GIT_WORK_TREE` name it: there is no `.git` in `work`.
        let repo = Repo {
            root: work,
            common_dir: store.clone(),
            git_dir: Some(store),
            offline: false,
            index: OnceLock::new(),
        };
        repo.git_ok(&["init", "-q"]).unwrap();
        repo.git_ok(&["config", "user.name", "t"]).unwrap();
        repo.git_ok(&["config", "user.email", "t@example.com"])
            .unwrap();
        repo.git_ok(&["commit", "-q", "--allow-empty", "-m", "one"])
            .unwrap();
        let side = tmp.path().join("side");
        let dir = side.to_str().unwrap();
        repo.git_ok(&["worktree", "add", "-q", "--detach", dir])
            .unwrap();
        let folder = |r: &Repo| r.git_ok(&["rev-parse", "--absolute-git-dir"]).unwrap();
        let linked = repo.linked_worktree(side.clone());
        assert!(folder(&linked).contains("worktrees"), "{}", folder(&linked));
        assert_eq!(linked.head().unwrap(), repo.head().unwrap());
        // Another root alone would use the index of `work`.
        let moved = Repo { root: side, ..repo };
        assert!(!folder(&moved).contains("worktrees"));
    }

    #[test]
    fn a_tag_named_like_a_remote_branch_does_not_take_its_place() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = Repo {
            root: tmp.path().to_path_buf(),
            common_dir: tmp.path().join(".git"),
            git_dir: None,
            offline: false,
            index: OnceLock::new(),
        };
        repo.git_ok(&["init", "-q"]).unwrap();
        repo.git_ok(&["config", "user.name", "t"]).unwrap();
        repo.git_ok(&["config", "user.email", "t@example.com"])
            .unwrap();
        let commit = |text: &str| {
            std::fs::write(tmp.path().join("a"), text).unwrap();
            repo.git_ok(&["add", "a"]).unwrap();
            repo.git_ok(&["commit", "-q", "-m", text]).unwrap();
            repo.head().unwrap()
        };
        let main = commit("main");
        repo.git_ok(&["update-ref", "refs/remotes/origin/main", &main])
            .unwrap();
        let other = commit("other");
        repo.git_ok(&["tag", "origin/main", &other]).unwrap();
        let name = "origin/main";
        assert_eq!(repo.commit_of(name).unwrap(), Some(main.clone()));
        assert_eq!(repo.show(name, "a").unwrap().as_deref(), Some("main"));
        assert_eq!(repo.merge_base(name).unwrap(), Some(main));
        assert_eq!(repo.changed_files(name).unwrap().len(), 1);
    }
}
