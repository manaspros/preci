//! Turning a check definition into the command that actually runs: reporter flags, the program
//! to start, and where its structured report ends up.

use std::collections::BTreeMap;
#[cfg(windows)]
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use preci_core::config::{CheckDef, ReportFormat, ReportSpec};
use preci_core::git::Repo;
use preci_core::inside;
use preci_core::policy::leaves_repo;
use preci_core::report::NotStarted;
use sha2::{Digest, Sha256};

use crate::trust::quoted;
use crate::verify::clean_env::Env;

/// A check ready to execute, plus the report it will leave behind (if we know of one).
pub struct Prepared {
    pub def: CheckDef,
    pub report: Option<ReportSpec>,
    /// preci asked for the report, so its path is only a pattern: see [`with_own_report`].
    pub own_report: bool,
    /// Set when a program the check needs is known to be missing; `def` then only says so.
    pub not_started: Option<NotStarted>,
    /// A config names the report's path. preci only reads there.
    pub named: bool,
    /// Why preci dropped that path.
    pub dropped: Option<String>,
}

/// What was at a named report's path before a try of the check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Before {
    Nothing,
    File(Stamp),
    /// It couldn't be looked at, and why.
    Unknown(&'static str),
}

/// What tells a file that was written again from one that was left as it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    modified: Option<SystemTime>,
    size: u64,
    hash: Option<[u8; 32]>,
}

/// Above this, time and size tell enough.
const HASHED: u64 = 64 << 20;

fn stamp(path: &Path) -> Result<Option<Stamp>, &'static str> {
    const UNSEEN: &str = "can't be looked at";
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(UNSEEN),
    };
    if !meta.is_file() {
        return Err("is not a file");
    }
    let hash = (meta.len() <= HASHED)
        .then(|| std::fs::read(path).map(|bytes| Sha256::digest(bytes).into()))
        .transpose()
        .map_err(|_| UNSEEN)?;
    Ok(Some(Stamp {
        modified: meta.modified().ok(),
        size: meta.len(),
        hash,
    }))
}

/// Note what is at the named path of `spec` now, before the check starts.
pub fn look(repo: &Repo, def: &CheckDef, spec: &ReportSpec) -> Before {
    let found = inside::readable(repo, def.cwd.as_deref(), &spec.path).and_then(|p| stamp(&p));
    match found {
        Ok(Some(stamp)) => Before::File(stamp),
        Ok(None) => Before::Nothing,
        Err(why) => Before::Unknown(why),
    }
}

/// The file at the named path of `spec`, if the check wrote it: it is new, or not as it was
/// `before`. The error says why preci can't tell or may not read it.
pub fn written_by_check(
    repo: &Repo,
    def: &CheckDef,
    spec: &ReportSpec,
    before: &Before,
) -> Result<Option<PathBuf>, &'static str> {
    if let Before::Unknown(why) = before {
        return Err(why);
    }
    let path = inside::readable(repo, def.cwd.as_deref(), &spec.path)?;
    let now = stamp(&path)?;
    let same = matches!((before, &now), (Before::File(old), Some(now)) if old == now);
    Ok((now.is_some() && !same).then_some(path))
}

/// The directory a check runs in.
pub fn cwd_of(root: &Path, def: &CheckDef) -> PathBuf {
    match &def.cwd {
        Some(c) => root.join(c),
        None => root.to_path_buf(),
    }
}

