//! Shared test support: fixture repositories, the `preci-fake-tool` locator and `npm ci` caching.
//!
//! # Fixtures
//!
//! Each fixture lives in `examples/fixtures/<name>/` and has this shape:
//!
//! ```text
//! <name>/
//!   README.md   expected failures for each overlay
//!   base/       the project as committed on `main`
//!   break/      overlay that introduces the failures listed in the README
//!   fix/        (optional) overlay applied after `break/` that repairs it
//! ```
//!
//! [`fixture`] copies `base/` into a fresh temp dir, runs `git init -b main` and commits it as
//! `base`. [`FixtureRepo::apply_break`] and [`FixtureRepo::apply_fix`] copy an overlay over the
//! working tree.
//!
//! # Overlay format
//!
//! An overlay is a file tree copied over the repo, replacing files that already exist. A file
//! named `<name>.preci-delete` deletes `<name>` (relative to the same directory) instead of being
//! copied, so `src/util/slug.test.ts.preci-delete` removes `src/util/slug.test.ts`. The marker
//! file's own contents are ignored. Deleting a file that is already absent is not an error.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use preci_core::git::Repo;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

mod ended;
mod program;
mod sandbox;
pub use ended::{json_of, told};
pub use program::{install_program, write_program};
pub use sandbox::{preci_command, preci_exe, sandboxed};

const DELETE_SUFFIX: &str = ".preci-delete";

/// A throwaway git repository created from a fixture.
pub struct FixtureRepo {
    pub dir: TempDir,
    pub repo: Repo,
    name: String,
}

fn fixtures_root() -> PathBuf {
    workspace_root().join("examples/fixtures")
}

/// Resolve `.` and `..` lexically (no symlink lookups) and use the platform separator, so the
/// result is safe to hand to `cmd /C mklink`.
fn clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

fn workspace_root() -> PathBuf {
    clean(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
}

/// The cargo target directory, as cargo itself reports it (honors `CARGO_TARGET_DIR`, config
/// files and the new build-dir layouts).
fn target_dir() -> PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let out = StdCommand::new(cargo())
            .args(["metadata", "--format-version", "1", "--no-deps"])
            .current_dir(workspace_root())
            .output()
            .expect("run cargo metadata");
        assert!(
            out.status.success(),
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let json: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("cargo metadata json");
        PathBuf::from(json["target_directory"].as_str().expect("target_directory"))
    })
    .clone()
}

fn cargo() -> String {
    std::env::var("CARGO").unwrap_or_else(|_| "cargo".into())
}

/// Takes out of `cmd` what `cargo test` and `cargo run` set for the program that they start. A
/// `cargo build` with those has another environment than one from a shell, and `ring`'s build script
/// watches it: it and all above it would compile again on every change from one to the other.
pub fn as_from_a_shell(cmd: &mut StdCommand) -> &mut StdCommand {
    for (name, _) in std::env::vars_os() {
        let name_text = name.to_string_lossy();
        if name_text.starts_with("CARGO_PKG_") || name_text.starts_with("CARGO_MANIFEST_") {
            cmd.env_remove(name);
        }
    }
    cmd
}

