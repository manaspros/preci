//! Run the shell blocks the docs mark with `<!-- run -->`.
//!
//! Each doc file that has such blocks gets its own world: a fresh copy of a fixture repo with a
//! local bare `origin`, and an empty home, config, Claude and Codex folder. Nothing under the
//! real home folder is read or written. The blocks run in order, in `sh`, at the repo root, with
//! the `preci` built from this checkout first on `PATH`.
//!
//! Markers are HTML comments, so readers never see them:
//!
//! - `<!-- fixture: NAME -->` picks the fixture (required before the first `run`).
//! - `<!-- run -->`, `<!-- run exit=1 contains="text" -->`: run the `sh` block that follows.
//! - `<!-- apply: break -->` copies a fixture overlay over the repo (the "you change some code").
//! - `<!-- replace FILE: old => new -->` makes the edit the prose asks the reader to make.
//! - `<!-- server: stub -->` starts a `preci-server` from this checkout, with a stub GitHub behind
//!   it, and sets `PRECI_SERVER` and `PRECI_SETUP_TOKEN` for the blocks.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use preci_stubs::StubGithub;
use preci_testkit::{FixtureRepo, fixture};

/// One thing a doc asks the runner to do, in the order it appears.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// `<!-- fixture: name -->`: the fixture repo the doc's commands run in.
    Fixture(String),
    /// `<!-- server: stub -->`: run a local server for the doc's commands.
    Server,
    /// `<!-- apply: break -->`: copy that fixture overlay over the repo.
    Apply(String),
    /// `<!-- replace FILE: old => new -->`: an edit the doc asks the reader to make by hand.
    Replace {
        file: String,
        old: String,
        new: String,
    },
    /// `<!-- run -->` before a `sh` block.
    Run {
        line: usize,
        script: String,
        exit: i32,
        contains: Vec<String>,
    },
}

pub fn parse(text: &str) -> Result<Vec<Step>> {
    let mut steps = Vec::new();
    let mut lines = text.lines().enumerate();
    while let Some((index, line)) = lines.next() {
        let number = index + 1;
        let Some(marker) = line
            .trim()
            .strip_prefix("<!--")
            .and_then(|l| l.strip_suffix("-->"))
            .map(str::trim)
        else {
            continue;
        };
        let bad = || anyhow!("line {number}: cannot read the marker `{marker}`");
        if let Some(name) = marker.strip_prefix("fixture:") {
            steps.push(Step::Fixture(name.trim().to_string()));
        } else if marker.starts_with("server:") {
            if marker != "server: stub" {
                return Err(bad());
            }
            steps.push(Step::Server);
        } else if let Some(name) = marker.strip_prefix("apply:") {
            steps.push(Step::Apply(name.trim().to_string()));
        } else if let Some(rest) = marker.strip_prefix("replace ") {
            let (file, edit) = rest.split_once(": ").ok_or_else(bad)?;
            let (old, new) = edit.split_once(" => ").ok_or_else(bad)?;
            steps.push(Step::Replace {
                file: file.trim().to_string(),
                old: old.to_string(),
                new: new.to_string(),
            });
        } else if marker == "run" || marker.starts_with("run ") {
            let (exit, contains) = run_options(&marker[3..]).ok_or_else(bad)?;
            if lines.next().map(|(_, l)| l.trim()) != Some("```sh") {
                bail!("line {number}: `run` must be followed by a ```sh block");
            }
            let mut script = String::new();
            loop {
                let (_, body) = lines
                    .next()
                    .ok_or_else(|| anyhow!("line {number}: the ```sh block is not closed"))?;
                if body.trim() == "```" {
                    break;
                }
                script.push_str(body);
                script.push('\n');
            }
            steps.push(Step::Run {
                line: number,
                script,
                exit,
                contains,
            });
        }
    }
    Ok(steps)
}

/// `exit=1 contains="a b"`, in any order.
fn run_options(mut rest: &str) -> Option<(i32, Vec<String>)> {
    let (mut exit, mut contains) = (0, Vec::new());
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return Some((exit, contains));
        }
        if let Some(tail) = rest.strip_prefix("contains=\"") {
            let (text, tail) = tail.split_once('"')?;
            contains.push(text.to_string());
            rest = tail;
        } else {
            let tail = rest.strip_prefix("exit=")?;
            let (code, tail) = tail.split_once(' ').unwrap_or((tail, ""));
            exit = code.parse().ok()?;
            rest = tail;
        }
    }
}