/// Build the executable form of `orig`. The original is what gets hashed and cached; this copy
/// may gain reporter flags and a resolved program path.
///
/// `env`: all variables that the check gets, when those are not the ones of this process. Its
/// program is then looked for in the PATH in there, and one that isn't there can't start.
pub(crate) fn prepare(root: &Path, orig: &CheckDef, env: Option<&Env>) -> Prepared {
    let mut def = orig.clone();
    let cwd = cwd_of(root, orig);
    let mut not_started = env.and_then(|_| outside(orig));
    let mut own_report = false;
    if let Some(why) = &not_started {
        (def.run, def.shell) = (says_why(why), false);
        (def.cwd, def.report) = (None, None);
    } else if !def.shell {
        if def.report.is_none()
            && let Some((argv, spec)) =
                preci_digest::inject_reporter(&def.run).or_else(|| wrapper_inject(&cwd, &def.run))
        {
            def.run = argv;
            def.report = Some(spec);
            own_report = true;
        }
        if let Err(why) = resolve_program(&cwd, &mut def.run, &orig.env, env) {
            def.run = says_why(&why);
            not_started = Some(why);
        }
    }
    let report = def.report.clone();
    Prepared {
        def,
        report,
        own_report,
        not_started,
        named: orig.report.is_some(),
        dropped: None,
    }
}

fn says_why(why: &NotStarted) -> Vec<String> {
    failing_command(&format!("preci: {}. {}.", why.reason, why.fix))
}

/// Why a check can't run on a clean copy: its folder is another one than there, and an absolute path
/// may lead to the working copy.
fn outside(def: &CheckDef) -> Option<NotStarted> {
    let cwd = def.cwd.as_deref()?;
    leaves_repo(cwd).then(|| NotStarted {
        program: def.run.first().cloned().unwrap_or_default(),
        reason: format!(
            "the folder it runs in, `{}`, is not in the copy of the commit",
            cwd.display()
        ),
        fix: "Write it as a path from the top of the repo, such as `cwd: web`".to_string(),
    })
}

/// [`prepare`] for a command whose output nobody parses: only the program is looked up.
pub fn prepare_plain(root: &Path, orig: &CheckDef) -> Prepared {
    prepare_plain_in(root, orig, None)
}

/// [`prepare_plain`], with `env` as in [`prepare`].
pub(crate) fn prepare_plain_in(root: &Path, orig: &CheckDef, env: Option<&Env>) -> Prepared {
    let mut def = orig.clone();
    let looked_up = match def.shell {
        true => Ok(()),
        false => resolve_program(&cwd_of(root, orig), &mut def.run, &orig.env, env),
    };
    Prepared {
        def,
        report: None,
        own_report: false,
        not_started: looked_up.err(),
        named: false,
        dropped: None,
    }
}

/// `def` for one run, with a report file that no other run writes to: another check can use the same
/// tool. `spec` is the report that [`prepare`] asked for. The file is in `run_dir` and not with the
/// files of the repo: `prettier --check .` reads all of those, also a report that is being written.
pub fn with_own_report(
    def: &CheckDef,
    spec: &ReportSpec,
    run_dir: &Path,
) -> (CheckDef, ReportSpec) {
    let pattern = spec.path.to_string_lossy().replace('\\', "/");
    let file = pattern.rsplit('/').next().unwrap_or(&pattern);
    let folder = run_dir.join("reports").join(crate::pipeline::new_run_id());
    let own = folder.join(file).to_string_lossy().replace('\\', "/");
    let mut def = def.clone();
    for arg in &mut def.run {
        *arg = arg.replace(&pattern, &own);
    }
    let spec = ReportSpec {
        path: own.into(),
        ..spec.clone()
    };
    def.report = Some(spec.clone());
    (def, spec)
}

/// Where the report will be written, as an absolute path.
pub fn report_path(cwd: &Path, spec: &ReportSpec) -> PathBuf {
    cwd.join(&spec.path)
}

/// The report's file, if preci may write or delete it now: see [`inside::scratch_file`].
pub fn report_file(repo: &Repo, def: &CheckDef, spec: &ReportSpec) -> Option<PathBuf> {
    // An absolute path that no config names is preci's own, in the folder of this run.
    if spec.path.is_absolute() {
        return Some(spec.path.clone());
    }
    inside::scratch_file(repo, def.cwd.as_deref(), &spec.path).ok()
}

/// `path`, counted from the folder `cwd`, in a form in which two names of one file compare equal.
pub fn spot(cwd: Option<&Path>, path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    for part in cwd.into_iter().chain([path]).flat_map(Path::components) {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop();
            }
            other => parts.push(other.as_os_str().to_string_lossy().into_owned()),
        }
    }
    let spot = parts.join("/").replace('\\', "/");
    match cfg!(any(windows, target_os = "macos")) {
        true => spot.to_lowercase(),
        false => spot,
    }
}