/// Build `package` and return the executable of its binary `bin`, taken from cargo's own
/// `compiler-artifact` message so it works whatever the target/build-dir layout is.
/// `own_target` names a folder under the target dir to build in instead of the shared one.
fn cargo_bin(package: &str, bin: &str, own_target: Option<&str>) -> PathBuf {
    static CACHE: Mutex<Vec<(String, PathBuf)>> = Mutex::new(Vec::new());
    let mut cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((_, path)) = cache.iter().find(|(k, _)| k == bin) {
        return path.clone();
    }
    // cargo-nextest runs each test in its own process, and every `cargo build` waits for the one
    // lock of the target folder. So the first test of a run builds, and the others take its result.
    let shared = std::env::var("NEXTEST_RUN_ID")
        .ok()
        .map(|run| std::env::temp_dir().join(format!("preci-built-{run}-{bin}")));
    let _lock = shared.as_ref().map(|stamp| {
        DirLock::acquire(
            stamp.with_extension("lock"),
            STALE_LOCK_AFTER,
            HEARTBEAT_EVERY,
        )
    });
    if let Some(path) = shared
        .as_ref()
        .and_then(|stamp| fs::read_to_string(stamp).ok())
        .map(PathBuf::from)
        .filter(|path| path.is_file())
    {
        cache.push((bin.to_string(), path.clone()));
        return path;
    }
    let mut cmd = StdCommand::new(cargo());
    cmd.args([
        "build",
        "-p",
        package,
        "--bin",
        bin,
        "--message-format=json-render-diagnostics",
    ])
    .current_dir(workspace_root());
    if let Some(name) = own_target {
        cmd.arg("--target-dir").arg(target_dir().join(name));
    }
    // Same profile as this crate was built with.
    if !cfg!(debug_assertions) {
        cmd.arg("--release");
    }
    let out = as_from_a_shell(&mut cmd).output().expect("run cargo build");
    assert!(
        out.status.success(),
        "building {package} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let path = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|m| m["reason"] == "compiler-artifact" && m["target"]["name"] == bin)
        .filter(|m| {
            m["target"]["kind"]
                .as_array()
                .is_some_and(|k| k.iter().any(|k| k == "bin"))
        })
        .filter_map(|m| m["executable"].as_str().map(PathBuf::from))
        .next_back()
        .unwrap_or_else(|| panic!("cargo reported no executable for {package}:{bin}"));
    assert!(path.is_file(), "missing {}", path.display());
    if let Some(stamp) = &shared {
        fs::write(stamp, path.to_string_lossy().as_bytes()).expect("note what was built");
    }
    cache.push((bin.to_string(), path.clone()));
    path
}

/// Git variables that would point a fixture command at another repository or add settings.
/// A `git` hook sets several of them.
const CALLER_GIT_ENV: [&str; 7] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_CONFIG_PARAMETERS",
];

const FIXTURE_CONFIG: &str = "[core]
	autocrlf = false
[user]
	name = preci test
	email = test@preci.invalid
[commit]
	gpgsign = false
";

fn git(dir: &Path, args: &[&str]) {
    let mut cmd = StdCommand::new("git");
    for name in CALLER_GIT_ENV {
        cmd.env_remove(name);
    }
    let out = cmd
        // The user's config (signing, hooks) has no say in a fixture.
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "preci-testkit")
        .env("GIT_AUTHOR_EMAIL", "testkit@preci.invalid")
        .env("GIT_COMMITTER_NAME", "preci-testkit")
        .env("GIT_COMMITTER_EMAIL", "testkit@preci.invalid")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn copy_file(src: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if is_program(src) || is_program(dst) {
        install_program(src, dst);
        return Ok(());
    }
    fs::write(dst, fs::read(src)?)?;
    #[cfg(unix)]
    {
        fs::set_permissions(dst, fs::metadata(src)?.permissions())?;
    }
    Ok(())
}

#[cfg(unix)]
fn is_program(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let src = entry.path();
        let name = entry.file_name();
        let dst = to.join(&name);
        if entry.file_type()?.is_dir() {
            copy_tree(&src, &dst)?;
        } else if let Some(stripped) = name.to_string_lossy().strip_suffix(DELETE_SUFFIX) {
            match fs::remove_file(to.join(stripped)) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        } else {
            // Not `fs::copy`: it keeps the source mtime, which can make git think an
            // equal-sized file is unchanged (git compares size and mtime before content).
            copy_file(&src, &dst)?;
        }
    }
    Ok(())
}

/// Copy `examples/fixtures/<name>/base` into a temp dir, `git init -b main` and commit `base`.
///
/// Panics if the fixture does not exist or git fails: this is test support.
pub fn fixture(name: &str) -> FixtureRepo {
    ended::keep_failures();
    let base = fixtures_root().join(name).join("base");
    assert!(base.is_dir(), "no fixture base at {}", base.display());
    let dir = tempfile::Builder::new()
        .prefix(&format!("preci-fx-{name}-"))
        .tempdir()
        .expect("create temp dir");
    copy_tree(&base, dir.path()).expect("copy fixture base");
    git(dir.path(), &["init", "-q", "-b", "main"]);
    // Written in one go: four `git config` calls are four more processes in every fixture. CI
    // runners often have no global git identity, and later tests run a plain `git commit` here.
    fs::OpenOptions::new()
        .append(true)
        .open(dir.path().join(".git/config"))
        .and_then(|mut config| config.write_all(FIXTURE_CONFIG.as_bytes()))
        .expect("write the fixture's git config");
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "-q", "-m", "base"]);
    let repo = Repo::discover(dir.path())
        .expect("discover fixture repo")
        .expect("fixture is a git repo");
    FixtureRepo {
        dir,
        repo,
        name: name.to_string(),
    }
}