/// Every Markdown file whose commands are checked.
fn doc_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut files: Vec<PathBuf> = ["README.md", "CONTRIBUTING.md", "SECURITY.md"]
        .iter()
        .map(|f| root.join(f))
        .filter(|f| f.is_file())
        .collect();
    let mut dirs = vec![root.join("docs")];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).with_context(|| format!("{}", dir.display()))? {
            let path = entry?.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "md") {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

/// Build a debug binary (only debug builds honor `PRECI_HOME`) and return its path.
fn build(root: &Path, package: &str, bin: &str) -> Result<PathBuf> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.args(["build", "-p", package, "--bin", bin])
        .args(["--message-format=json-render-diagnostics"])
        .current_dir(root)
        .stderr(std::process::Stdio::inherit());
    let out = preci_testkit::as_from_a_shell(&mut cmd).output()?;
    if !out.status.success() {
        bail!("could not build {bin}");
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|m| m["target"]["name"] == bin)
        .filter_map(|m| m["executable"].as_str().map(PathBuf::from))
        .next_back()
        .ok_or_else(|| anyhow!("cargo did not say where it put {bin}"))
}

/// The POSIX shell. On Windows it is the one that ships with git, not WSL's `bash`.
fn shell() -> Result<PathBuf> {
    if !cfg!(windows) {
        return Ok(PathBuf::from("sh"));
    }
    let out = Command::new("git").arg("--exec-path").output()?;
    let exec = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    exec.ancestors()
        .map(|dir| dir.join("bin").join("sh.exe"))
        .find(|sh| sh.is_file())
        .ok_or_else(|| anyhow!("could not find sh.exe in the git install"))
}