/// Say so when a report can't be used: one that a config names and preci may not read, or preci's
/// own name for one, taken by a file that git tracks. The check runs, and its output is read. `file`
/// is the one that names the check.
pub fn guard_report(
    repo: &Repo,
    name: &str,
    file: &str,
    orig: &CheckDef,
    p: &mut Prepared,
    taken: &[String],
) -> Option<String> {
    let spec = p.report.clone()?;
    let cwd = p.def.cwd.clone();
    let cwd = cwd.as_deref();
    if !p.named {
        // A name that some check names itself is that check's.
        let may_not = |path: &Path| {
            if taken.contains(&spot(cwd, path)) {
                return Some("is a report that a check names");
            }
            inside::scratch_file(repo, cwd, path).err()
        };
        let why = may_not(&spec.path)?;
        // Another name of preci's own, or else the command as it was.
        let old = spec.path.to_string_lossy().into_owned();
        let free = (1..10).find_map(|n| {
            let new = spec.path.with_file_name(format!(
                "preci{n}-{}",
                spec.path.file_name()?.to_string_lossy()
            ));
            may_not(&new).is_none().then_some(new)
        });
        let Some(new) = free else {
            *p = prepare_plain(&repo.root, orig);
            return Some(format!(
                "preci's report file for `{}`, {}, {why}: preci reads the output instead",
                quoted(name),
                quoted(&old)
            ));
        };
        let text = new.to_string_lossy().replace('\\', "/");
        for arg in &mut p.def.run {
            *arg = arg.replace(&old, &text);
        }
        p.report = Some(ReportSpec { path: new, ..spec });
        p.def.report = p.report.clone();
        return None;
    }
    let why = inside::readable(repo, cwd, &spec.path).err()?;
    let go = spec.format == ReportFormat::GoTestJson;
    // preci reads go's report from the output, whatever its path says.
    if !go {
        p.report = None;
        p.def.report = None;
    }
    // Advice only where it would not be refused in turn.
    let usable =
        quoted(name) == name && inside::readable(repo, cwd, Path::new(".preci/out")).is_ok();
    let advice = match (usable, go) {
        (false, _) => String::new(),
        (true, true) => format!(". Use `path: .preci/out/{name}.json`"),
        (true, false) => {
            let ext = match spec.format {
                ReportFormat::Junit => "xml",
                _ => "json",
            };
            format!(". Use `path: .preci/out/{name}.{ext}`, and let the command write there")
        }
    };
    p.dropped = Some(format!("{} {why}", named_in(name, &spec.path)));
    Some(format!(
        "{} in {file} {why}: preci leaves it alone and reads the output{advice}",
        named_in(name, &spec.path)
    ))
}

/// The key that names a report, for a message.
pub fn named_in(check: &str, path: &Path) -> String {
    format!(
        "`report.path: {}` of `{}`",
        quoted(&path.to_string_lossy()),
        quoted(check)
    )
}

/// For a report that preci named itself: make its folder, and remove one left by an earlier run so
/// that it is never read as this run's.
pub fn clear_report(repo: &Repo, def: &CheckDef, spec: &ReportSpec) {
    let Some(path) = report_file(repo, def, spec) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::remove_file(&path);
}

/// `go test -json` writes its JSON to stdout, which the runner merges with stderr in the check's
/// log. Copy the log's JSON lines (lines that start with `{` and parse as JSON) to the report
/// path, which is where the parser reads them.
pub fn save_stdout_json(log: &Path, dest: &Path) -> std::io::Result<()> {
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir)?;
    }
    stdout_json(log, std::io::BufWriter::new(std::fs::File::create(dest)?))
}