impl FixtureRepo {
    fn apply_overlay(&self, overlay: &str, commit: bool) {
        let from = fixtures_root().join(&self.name).join(overlay);
        assert!(
            from.is_dir(),
            "fixture `{}` has no `{overlay}/` overlay",
            self.name
        );
        copy_tree(&from, self.dir.path()).expect("apply overlay");
        if commit {
            // `--renormalize` re-hashes tracked files whatever their stat data says, so an
            // overlay file with the same size and timestamp second as the old one is not missed.
            git(self.dir.path(), &["add", "-A"]);
            git(self.dir.path(), &["add", "--renormalize", "-u"]);
            git(self.dir.path(), &["commit", "-q", "-m", overlay]);
        }
    }

    /// Copy the `break/` overlay over the working tree; optionally commit it as `break`.
    pub fn apply_break(&self, commit: bool) {
        self.apply_overlay("break", commit);
    }

    /// Copy the `fix/` overlay over the working tree; optionally commit it as `fix`.
    pub fn apply_fix(&self, commit: bool) {
        self.apply_overlay("fix", commit);
    }

    /// Write `contents` to `rel` (creating parent dirs), without committing.
    pub fn write(&self, rel: &str, contents: &str) {
        let path = self.dir.path().join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        // A file that is a program already is started again after this.
        #[cfg(unix)]
        if is_program(&path) {
            return write_program(&path, contents);
        }
        fs::write(path, contents).expect("write file");
    }

    /// A sandboxed `preci` command rooted in the fixture, for tests outside `preci-cli`: it runs
    /// [`built_preci`].
    pub fn preci(&self) -> assert_cmd::Command {
        let mut cmd = assert_cmd::Command::from_std(sandboxed(built_preci()));
        cmd.current_dir(self.dir.path());
        cmd
    }

    /// Install the fixture's npm dependencies  and link `node_modules` into
    /// the repo. Returns `false` when npm is not installed so the caller can skip.
    pub fn npm_install(&self) -> bool {
        let Some(cache_modules) = npm_cache(self.dir.path()) else {
            return false;
        };
        let link = self.dir.path().join("node_modules");
        if link.exists() {
            return true;
        }
        link_dir(&cache_modules, &link).expect("link node_modules");
        true
    }
}

#[cfg(windows)]
fn link_dir(target: &Path, link: &Path) -> io::Result<()> {
    // Directory junctions need no privilege (symlinks need developer mode). std has no API.
    let out = StdCommand::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )))
    }
}

#[cfg(not(windows))]
fn link_dir(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

fn npm_program() -> &'static str {
    if cfg!(windows) { "npm.cmd" } else { "npm" }
}

fn npm_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        StdCommand::new(npm_program())
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

/// A lock whose heartbeat is older than this was left by a run that was killed.
const STALE_LOCK_AFTER: Duration = Duration::from_secs(3 * 60);
/// The holder touches its heartbeat file this often, so a slow `npm ci` is never "stale".
const HEARTBEAT_EVERY: Duration = Duration::from_secs(30);
/// How long to wait silently before saying what we are waiting for.
const LOCK_NOTE_AFTER: Duration = Duration::from_secs(5);
const HEARTBEAT_FILE: &str = "heartbeat";

/// A cross-process lock: an exclusive directory, removed on drop. While held, a background
/// thread rewrites `<lock>/heartbeat` every `heartbeat_every`. A waiter judges the lock stale
/// when the heartbeat (or, before the first beat, the dir itself) is older than `stale_after`;
/// a run killed while holding it stops beating. A stale lock is renamed to a unique name
/// before it is deleted, so when several waiters see it only one takes it over.
struct DirLock {
    path: PathBuf,
    stop: Option<std::sync::mpsc::Sender<()>>,
    beat: Option<std::thread::JoinHandle<()>>,
}

/// Rewrite the heartbeat with new contents: writing identical (or empty) bytes may leave the
/// mtime alone on some filesystems.
fn beat(file: &Path) -> io::Result<()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    fs::write(file, now.to_string())
}