/// One doc's throwaway repo, home and config folders.
struct World {
    repo: FixtureRepo,
    env: Vec<(&'static str, std::ffi::OsString)>,
    server: Option<Server>,
    path: std::ffi::OsString,
    /// Holds the folders above. It sits under `target/`: `preci add codex` refuses a preci path
    /// with characters such as the `~` in a Windows runner's temp folder.
    dir: PathBuf,
}

/// A `preci-server` for one doc, with a stub in place of GitHub.
struct Server {
    child: Child,
    _github: StubGithub,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for World {
    fn drop(&mut self) {
        // The server holds files in the folder, so it stops first.
        self.server = None;
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl World {
    fn new(name: &str, preci: &Path, number: usize) -> Result<World> {
        let target = preci.parent().context("preci has no parent folder")?;
        let dir = target.join(format!("xtask-docs-{}-{number}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for sub in [
            "bin", "home", "config", "claude", "codex", "copilot", "appdata",
        ] {
            fs::create_dir_all(dir.join(sub))?;
        }
        let binary = preci.file_name().context("preci has no file name")?;
        fs::copy(preci, dir.join("bin").join(binary))?;
        fs::write(
            dir.join("gitconfig"),
            "[user]\n\tname = preci docs\n\temail = docs@preci.invalid\n[core]\n\tautocrlf = false\n",
        )?;

        let repo = fixture(name);
        let env: [(&'static str, PathBuf); 10] = [
            ("HOME", dir.join("home")),
            ("USERPROFILE", dir.join("home")),
            ("PRECI_HOME", dir.join("home")),
            ("PRECI_CONFIG_DIR", dir.join("config")),
            ("XDG_CONFIG_HOME", dir.join("config")),
            ("APPDATA", dir.join("appdata")),
            ("CLAUDE_CONFIG_DIR", dir.join("claude")),
            ("CODEX_HOME", dir.join("codex")),
            ("COPILOT_HOME", dir.join("copilot")),
            ("GIT_CONFIG_GLOBAL", dir.join("gitconfig")),
        ];
        let env = env
            .into_iter()
            .map(|(name, path)| (name, path.into_os_string()))
            .collect();
        let old = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(
            std::iter::once(dir.join("bin")).chain(std::env::split_paths(&old)),
        )?;
        let world = World {
            repo,
            env,
            path,
            dir,
            server: None,
        };
        // An `origin` set up the way a clone leaves it.
        let remote = world.dir.join("remote.git");
        let remote = remote.to_str().context("the target path is not UTF-8")?;
        world.git(&["init", "-q", "--bare", "-b", "main", remote])?;
        world.git(&["remote", "add", "origin", remote])?;
        world.git(&["push", "-q", "-u", "origin", "main"])?;
        world.git(&["remote", "set-head", "origin", "main"])?;
        Ok(world)
    }

    fn command(&self, program: &Path) -> Command {
        let mut cmd = Command::new(program);
        cmd.current_dir(self.repo.dir.path())
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .env("PATH", &self.path)
            .env("GIT_CONFIG_NOSYSTEM", "1");
        // These switch preci to its agent output, or point git somewhere else.
        let others = [
            "GROK_HOME",
            "QWEN_HOME",
            "GIT_DIR",
            "GIT_WORK_TREE",
            "PRECI_BUNDLE_KEY",
        ];
        for name in preci_core::agent::variables().chain(others) {
            cmd.env_remove(name);
        }
        cmd
    }

    /// Start `server` on a free port and give the blocks its address and setup token.
    fn start_server(&mut self, server: &Path) -> Result<()> {
        let github = StubGithub::start();
        let log = self.dir.join("server.log");
        let child = self
            .command(server)
            .env("PRECI_DATA", self.dir.join("server"))
            .env("PRECI_LISTEN", "127.0.0.1:0")
            .env("PRECI_GITHUB_URL", github.url())
            .env("PRECI_GITHUB_API_URL", github.url())
            .env_remove("PRECI_PUBLIC_URL")
            .env_remove("PRECI_DATABASE_URL")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(fs::File::create(&log)?)
            .spawn()
            .context("could not start preci-server")?;
        let mut server = Server {
            child,
            _github: github,
        };
        let out = server.child.stdout.take().context("no server output")?;
        let mut line = String::new();
        BufReader::new(out).read_line(&mut line)?;
        let (url, token) = line
            .trim()
            .strip_prefix("Open ")
            .and_then(|l| l.strip_suffix(" to finish setup"))
            .and_then(|l| l.split_once("/setup?token="))
            .ok_or_else(|| {
                anyhow!(
                    "preci-server did not print its setup link: {}",
                    fs::read_to_string(&log).unwrap_or_default()
                )
            })?;
        self.env.push(("PRECI_SERVER", url.into()));
        self.env.push(("PRECI_SETUP_TOKEN", token.into()));
        self.server = Some(server);
        Ok(())
    }

    fn git(&self, args: &[&str]) -> Result<()> {
        let out = self.command(Path::new("git")).args(args).output()?;
        if !out.status.success() {
            bail!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Ok(())
    }

    fn step(&self, step: &Step, sh: &Path) -> Result<()> {
        match step {
            Step::Fixture(_) => bail!("a doc may name only one fixture"),
            Step::Server => bail!("a doc may start only one server"),
            Step::Apply(overlay) => match overlay.as_str() {
                "break" => self.repo.apply_break(false),
                "fix" => self.repo.apply_fix(false),
                other => bail!("there is no overlay called {other}"),
            },
            Step::Replace { file, old, new } => {
                let path = self.repo.dir.path().join(file);
                let text = fs::read_to_string(&path).with_context(|| file.clone())?;
                if !text.contains(old) {
                    bail!("{file} does not contain `{old}`");
                }
                fs::write(&path, text.replacen(old, new, 1))?;
            }
            Step::Run {
                line,
                script,
                exit,
                contains,
            } => {
                let out = self
                    .command(sh)
                    .arg("-c")
                    .arg(format!("exec 2>&1\nset -e\n{script}"))
                    .output()?;
                let printed = String::from_utf8_lossy(&out.stdout);
                let code = out.status.code();
                if code != Some(*exit) {
                    bail!("line {line}: expected exit {exit}, got {code:?}\n{script}\n{printed}");
                }
                if let Some(missing) = contains.iter().find(|c| !printed.contains(c.as_str())) {
                    bail!("line {line}: the output has no `{missing}`\n{script}\n{printed}");
                }
                println!("  line {line}: exit {exit}");
            }
        }
        Ok(())
    }
}

pub fn check_commands(root: &Path) -> Result<()> {
    let mut runner = Runner::new(root)?;
    let mut ran = 0;
    for (number, file) in doc_files(root)?.iter().enumerate() {
        ran += runner.run(file, number)?;
    }
    if ran == 0 {
        bail!("no doc has a `<!-- run -->` block, so nothing was checked");
    }
    println!("docs: {ran} command blocks ran as written");
    Ok(())
}

/// The binaries the docs use, built when a doc first needs them.
struct Runner {
    root: PathBuf,
    sh: PathBuf,
    preci: Option<PathBuf>,
    server: Option<PathBuf>,
}

impl Runner {
    fn new(root: &Path) -> Result<Runner> {
        Ok(Runner {
            root: root.to_path_buf(),
            sh: shell()?,
            preci: None,
            server: None,
        })
    }

    /// Run the marked blocks of one doc and return how many ran.
    fn run(&mut self, file: &Path, number: usize) -> Result<usize> {
        let name = file
            .strip_prefix(&self.root)
            .unwrap_or(file)
            .display()
            .to_string();
        let steps = parse(&fs::read_to_string(file)?).with_context(|| name.clone())?;
        let Some(first_run) = steps.iter().position(|s| matches!(s, Step::Run { .. })) else {
            return Ok(0);
        };
        let fixture_at = steps[..first_run]
            .iter()
            .position(|s| matches!(s, Step::Fixture(_)))
            .ok_or_else(|| anyhow!("{name}: name a fixture before the first `run`"))?;
        let Step::Fixture(fixture_name) = &steps[fixture_at] else {
            unreachable!("position() found a fixture step")
        };
        if self.preci.is_none() {
            self.preci = Some(build(&self.root, "preci-cli", "preci")?);
        }
        let preci = self.preci.as_deref().context("preci was just built")?;
        println!("{name}");
        let mut world = World::new(fixture_name, preci, number)?;
        let server_at = steps.iter().position(|s| *s == Step::Server);
        if server_at.is_some() {
            if self.server.is_none() {
                self.server = Some(build(&self.root, "preci-server", "preci-server")?);
            }
            let server = self
                .server
                .as_deref()
                .context("the server was just built")?;
            world.start_server(server).with_context(|| name.clone())?;
        }
        let mut ran = 0;
        for (i, step) in steps.iter().enumerate() {
            if i != fixture_at && Some(i) != server_at {
                world.step(step, &self.sh).with_context(|| name.clone())?;
                ran += usize::from(matches!(step, Step::Run { .. }));
            }
        }
        Ok(ran)
    }
}

#[cfg(test)]
/// Every `preci` command line a doc shows, marked to run or not: the line number, the words, and
/// whether it sits in a code block. A mention in the text may leave out arguments.
fn shown_commands(text: &str) -> Vec<(usize, Vec<String>, bool)> {
    let mut found = Vec::new();
    // `Some(true)` inside a block of commands, `Some(false)` inside a block of anything else.
    let mut block: Option<bool> = None;
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if let Some(language) = line.strip_prefix("```") {
            block = match block {
                Some(_) => None,
                None => Some(matches!(
                    language,
                    "sh" | "bash" | "shell" | "console" | "powershell" | "yaml"
                )),
            };
            continue;
        }
        match block {
            Some(true) => {
                let line = line.strip_prefix("- ").unwrap_or(line);
                let line = line.strip_prefix("run: ").unwrap_or(line);
                let line = line.strip_prefix("$ ").unwrap_or(line);
                for words in commands_in(line) {
                    found.push((index + 1, words, true));
                }
            }
            Some(false) => {}
            None => {
                for span in line.split('`').skip(1).step_by(2) {
                    for words in commands_in(span) {
                        found.push((index + 1, words, false));
                    }
                }
            }
        }
    }
    found
}

#[cfg(test)]
/// The `preci ...` commands in a shell line, as words.
fn commands_in(line: &str) -> Vec<Vec<String>> {
    // A placeholder such as `<run>` becomes a value, and an optional `[...]` part is left out.
    let mut plain = String::new();
    let mut rest = line;
    while let Some(start) = rest.find(['<', '[']) {
        let (close, stand_in) = if rest[start..].starts_with('<') {
            ('>', "1")
        } else {
            (']', "")
        };
        let Some(end) = rest[start..].find(close) else {
            break;
        };
        plain.push_str(&rest[..start]);
        plain.push_str(stand_in);
        rest = &rest[start + end + 1..];
    }
    plain.push_str(rest);

    let mut commands: Vec<Vec<String>> = vec![Vec::new()];
    let mut word = String::new();
    let mut quote = None;
    for c in plain.chars().chain([';']) {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => word.push(c),
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '#' && word.is_empty() => break,
            None if c.is_whitespace() || matches!(c, '|' | ';' | '&') => {
                if !word.is_empty() {
                    let done = std::mem::take(&mut word);
                    if let Some(command) = commands.last_mut() {
                        command.push(done);
                    }
                }
                if !c.is_whitespace() {
                    commands.push(Vec::new());
                }
            }
            None => word.push(c),
        }
    }
    if !word.is_empty()
        && let Some(command) = commands.last_mut()
    {
        command.push(word);
    }
    commands.retain(|words| {
        words.first().is_some_and(|w| w == "preci")
            && words
                .get(1)
                .is_some_and(|w| w.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '-'))
    });
    commands
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    #[test]
    fn markers_become_steps_in_order() {
        let text = "<!-- fixture: python-pytest -->\n\n<!-- replace .preci.yml: mode: warn => mode: block -->\n<!-- apply: break -->\n<!-- run exit=1 contains=\"preci ✗\" contains=\"NEW\" -->\n```sh\ngit push\n```\n\n```sh\nnot marked\n```\n";
        assert_eq!(
            parse(text).unwrap(),
            vec![
                Step::Fixture("python-pytest".into()),
                Step::Replace {
                    file: ".preci.yml".into(),
                    old: "mode: warn".into(),
                    new: "mode: block".into(),
                },
                Step::Apply("break".into()),
                Step::Run {
                    line: 5,
                    script: "git push\n".into(),
                    exit: 1,
                    contains: vec!["preci ✗".into(), "NEW".into()],
                },
            ]
        );
    }

    fn root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
    }

    #[test]
    fn the_server_marker_is_read() {
        assert_eq!(parse("<!-- server: stub -->").unwrap(), vec![Step::Server]);
        assert!(parse("<!-- server: real -->").is_err());
    }

    #[test]
    fn commands_are_found_in_blocks_and_in_text() {
        let text = "Run `preci log <run> test` or `preci add`.\n```sh\necho x | preci hook claude stop # why\n```\n```text\npreci: an output line\n```\n";
        let words = |w: &str| w.split(' ').map(String::from).collect::<Vec<_>>();
        assert_eq!(
            shown_commands(text),
            vec![
                (1, words("preci log 1 test"), false),
                (1, words("preci add"), false),
                (3, words("preci hook claude stop"), true),
            ]
        );
    }

    /// The team and self-host guides, run as written. `--check-commands` runs every doc.
    #[test]
    fn the_team_and_self_host_guides_run() {
        let root = root();
        let mut runner = Runner::new(&root).unwrap();
        for (number, page) in ["team.md", "org-self-host.md"].into_iter().enumerate() {
            let file = root.join("docs/getting-started").join(page);
            let ran = runner.run(&file, 900 + number).unwrap();
            assert!(ran > 0, "{page} has no marked block");
        }
    }

    /// Every `preci ...` in the docs parses, marked to run or not. The design and plan folders
    /// describe what was intended and are left out.
    #[test]
    fn docs_commands_exist() {
        let root = root();
        let mut files = doc_files(&root).unwrap();
        files.push(root.join("templates/migration/README.md"));
        // A page that is moved or left out would not be read at all.
        for page in [
            "docs/build-hosts.md",
            "docs/editors/vscode.md",
            "docs/getting-started/bitbucket.md",
            "docs/getting-started/github-enterprise.md",
            "docs/getting-started/gitlab.md",
            "docs/getting-started/kubernetes.md",
        ] {
            assert!(files.contains(&root.join(page)), "{page} is not read");
        }
        let mut checked = 0;
        let mut wrong = Vec::new();
        for file in files {
            let path = file.to_string_lossy().replace('\\', "/");
            if path.contains("/docs/design/") || path.contains("/docs/plans/") {
                continue;
            }
            let text = fs::read_to_string(&file).unwrap();
            for (line, words, in_block) in shown_commands(&text) {
                checked += 1;
                let e = match preci_cli::cmd::Cli::try_parse_from(&words) {
                    // `preci run` only parses a command to refuse it.
                    Ok(cli) => {
                        if let Some(preci_cli::cmd::Commands::Run(args)) = cli.command
                            && !args.command.is_empty()
                        {
                            wrong.push(format!("{path}:{line}: {}", words.join(" ")));
                        }
                        continue;
                    }
                    Err(e) => e,
                };
                use clap::error::ErrorKind as Kind;
                let fine = match e.kind() {
                    Kind::DisplayHelp | Kind::DisplayVersion => true,
                    Kind::MissingRequiredArgument
                    | Kind::MissingSubcommand
                    | Kind::DisplayHelpOnMissingArgumentOrSubcommand => !in_block,
                    // `preci hook <agent>` in running text: the placeholder is a subcommand.
                    Kind::InvalidSubcommand => !in_block && words.last().is_some_and(|w| w == "1"),
                    _ => false,
                };
                if !fine {
                    wrong.push(format!("{path}:{line}: {}", words.join(" ")));
                }
            }
        }
        assert!(checked > 30, "only {checked} commands were found");
        assert!(wrong.is_empty(), "not commands:\n{}", wrong.join("\n"));
    }

    #[test]
    fn a_marker_without_a_block_is_an_error() {
        assert!(parse("<!-- run -->\nsome prose\n").is_err());
        assert!(parse("<!-- run -->\n```sh\nnever closed\n").is_err());
        assert!(parse("<!-- run bogus=1 -->\n```sh\nx\n```\n").is_err());
    }
}