/// The JSON lines of `log`, into `writer`.
pub fn stdout_json(log: &Path, mut writer: impl std::io::Write) -> std::io::Result<()> {
    use std::io::BufRead;
    // Streamed line by line: a test log can be far bigger than we want in memory.
    let mut reader = std::io::BufReader::new(std::fs::File::open(log)?);
    let mut raw = Vec::new();
    loop {
        raw.clear();
        if reader.read_until(b'\n', &mut raw)? == 0 {
            break;
        }
        let text = String::from_utf8_lossy(&raw);
        let line = text.trim();
        if line.starts_with('{') && serde_json::from_str::<serde_json::Value>(line).is_ok() {
            writer.write_all(line.as_bytes())?;
            writer.write_all(b"\n")?;
        }
    }
    writer.flush()
}

pub fn writes_stdout_json(spec: &ReportSpec) -> bool {
    spec.format == ReportFormat::GoTestJson
}

/// `npm test`, `pnpm run lint` and friends hide the tool behind a package.json script. When the
/// script is one plain command that `inject_reporter` knows, pass its reporter flags through
/// the package manager.
fn wrapper_inject(cwd: &Path, argv: &[String]) -> Option<(Vec<String>, ReportSpec)> {
    let Script {
        manager,
        tokens,
        after,
    } = script_of(cwd, argv)?;
    let (injected, spec) = preci_digest::inject_reporter(&tokens)?;
    let extras = inserted(&tokens, &injected);
    if extras.is_empty() {
        return None;
    }
    let mut out = argv.to_vec();
    // npm needs `--` to hand flags to the script; the others pass trailing flags through.
    if manager == "npm" && !after.iter().any(|a| a == "--") {
        out.push("--".to_string());
    }
    out.extend(extras);
    Some((out, spec))
}

/// The one plain command that a package.json script stands for.
pub struct Script<'a> {
    /// `npm`, `pnpm`, `yarn` or `bun`.
    pub manager: &'a str,
    pub tokens: Vec<String>,
    /// The arguments behind the script's name.
    pub after: &'a [String],
}

/// What `npm run lint` and friends run, when that is one command without shell characters.
pub fn script_of<'a>(cwd: &Path, argv: &'a [String]) -> Option<Script<'a>> {
    let manager = tool_stem(argv.first()?);
    if !matches!(manager, "npm" | "pnpm" | "yarn" | "bun") {
        return None;
    }
    let rest = &argv[1..];
    let (script, after) = match rest.first().map(String::as_str)? {
        "test" | "t" => ("test", &rest[1..]),
        "run" | "run-script" => (rest.get(1)?.as_str(), &rest[2..]),
        _ => return None,
    };
    let text = std::fs::read_to_string(cwd.join("package.json")).ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    let command = json.get("scripts")?.get(script)?.as_str()?;
    if command.contains(['&', '|', ';', '<', '>', '$', '`', '(', ')', '"', '\'']) {
        return None;
    }
    let tokens: Vec<String> = command.split_whitespace().map(str::to_string).collect();
    if tokens.first()?.contains('=') {
        return None;
    }
    Some(Script {
        manager,
        tokens,
        after,
    })
}

/// The items of `new` that are not part of `old`, given that `new` is `old` with items inserted.
pub(crate) fn inserted(old: &[String], new: &[String]) -> Vec<String> {
    let mut i = 0;
    let mut extra = Vec::new();
    for item in new {
        if old.get(i) == Some(item) {
            i += 1;
        } else {
            extra.push(item.clone());
        }
    }
    extra
}

pub fn tool_stem(arg: &str) -> &str {
    let base = arg.rsplit(['/', '\\']).next().unwrap_or(arg);
    for ext in [".exe", ".cmd", ".bat"] {
        if let Some(stem) = base.strip_suffix(ext) {
            return stem;
        }
    }
    base
}

/// A command that prints `message` to stderr and exits 1, so a problem of ours shows up as the
/// check's own failure, in its log and in the digest.
fn failing_command(message: &str) -> Vec<String> {
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "preci".to_string());
    vec![exe, "internal-fail".to_string(), message.to_string()]
}