fn lock_age(path: &Path) -> Option<Duration> {
    let beat = path.join(HEARTBEAT_FILE);
    let modified = fs::metadata(&beat)
        .or_else(|_| fs::metadata(path))
        .and_then(|m| m.modified())
        .ok()?;
    modified.elapsed().ok()
}

impl DirLock {
    fn acquire(path: PathBuf, stale_after: Duration, heartbeat_every: Duration) -> DirLock {
        let start = Instant::now();
        let mut noted = false;
        loop {
            match fs::create_dir(&path) {
                Ok(()) => return DirLock::held(path, heartbeat_every),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    if lock_age(&path).is_some_and(|a| a > stale_after) {
                        let mut grave = path.clone().into_os_string();
                        grave.push(format!(
                            ".stale-{}-{}",
                            std::process::id(),
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map_or(0, |d| d.as_nanos())
                        ));
                        // Only the waiter whose rename succeeds takes the lock over.
                        if fs::rename(&path, &grave).is_ok() {
                            eprintln!(
                                "preci-testkit: removed stale lock {} (no heartbeat for over \
                                 {}s; a previous run was probably killed during `npm ci`).",
                                path.display(),
                                stale_after.as_secs()
                            );
                            let _ = fs::remove_dir_all(&grave);
                        }
                        continue;
                    }
                    if !noted && start.elapsed() > LOCK_NOTE_AFTER {
                        noted = true;
                        eprintln!(
                            "preci-testkit: waiting for another process to finish installing \
                             fixture npm packages (lock {}). If no other test run is active, \
                             delete that directory and run the tests again.",
                            path.display()
                        );
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(e) => panic!("create lock {}: {e}", path.display()),
            }
        }
    }

    fn held(path: PathBuf, every: Duration) -> DirLock {
        let beat_file = path.join(HEARTBEAT_FILE);
        let _ = beat(&beat_file);
        let (stop, rx) = std::sync::mpsc::channel::<()>();
        let beat = std::thread::spawn(move || {
            // `recv_timeout` returns early (Ok or Disconnected) once the lock is dropped.
            while rx
                .recv_timeout(every)
                .is_err_and(|e| e == std::sync::mpsc::RecvTimeoutError::Timeout)
            {
                let _ = beat(&beat_file);
            }
        });
        DirLock {
            path,
            stop: Some(stop),
            beat: Some(beat),
        }
    }
}

impl Drop for DirLock {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(h) = self.beat.take() {
            let _ = h.join();
        }
        let _ = fs::remove_file(self.path.join(HEARTBEAT_FILE));
        let _ = fs::remove_dir(&self.path);
    }
}

