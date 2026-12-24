//! Turning a check definition into the command that actually runs: reporter flags, the program
//! to start, and where its structured report ends up.

use std::path::{Path, PathBuf};

use preci_core::config::{CheckDef, ReportFormat, ReportSpec};
use preci_core::report::NotStarted;

/// A check ready to execute, plus the report it will leave behind (if we know of one).
pub struct Prepared {
    pub def: CheckDef,
    pub report: Option<ReportSpec>,
    /// preci asked for the report, so its path is only a pattern: see [`with_own_report`].
    pub own_report: bool,
    /// Set when a program the check needs is known to be missing; `def` then only says so.
    pub not_started: Option<NotStarted>,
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
pub fn prepare(root: &Path, orig: &CheckDef) -> Prepared {
    let mut def = orig.clone();
    let cwd = cwd_of(root, orig);
    let mut not_started = None;
    let mut own_report = false;
    if !def.shell {
        if def.report.is_none()
            && let Some((argv, spec)) =
                preci_digest::inject_reporter(&def.run).or_else(|| wrapper_inject(&cwd, &def.run))
        {
            def.run = argv;
            def.report = Some(spec);
            own_report = true;
        }
        if let Err(why) = resolve_program(&cwd, &mut def.run) {
            def.run = failing_command(&format!("preci: {}. {}.", why.reason, why.fix));
            not_started = Some(why);
        }
    }
    let report = def.report.clone();
    Prepared {
        def,
        report,
        own_report,
        not_started,
    }
}

/// [`prepare`] for a command whose output nobody parses: only the program is looked up.
pub fn prepare_plain(root: &Path, orig: &CheckDef) -> Prepared {
    let mut def = orig.clone();
    let looked_up = match def.shell {
        true => Ok(()),
        false => resolve_program(&cwd_of(root, orig), &mut def.run),
    };
    Prepared {
        def,
        report: None,
        own_report: false,
        not_started: looked_up.err(),
    }
}

/// `def` for one run, with a report file that no other run writes to: another check can use the same
/// tool. `spec` is the report that [`prepare`] asked for.
pub fn with_own_report(def: &CheckDef, spec: &ReportSpec) -> (CheckDef, ReportSpec) {
    let pattern = spec.path.to_string_lossy().replace('\\', "/");
    let (folder, file) = pattern.rsplit_once('/').unwrap_or((".", &pattern));
    let own = format!("{folder}/{}/{file}", crate::pipeline::new_run_id());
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

/// Remove the reports of runs that were killed.
pub fn sweep_reports(cwd: &Path) {
    let day = std::time::Duration::from_secs(24 * 60 * 60);
    let folders = std::fs::read_dir(cwd.join(".preci").join("out"));
    for entry in folders.into_iter().flatten().flatten() {
        let old = entry.metadata().is_ok_and(|about| {
            let age = about.modified().ok().and_then(|at| at.elapsed().ok());
            about.is_dir() && age.is_some_and(|age| age > day)
        });
        if old && entry.file_name().to_string_lossy().starts_with("r_") {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Where the report will be written, as an absolute path.
pub fn report_path(cwd: &Path, spec: &ReportSpec) -> PathBuf {
    cwd.join(&spec.path)
}

/// Make the report's folder, and remove a report left by an earlier run so it is never read as
/// this run's.
pub fn clear_report(cwd: &Path, spec: &ReportSpec) {
    let path = report_path(cwd, spec);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::remove_file(&path);
}

/// `go test -json` writes its JSON to stdout, which the runner merges with stderr in the check's
/// log. Copy the log's JSON lines (lines that start with `{` and parse as JSON) to the report
/// path, which is where the parser reads them.
pub fn save_stdout_json(log: &Path, dest: &Path) -> std::io::Result<()> {
    use std::io::{BufRead, Write};
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Streamed line by line: a test log can be far bigger than we want in memory.
    let mut reader = std::io::BufReader::new(std::fs::File::open(log)?);
    let mut writer = std::io::BufWriter::new(std::fs::File::create(dest)?);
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
fn inserted(old: &[String], new: &[String]) -> Vec<String> {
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

#[cfg(not(windows))]
fn resolve_program(_cwd: &Path, _run: &mut [String]) -> Result<(), NotStarted> {
    Ok(())
}

/// On Windows a program name like `npm` is really `npm.cmd`, which `CreateProcess` does not find
/// by itself, and an extensionless script such as `bin/ci` runs through the `sh` that comes with
/// Git for Windows.
#[cfg(windows)]
fn resolve_program(cwd: &Path, run: &mut Vec<String>) -> Result<(), NotStarted> {
    let Some(first) = run.first().cloned() else {
        return Ok(());
    };
    let has_dir = first.contains(['/', '\\']);
    let has_ext = Path::new(&first).extension().is_some();
    if has_dir {
        let script = cwd.join(&first);
        if !has_ext && starts_with_shebang(&script) {
            let sh = find_sh().ok_or_else(|| NotStarted {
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
    if !has_ext && let Some(found) = search_path(&first) {
        run[0] = found.to_string_lossy().into_owned();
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

#[cfg(windows)]
fn search_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for ext in [".exe", ".cmd", ".bat", ".com"] {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// `sh.exe` from Git for Windows: next to `git`'s own install, else on PATH.
#[cfg(windows)]
fn find_sh() -> Option<PathBuf> {
    ["usr/bin/sh.exe", "bin/sh.exe"]
        .iter()
        .find_map(|p| preci_core::git::program_of_git(p))
        .or_else(|| search_path("sh"))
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
        match resolve_program(dir.path(), &mut run) {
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
            resolve_program(Path::new("."), &mut run).unwrap();
            assert_eq!(run, [name, "x.sh"]);
        }
    }

    #[cfg(windows)]
    #[test]
    fn cmd_shims_are_found_on_path() {
        // `git` is always installed where these tests run, and ships as git.exe.
        let mut run = v(&["git", "--version"]);
        resolve_program(Path::new("."), &mut run).unwrap();
        assert!(run[0].to_lowercase().ends_with("git.exe"), "{run:?}");
    }
}