/// What to start for the program `name`, for a command in `cwd` that gets only the variables in `env`.
pub(crate) fn program_in(cwd: &Path, name: &str, env: &Env) -> Option<String> {
    let mut run = vec![name.to_string()];
    resolve_program(cwd, &mut run, &BTreeMap::new(), Some(env)).ok()?;
    run.pop()
}

/// Here the system looks in the PATH that the command gets.
#[cfg(not(windows))]
fn resolve_program(
    _cwd: &Path,
    _run: &mut [String],
    _own: &BTreeMap<String, String>,
    _env: Option<&Env>,
) -> Result<(), NotStarted> {
    Ok(())
}

/// On Windows a program name like `npm` is really `npm.cmd`, which `CreateProcess` does not find
/// by itself, and an extensionless script such as `bin/ci` runs through the `sh` that comes with
/// Git for Windows.
///
/// With `env` this is the only look: Rust would go on in the PATH of preci when the one of the command
/// doesn't have the program. `own` are the variables that the check sets itself.
#[cfg(windows)]
fn resolve_program(
    cwd: &Path,
    run: &mut Vec<String>,
    own: &BTreeMap<String, String>,
    env: Option<&Env>,
) -> Result<(), NotStarted> {
    let Some(first) = run.first().cloned() else {
        return Ok(());
    };
    let path = match env {
        Some(env) => path_of(own, env),
        None => std::env::var_os("PATH").unwrap_or_default(),
    };
    let has_dir = first.contains(['/', '\\']);
    let has_ext = Path::new(&first).extension().is_some();
    if has_dir {
        let script = cwd.join(&first);
        if !has_ext && starts_with_shebang(&script) {
            let sh = find_sh(cwd, &path).ok_or_else(|| NotStarted {
                program: "sh".into(),
                reason: format!(
                    "`{first}` is a shell script and `sh`, which runs it, is not installed"
                ),
                fix: "Install Git for Windows, which has it: `winget install Git.Git`".into(),
            })?;
            run[0] = first.replace('\\', "/");
            run.insert(0, sh.to_string_lossy().into_owned());
        }
        return Ok(());
    }
    // The runner starts git's own bash for these. The first one in the PATH can be WSL.
    if ["bash", "sh"].contains(&first.to_ascii_lowercase().as_str()) {
        return Ok(());
    }
    let found = match (has_ext, env) {
        (false, _) => search_path(&first, cwd, &path),
        (true, Some(_)) => {
            search_path_for(&[&first], cwd, &path).or_else(|| search_path(&first, cwd, &path))
        }
        (true, None) => None,
    };
    match found {
        Some(found) => run[0] = found.to_string_lossy().into_owned(),
        None if env.is_some() => return Err(NotStarted::not_installed(&first)),
        None => {}
    }
    Ok(())
}

#[cfg(windows)]
fn starts_with_shebang(path: &Path) -> bool {
    use std::io::Read;
    let mut buf = [0u8; 2];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_ok()
        && &buf == b"#!"
}

/// The PATH of a command that gets `env`, and over it what the check sets itself. The folders where
/// Windows has its own programs always count.
#[cfg(windows)]
fn path_of(own: &BTreeMap<String, String>, env: &Env) -> OsString {
    let is_path = |name: &str| name.eq_ignore_ascii_case("PATH");
    let set = own.iter().find(|(name, _)| is_path(name));
    let set = set.map(|(_, value)| OsString::from(value));
    let given = || {
        env.iter()
            .find(|(name, _)| name.to_str().is_some_and(is_path))
    };
    let mut path = set
        .or_else(|| given().map(|(_, value)| value.clone()))
        .unwrap_or_default();
    if let Some(windows) = std::env::var_os("SystemRoot").map(PathBuf::from) {
        for dir in [windows.join("System32"), windows] {
            path.push(";");
            path.push(dir);
        }
    }
    path
}

#[cfg(windows)]
fn search_path(name: &str, cwd: &Path, path: &OsStr) -> Option<PathBuf> {
    let names = [".exe", ".cmd", ".bat", ".com"].map(|ext| format!("{name}{ext}"));
    search_path_for(&names.each_ref().map(String::as_str), cwd, path)
}