/// Run `npm ci` once per `package-lock.json` hash in
/// `<target>/preci-fixture-cache/<hash>/` and return that dir's `node_modules`.
fn npm_cache(project: &Path) -> Option<PathBuf> {
    if !npm_available() {
        return None;
    }
    static IN_PROCESS: Mutex<()> = Mutex::new(());
    let _guard = IN_PROCESS.lock().unwrap_or_else(|p| p.into_inner());

    let lock = fs::read(project.join("package-lock.json")).expect("fixture has package-lock.json");
    let hash = hex::encode(Sha256::digest(&lock));
    let root = target_dir().join("preci-fixture-cache");
    fs::create_dir_all(&root).expect("create cache root");
    let dir = root.join(&hash[..16]);
    let ready = dir.join(".ready");
    if !ready.exists() {
        let _lock = DirLock::acquire(
            root.join(format!("{}.lock", &hash[..16])),
            STALE_LOCK_AFTER,
            HEARTBEAT_EVERY,
        );
        if !ready.exists() {
            fs::create_dir_all(&dir).expect("create cache dir");
            for f in ["package.json", "package-lock.json"] {
                fs::copy(project.join(f), dir.join(f)).expect("copy manifest");
            }
            let out = StdCommand::new(npm_program())
                .args(["ci", "--no-audit", "--no-fund", "--ignore-scripts"])
                .current_dir(&dir)
                .output()
                .expect("run npm ci");
            assert!(
                out.status.success(),
                "npm ci failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            fs::write(&ready, "").expect("mark cache ready");
        }
    }
    Some(dir.join("node_modules"))
}

/// The `preci` executable, built on first use, for tests outside `preci-cli`.
///
/// It has a target folder of its own. Built alone, `preci-cli` gets other dependency features than
/// in a build of the workspace, so cargo would replace the shared `preci` each time, under the
/// tests that are running it (on Windows the build then fails with "Access is denied").
pub fn built_preci() -> PathBuf {
    cargo_bin("preci-cli", "preci", Some("preci-testkit"))
}

/// The `preci-server` executable, built on first use, for tests outside `preci-server`. It is in
/// the folder of [`built_preci`], for the same reason.
pub fn built_server() -> PathBuf {
    cargo_bin("preci-server", "preci-server", Some("preci-testkit"))
}

/// Path to the `preci-fake-tool` binary, building it with cargo first (a no-op when current).
///
/// Works from any crate's tests: the path comes from cargo's artifact output, not from guessing
/// the target layout.
pub fn fake_tool_path() -> PathBuf {
    tool_path("preci-fake-tool", "preci-fake-tool")
}

/// The binary `bin` of `package`, which stands in for a tool in tests. With cargo-nextest it is built
/// once in a run: cargo puts the file there anew on macOS with each build, also when nothing changed,
/// and a test that starts it at that moment finds none.
pub fn tool_path(package: &str, bin: &str) -> PathBuf {
    cargo_bin(package, bin, None)
}

/// Nobody can read the file at `path` while this exists, as when a virus scanner or a backup has it.
pub struct Held {
    #[cfg(windows)]
    _file: fs::File,
    #[cfg(unix)]
    was: (PathBuf, fs::Permissions),
}

pub fn hold(path: &Path) -> Held {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let file = fs::OpenOptions::new().read(true).share_mode(0).open(path);
        Held {
            _file: file.unwrap_or_else(|e| panic!("hold {}: {e}", path.display())),
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let was = fs::metadata(path).unwrap().permissions();
        fs::set_permissions(path, fs::Permissions::from_mode(0o0)).unwrap();
        Held {
            was: (path.to_path_buf(), was),
        }
    }
}

#[cfg(unix)]
impl Drop for Held {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.was.0, self.was.1.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_nested_cargo_build_gets_the_environment_of_a_shell() {
        let mut cmd = StdCommand::new("cargo");
        as_from_a_shell(&mut cmd);
        // `cargo test` sets it for this program.
        assert!(
            cmd.get_envs()
                .any(|(name, value)| name == "CARGO_MANIFEST_DIR" && value.is_none())
        );
    }

    const SLOW: Duration = Duration::from_secs(60);

    #[test]
    fn stale_lock_is_taken_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        fs::create_dir(&path).unwrap(); // a killed holder: no heartbeat file, no thread
        std::thread::sleep(Duration::from_millis(60));
        // On a thread, so a lock that is never taken over fails the test instead of hanging it.
        // The limit is half of SLOW: taking over only after that long is as broken as never.
        let (tx, rx) = std::sync::mpsc::channel();
        let p2 = path.clone();
        std::thread::spawn(move || tx.send(DirLock::acquire(p2, Duration::from_millis(30), SLOW)));
        let lock = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("a stale lock must be taken over");
        assert!(path.is_dir());
        drop(lock);
        assert!(!path.exists());
        let leftovers: Vec<_> = fs::read_dir(dir.path()).unwrap().collect();
        assert!(leftovers.is_empty(), "stale graves are cleaned up");
    }

    #[test]
    fn fresh_lock_is_waited_for_until_released() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("y.lock");
        let first = DirLock::acquire(path.clone(), SLOW, SLOW);
        let p2 = path.clone();
        let waiter = std::thread::spawn(move || {
            let _second = DirLock::acquire(p2, SLOW, SLOW);
        });
        std::thread::sleep(Duration::from_millis(500));
        assert!(!waiter.is_finished(), "must wait while the lock is fresh");
        drop(first);
        waiter.join().unwrap();
    }

    #[test]
    fn heartbeating_lock_is_not_taken_over_however_old() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("z.lock");
        // Heartbeat every 50 ms; stale threshold 400 ms; the lock lives 1.2 s.
        let holder = DirLock::acquire(
            path.clone(),
            Duration::from_millis(400),
            Duration::from_millis(50),
        );
        let p2 = path.clone();
        let waiter = std::thread::spawn(move || {
            let _second =
                DirLock::acquire(p2, Duration::from_millis(400), Duration::from_millis(50));
        });
        std::thread::sleep(Duration::from_millis(1200));
        assert!(!waiter.is_finished(), "a beating lock must not be stolen");
        drop(holder);
        waiter.join().unwrap();
    }
}