/// The first file with one of these names in a folder of `path`. A relative folder is one below `cwd`,
/// where the command starts.
#[cfg(windows)]
fn search_path_for(names: &[&str], cwd: &Path, path: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .flat_map(|dir| names.iter().map(move |name| cwd.join(&dir).join(name)))
        .find(|file| file.is_file())
}

/// `sh.exe` from Git for Windows: next to `git`'s own install, else on PATH.
#[cfg(windows)]
fn find_sh(cwd: &Path, path: &OsStr) -> Option<PathBuf> {
    ["usr/bin/sh.exe", "bin/sh.exe"]
        .iter()
        .find_map(|p| preci_core::git::program_of_git(p))
        .or_else(|| search_path("sh", cwd, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    fn package(dir: &Path, scripts: &str) {
        std::fs::write(
            dir.join("package.json"),
            format!("{{\"scripts\": {scripts}}}"),
        )
        .unwrap();
    }

    #[test]
    fn npm_test_gets_vitest_reporter_flags_after_dashdash() {
        let dir = tempfile::tempdir().unwrap();
        package(dir.path(), r#"{"test": "vitest run"}"#);
        let (argv, spec) = wrapper_inject(dir.path(), &v(&["npm", "test"])).unwrap();
        assert_eq!(
            argv,
            v(&[
                "npm",
                "test",
                "--",
                "--reporter=default",
                "--reporter=junit",
                "--outputFile=.preci/out/vitest-junit.xml"
            ])
        );
        assert_eq!(spec.format, ReportFormat::Junit);
    }

    #[test]
    fn yarn_run_passes_flags_without_dashdash() {
        let dir = tempfile::tempdir().unwrap();
        package(dir.path(), r#"{"lint": "eslint ."}"#);
        let (argv, spec) = wrapper_inject(dir.path(), &v(&["yarn", "run", "lint"])).unwrap();
        assert_eq!(argv[..3], v(&["yarn", "run", "lint"])[..]);
        assert!(argv.contains(&"--format=json".to_string()));
        assert_eq!(spec.format, ReportFormat::EslintJson);
    }

    /// preci's own report name can be taken by a file that the repo has committed.
    #[test]
    fn a_tracked_file_under_preci_s_own_report_name_gets_another_name() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = preci_testkit::sandboxed("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        std::fs::create_dir_all(dir.path().join(".preci/out")).unwrap();
        std::fs::write(dir.path().join(".preci/out/vitest-junit.xml"), "mine").unwrap();
        git(&["add", "-f", "."]);
        package(dir.path(), r#"{"test": "vitest run"}"#);
        let repo = Repo::discover(dir.path()).unwrap().unwrap();
        let orig = preci_core::config::parse_config("checks: { t: { run: [npm, test] } }")
            .unwrap()
            .checks
            .swap_remove("t")
            .unwrap();
        let mut p = prepare(dir.path(), &orig, None);
        assert_eq!(
            guard_report(&repo, "t", ".preci.yml", &orig, &mut p, &[]),
            None
        );
        let report = p
            .report
            .unwrap()
            .path
            .display()
            .to_string()
            .replace('\\', "/");
        assert_eq!(report, ".preci/out/preci1-vitest-junit.xml");
        let args = p.def.run.join(" ");
        assert!(
            args.contains("--outputFile=.preci/out/preci1-vitest-junit.xml"),
            "{args}"
        );
    }

    #[test]
    fn a_report_name_of_preci_s_own_that_can_not_be_replaced_is_said() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = preci_testkit::sandboxed("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        let out = dir.path().join(".preci/out");
        std::fs::create_dir_all(&out).unwrap();
        for n in 0..10 {
            let prefix = if n == 0 {
                String::new()
            } else {
                format!("preci{n}-")
            };
            std::fs::write(out.join(format!("{prefix}vitest-junit.xml")), "mine").unwrap();
        }
        git(&["add", "-f", "."]);
        package(dir.path(), r#"{"test": "vitest run"}"#);
        let repo = Repo::discover(dir.path()).unwrap().unwrap();
        let orig = preci_core::config::parse_config("checks: { t: { run: [npm, test] } }")
            .unwrap()
            .checks
            .swap_remove("t")
            .unwrap();
        let mut p = prepare(dir.path(), &orig, None);
        let said = guard_report(&repo, "t", ".preci.yml", &orig, &mut p, &[]).unwrap_or_default();
        assert!(said.contains("vitest-junit.xml"), "{said}");
        assert!(p.report.is_none());
    }

    #[test]
    fn compound_scripts_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        package(dir.path(), r#"{"test": "tsc && vitest run"}"#);
        assert!(wrapper_inject(dir.path(), &v(&["npm", "test"])).is_none());
    }

    #[test]
    fn scripts_that_pick_their_own_reporter_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        package(dir.path(), r#"{"test": "vitest run --reporter=dot"}"#);
        assert!(wrapper_inject(dir.path(), &v(&["npm", "test"])).is_none());
    }

    #[test]
    fn unknown_tools_and_missing_scripts_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        package(dir.path(), r#"{"test": "mocha"}"#);
        assert!(wrapper_inject(dir.path(), &v(&["npm", "test"])).is_none());
        assert!(wrapper_inject(dir.path(), &v(&["npm", "run", "nope"])).is_none());
        assert!(wrapper_inject(dir.path(), &v(&["make", "test"])).is_none());
    }

    #[test]
    fn stdout_json_keeps_only_json_lines() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("check.log");
        std::fs::write(
            &log,
            "warning: noise\n{\"Action\":\"run\",\"Test\":\"T\"}\n{not json}\n{\"Action\":\"pass\"}\n",
        )
        .unwrap();
        let dest = dir.path().join(".preci/out/go.json");
        save_stdout_json(&log, &dest).unwrap();
        let text = std::fs::read_to_string(dest).unwrap();
        assert_eq!(
            text,
            "{\"Action\":\"run\",\"Test\":\"T\"}\n{\"Action\":\"pass\"}\n"
        );
    }

    #[test]
    fn go_test_gets_json_flag() {
        let dir = tempfile::tempdir().unwrap();
        let p = prepare(
            dir.path(),
            &preci_core::config::parse_config(
                "checks:\n  t:\n    run: [go, test, ./...]\n    kind: test\n",
            )
            .unwrap()
            .checks["t"],
            None,
        );
        assert!(p.def.run.contains(&"-json".to_string()));
        assert!(p.report.as_ref().is_some_and(writes_stdout_json));
    }

    #[cfg(windows)]
    #[test]
    fn shebang_script_runs_through_sh_or_fails_with_a_command() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("bin")).unwrap();
        std::fs::write(dir.path().join("bin/ci"), "#!/bin/sh\necho hi\n").unwrap();
        let mut run = v(&["bin/ci", "x"]);
        match resolve_program(dir.path(), &mut run, &BTreeMap::new(), None) {
            Ok(()) => {
                assert!(run[0].to_lowercase().ends_with("sh.exe"), "{run:?}");
                assert_eq!(run[1..], v(&["bin/ci", "x"])[..]);
            }
            Err(why) => assert!(why.fix.contains("winget install Git.Git"), "{why:?}"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_shell_stays_as_written_in_any_case() {
        for name in ["bash", "BASH", "Sh"] {
            let mut run = v(&[name, "x.sh"]);
            resolve_program(Path::new("."), &mut run, &BTreeMap::new(), None).unwrap();
            assert_eq!(run, [name, "x.sh"]);
        }
    }

    #[cfg(windows)]
    #[test]
    fn cmd_shims_are_found_on_path() {
        // `git` is always installed where these tests run, and ships as git.exe.
        let mut run = v(&["git", "--version"]);
        resolve_program(Path::new("."), &mut run, &BTreeMap::new(), None).unwrap();
        assert!(run[0].to_lowercase().ends_with("git.exe"), "{run:?}");
    }
}
