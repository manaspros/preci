//! Does a shell command push code or open a pull request?
//!
//! The command is split into simple commands on `&&`, `||`, `;`, `|`, `&`, line breaks and
//! parentheses/braces (outside quotes), each is split into words with shell quoting, and the
//! first real word decides: `git [global options] push`, or `gh [global options] pr create`. Behind
//! a program that preci doesn't know, the first `git` or `gh` decides.
//! Text inside quotes is never a command, so `echo "git push"` does not match. Command
//! substitutions (`$(...)` even inside double quotes, and backticks in POSIX shells), `bash -c`,
//! `pwsh -Command`, `cmd /c`, `eval` and `iex` strings are looked into, and so is a text that `echo`
//! pipes into a shell. Comments are left out, and so is the text of a here-document, unless a shell
//! reads it. A text that can't be read to its end, such as one with an open quote, is looked at line
//! by line: a push that is missed goes out unchecked.

use preci_core::config::Trigger;

/// Which shell syntax the command is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    /// Claude Code's `Bash` tool: a backtick starts a command substitution.
    Posix,
    /// The `PowerShell` tool: a backtick is the escape character.
    PowerShell,
}

/// Which branches a `git push` sends, as far as its words tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sends {
    /// Those of [`TriggerMatch::sources`], or what git is set up to send when there are none.
    Named,
    /// All of them, or all that match a pattern: `--all`, `--mirror`, `:`, `refs/heads/*`.
    Every,
    /// None: it deletes, sends only tags, or is a dry run.
    Nothing,
}

/// What a matching command does, and in which folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerMatch {
    pub trigger: Trigger,
    /// The folder that `cd <dir>` and `git -C <dir>` lead to, as written (it may be relative, and
    /// start with `~`). `None`: the one the command starts in.
    pub dir: Option<String>,
    /// The folder can't be known before the command runs, as in `cd "$DIR"`. `dir` means nothing.
    pub elsewhere: bool,
    /// Nothing that comes before can change the last commit. `false` in doubt.
    pub settled: bool,
    /// The command pushes from another folder as well.
    pub more: bool,
    /// For `git push`: the first plain word after `push` (the remote, `origin` in
    /// `git push -u origin main`). `None` when the command names none.
    pub remote: Option<String>,
    /// For `git push`: the local side of each refspec it names (`other` in
    /// `git push origin +other:main`), without the ones that delete a remote ref. Those of all pushes
    /// from this folder, where `HEAD` stands for one that names nothing.
    pub sources: Vec<String>,
    /// Which branches all pushes of the command together send.
    pub sends: Sends,
    /// Whether nothing in the command can change what goes out, compared to what the repo looks
    /// like now: no other command comes first, and the push names all that it sends.
    pub alone: bool,
}

impl TriggerMatch {
    /// Take in what another push from the same folder sends.
    fn join(&mut self, mut other: TriggerMatch) {
        match (self.sends, other.sends) {
            (_, Sends::Nothing) => {}
            (Sends::Nothing, _) => {
                self.sends = other.sends;
                self.sources = other.sources;
            }
            (Sends::Named, Sends::Named) => {
                if self.sources == other.sources {
                    return;
                }
                // A push that names nothing sends the current branch.
                for sources in [&mut self.sources, &mut other.sources] {
                    if sources.is_empty() {
                        sources.push("HEAD".into());
                    }
                }
                other.sources.retain(|name| !self.sources.contains(name));
                self.sources.append(&mut other.sources);
            }
            (Sends::Every, _) | (_, Sends::Every) => self.sends = Sends::Every,
        }
    }
}

/// `Some` when running `command` (POSIX syntax) would push or open a PR, anywhere in a chain.
pub fn is_trigger(command: &str) -> Option<Trigger> {
    find_trigger(command, Shell::Posix).map(|m| m.trigger)
}

pub fn find_trigger(command: &str, shell: Shell) -> Option<TriggerMatch> {
    scan(command, shell, 0, &Place::default())
}

/// [`find_trigger`] for a command that is written for PowerShell or for bash, nobody knows which.
///
/// Text for PowerShell can look like a push to bash, because the two end a quote in different places.
/// So where PowerShell finds none, only a plain command of a text that bash can read to its end
/// counts, such as `git \` with `push` in the next line. Where both find one and don't agree, the
/// syntax decides. When it says nothing, the folder is not certain.
pub fn find_in_either(command: &str) -> Option<TriggerMatch> {
    let power = find_trigger(command, Shell::PowerShell);
    let read = split(command, Shell::Posix);
    if read.torn {
        return power;
    }
    let Some(power) = power else {
        let plain = !read.hints.power && read.parts.iter().any(is_plain_trigger);
        return plain.then(|| find_trigger(command, Shell::Posix)).flatten();
    };
    let Some(posix) = find_trigger(command, Shell::Posix) else {
        return Some(power);
    };
    let what = |m: &TriggerMatch| {
        let place = (m.dir.clone(), m.elsewhere, m.more);
        (m.trigger, place, m.sources.clone(), m.sends)
    };
    if what(&power) == what(&posix) || read.hints.power {
        return Some(power);
    }
    if read.hints.posix || split(command, Shell::PowerShell).torn {
        return Some(posix);
    }
    Some(TriggerMatch {
        elsewhere: true,
        settled: false,
        alone: false,
        ..power
    })
}

/// Whether `part` is itself a push or a new PR, and nothing that another program may run.
fn is_plain_trigger(part: &Part) -> bool {
    let Part::Command(words) = part else {
        return false;
    };
    let program = skip_prefix(words).first().map(|word| program_name(word));
    program.is_some_and(|p| p == "git" || p == "gh")
        && classify(words, Shell::Posix, 0, &Place::default()).is_some()
}

/// The folder a command runs in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Place {
    dir: Option<String>,
    unknown: bool,
    /// `GIT_DIR` or an option names a repo, so the folder says nothing. A `cd` doesn't change that.
    named: bool,
}

impl Place {
    /// `cd <path>`.
    fn go(&mut self, path: &str) {
        let home = path == "~" || path.starts_with("~/") || path.starts_with("~\\");
        let absolute = home
            || path.starts_with(['/', '\\'])
            || path.as_bytes().get(1).is_some_and(|b| *b == b':');
        let odd = path.is_empty()
            || path == "-"
            || path.contains(['$', '*', '?', '%', '`', '{'])
            || (path.starts_with('~') && !home);
        if odd {
            self.unknown = true;
        } else if absolute {
            self.dir = Some(path.to_string());
            self.unknown = false;
        } else {
            self.dir = Some(match self.dir.take() {
                Some(dir) => format!("{}/{path}", dir.trim_end_matches(['/', '\\'])),
                None => path.to_string(),
            });
        }
    }
}

/// A part of a command that may run or not, such as what is between `if` and `fi`.
struct Block {
    start: Place,
    moved: bool,
}

/// What [`scan`] knows at one point of a command.
struct Walk {
    shell: Shell,
    depth: usize,
    at: Place,
    /// Where the list started that a `&` would put into the background.
    list: Place,
    /// The places around the open parentheses.
    around: Vec<(Place, Place)>,
    /// What `pushd` left behind.
    left: Vec<Place>,
    blocks: Vec<Block>,
    /// `CDPATH` is set: a `cd` can lead somewhere else.
    cdpath: bool,
    found: Vec<(usize, TriggerMatch)>,
    inner: Vec<TriggerMatch>,
    count: usize,
    settled: bool,
    quiet: bool,
}

impl Walk {
    /// Look into a text that a shell runs. Returns whether it pushes.
    fn look_into(&mut self, text: &str, shell: Shell) -> bool {
        self.quiet = false;
        let Some(m) = scan(text, shell, self.depth + 1, &self.at) else {
            return false;
        };
        let settled = self.settled && m.settled;
        self.inner.push(TriggerMatch {
            settled,
            alone: false,
            ..m
        });
        true
    }

    fn open_block(&mut self) {
        self.blocks.push(Block {
            start: self.at.clone(),
            moved: false,
        });
    }

    /// `else`: what comes now starts where the block did.
    fn other_branch(&mut self) {
        if let Some(block) = self.blocks.last_mut() {
            block.moved |= self.at != block.start;
            self.at = block.start.clone();
        }
    }

    fn close_block(&mut self) {
        if let Some(block) = self.blocks.pop() {
            self.at.unknown |= block.moved || self.at != block.start;
        }
    }

    /// The word a command starts with can open or close a block.
    fn keyword(&mut self, words: &[String]) {
        if self.shell != Shell::Posix {
            return;
        }
        match words[0].as_str() {
            "if" | "while" | "until" | "for" | "case" | "select" => self.open_block(),
            "else" | "elif" => self.other_branch(),
            "fi" | "done" | "esac" => self.close_block(),
            _ => {}
        }
    }

    /// `beside`: a `cd` here may have no effect on what follows, or not run at all.
    fn command(&mut self, words: &[String], beside: bool) {
        self.quiet &= self.count == 0 || only_shows(words);
        self.keyword(words);
        for name in set_for_later(words, self.shell) {
            match name.as_str() {
                "CDPATH" => self.cdpath = true,
                "GIT_DIR" | "GIT_WORK_TREE" => self.at.named = true,
                _ => {}
            }
        }
        let old = self.at.clone();
        if change_folder(words, self.shell, &mut self.at, &mut self.left) {
            let cdpath = self.cdpath || words.iter().any(|w| w.starts_with("CDPATH="));
            self.at.unknown |= self.at != old && (beside || cdpath);
        } else if let Some(m) = classify(words, self.shell, self.depth, &self.at) {
            let settled = self.settled && m.settled;
            self.found.push((self.count, TriggerMatch { settled, ..m }));
        } else {
            self.settled &= changes_nothing(words);
        }
        self.count += 1;
    }
}

fn scan(command: &str, shell: Shell, depth: usize, start: &Place) -> Option<TriggerMatch> {
    // Nested strings are followed a few levels, no further.
    if depth > 3 {
        return None;
    }
    let parsed = split(command, shell);
    let posix = shell == Shell::Posix;
    let mut walk = Walk {
        shell,
        depth,
        at: start.clone(),
        list: start.clone(),
        around: Vec::new(),
        left: Vec::new(),
        blocks: Vec::new(),
        cdpath: false,
        found: Vec::new(),
        inner: Vec::new(),
        count: 0,
        settled: true,
        quiet: true,
    };
    // The substitutions of the command that comes next, what `echo` sends into this pipeline, and
    // how the last command is joined to the next.
    let (mut inside, mut piped, mut link): (Vec<&str>, Option<String>, Option<Link>) =
        Default::default();
    for (i, part) in parsed.parts.iter().enumerate() {
        match part {
            // Only a POSIX shell runs what is in parentheses in a shell of its own.
            Part::Open if posix => walk.around.push((walk.at.clone(), walk.list.clone())),
            Part::Close if posix => {
                if let Some((at, list)) = walk.around.pop() {
                    (walk.at, walk.list) = (at, list);
                }
            }
            Part::Open | Part::Close => {}
            Part::Block(true) => walk.open_block(),
            Part::Block(false) => walk.close_block(),
            Part::Link(joined) => {
                match joined {
                    Link::Background => {
                        walk.at.unknown |= walk.at != walk.list;
                        walk.list = walk.at.clone();
                    }
                    Link::End => walk.list = walk.at.clone(),
                    Link::Or | Link::Pipe => {}
                }
                link = Some(*joined);
            }
            Part::Inner(text) => {
                inside.push(text);
                if !walk.look_into(text, shell) {
                    walk.settled &= split(text, shell).parts.iter().all(|part| match part {
                        Part::Command(words) => changes_nothing(words),
                        Part::Inner(_) => false,
                        _ => true,
                    });
                }
            }
            Part::Command(words) => {
                let into_pipe = link == Some(Link::Pipe);
                if let Some(inner) = shell_that_runs(words, shell) {
                    // `bash -c "$(cat <<'EOF'`: the shell gets the text of the here-document.
                    if words.iter().any(|w| w.contains('$')) {
                        for text in inside.iter().flat_map(|t| split(t, shell).texts) {
                            walk.look_into(&text, inner);
                        }
                    }
                    if into_pipe
                        && reads_input(words)
                        && let Some(text) = &piped
                    {
                        walk.look_into(text, inner);
                    }
                }
                if !into_pipe {
                    piped = printed(words, shell);
                }
                let next = parsed.parts.get(i + 1);
                let beside = link == Some(Link::Or)
                    || posix && (into_pipe || matches!(next, Some(Part::Link(Link::Pipe))));
                walk.command(words, beside);
                inside.clear();
                link = None;
            }
        }
    }
    let quiet = walk.quiet;
    let mut all = walk
        .found
        .into_iter()
        .map(|(at, m)| TriggerMatch {
            alone: m.alone && at == 0 && quiet,
            ..m
        })
        .chain(walk.inner);
    let Some(first) = all.next() else {
        return parsed.torn.then(|| line_by_line(command, shell)).flatten();
    };
    let place = |m: &TriggerMatch| (m.dir.clone(), m.elsewhere);
    let mut whole = first.clone();
    for m in all.filter(|m| m.trigger == Trigger::Push) {
        if place(&m) != place(&first) || first.trigger != Trigger::Push {
            whole.more = true;
            continue;
        }
        whole.more |= m.more;
        whole.join(m);
    }
    Some(whole)
}

/// The variables that a command sets for the commands after it: `export A=b`, `A=b`, `$env:A = 'b'`.
fn set_for_later(words: &[String], shell: Shell) -> Vec<String> {
    let first = words[0].to_ascii_lowercase();
    if shell == Shell::PowerShell {
        let name = first.strip_prefix("$env:").unwrap_or_default();
        let name = name.split('=').next().unwrap_or_default();
        return vec![name.to_ascii_uppercase()];
    }
    let set = match first.as_str() {
        "export" | "declare" | "typeset" => &words[1..],
        _ if words.iter().all(|w| is_assignment(w)) => words,
        _ => &[],
    };
    let name = |w: &String| w.split('=').next().unwrap_or_default().to_string();
    set.iter().map(name).collect()
}

/// The syntax of the text that `words` runs, when it is a shell, `eval` or `iex`.
fn shell_that_runs(words: &[String], shell: Shell) -> Option<Shell> {
    let name = program_name(skip_prefix(words).first()?);
    match name.as_str() {
        "eval" => Some(shell),
        "iex" | "invoke-expression" => Some(Shell::PowerShell),
        name if is_shell(name) => Some(shell_of(name)),
        _ => None,
    }
}

/// Whether a shell gets its commands from the pipe in front of it: it names neither a script nor a
/// text to run.
fn reads_input(words: &[String]) -> bool {
    skip_prefix(words)[1..]
        .iter()
        .all(|w| (w.starts_with('-') && !is_text_flag(w)) || w.contains(['<', '>']))
}

/// What `echo` and its relatives print. In PowerShell a text alone is printed as well.
fn printed(words: &[String], shell: Shell) -> Option<String> {
    let text = match program_name(&words[0]).as_str() {
        "echo" | "printf" | "write-output" => &words[1..],
        _ if shell == Shell::PowerShell && words.len() == 1 => words,
        _ => return None,
    };
    Some(text.join(" ").replace("\\n", "\n"))
}

/// For a text that [`split`] could not read to its end: every piece that starts with a push counts,
/// also one in quotes.
fn line_by_line(command: &str, shell: Shell) -> Option<TriggerMatch> {
    let pieces = command.split(['\n', '\r', ';', '&', '|', '(', ')', '{', '}', '`']);
    let mut found = pieces.filter_map(|piece| {
        let words: Vec<String> = piece
            .split_whitespace()
            .map(|word| word.trim_matches(['"', '\'']).to_string())
            .filter(|word| !word.is_empty())
            .collect();
        classify(&words, shell, 3, &Place::default())
    });
    found.next().map(|m| TriggerMatch {
        alone: false,
        settled: false,
        ..m
    })
}

/// Follow `cd` and its relatives. `left` holds what `pushd` leaves behind. Returns whether `words`
/// is such a command.
fn change_folder(words: &[String], shell: Shell, at: &mut Place, left: &mut Vec<Place>) -> bool {
    let words = skip_prefix(words);
    let Some(program) = words.first() else {
        return false;
    };
    let power = shell == Shell::PowerShell;
    let program = program.to_ascii_lowercase();
    let push = match program.as_str() {
        "cd" => false,
        "pushd" => true,
        "chdir" | "sl" | "set-location" if power => false,
        "push-location" if power => true,
        "popd" | "pop-location" if power || program == "popd" => {
            *at = left.pop().unwrap_or(Place {
                dir: None,
                unknown: true,
                named: at.named,
            });
            return true;
        }
        _ => return false,
    };
    let old = at.clone();
    let plain = |w: &&String| *w == "-" || !(w.starts_with('-') || w.contains(['<', '>']));
    let mut paths = words[1..].iter().filter(plain);
    match (paths.next(), paths.next()) {
        (Some(path), None) => at.go(path),
        (None, _) if !push && !power => at.go("~"),
        _ => at.unknown = true,
    }
    if push {
        left.push(old);
    }
    true
}

/// Whether a command that comes before a push leaves the last commit as it is.
fn changes_nothing(words: &[String]) -> bool {
    if only_shows(words) {
        return true;
    }
    let words = skip_prefix(words);
    let Some(program) = words.first() else {
        return true;
    };
    match program_name(program).as_str() {
        "pwd" | "ls" | "true" | "set" | "export" | "sleep" | "test" | "[" | "date" | "which"
        | "write-host" | "write-output" | "get-location" | "get-childitem" => true,
        "git" => git_subcommand(&words[1..], &mut Place::default()).is_some_and(|(sub, _)| {
            matches!(
                sub.as_str(),
                "status"
                    | "log"
                    | "diff"
                    | "fetch"
                    | "show"
                    | "rev-parse"
                    | "rev-list"
                    | "remote"
                    | "ls-files"
                    | "ls-remote"
                    | "describe"
                    | "add"
            )
        }),
        _ => false,
    }
}

#[derive(Debug)]
enum Part {
    /// A simple command, as unquoted words. What a command substitution prints is a `$` in it.
    Command(Vec<String>),
    /// What a command substitution or a shell runs.
    Inner(String),
    Open,
    Close,
    /// The start (`true`) or the end of `{ ... }` in PowerShell.
    Block(bool),
    Link(Link),
}

/// What stands between two commands. `&&` says nothing that matters here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Link {
    /// `;` or the end of a line.
    End,
    Or,
    Pipe,
    /// `&`
    Background,
}

/// Syntax outside quotes that only one of the shells has. Read as [`Shell::Posix`].
#[derive(Debug, Clone, Copy, Default)]
struct Hints {
    posix: bool,
    power: bool,
}

impl Hints {
    /// What the first word of a command says.
    fn first_word(&mut self, word: &str) {
        self.posix |= matches!(
            word,
            "then" | "do" | "fi" | "done" | "esac" | "export" | "["
        );
        let lower = word.to_ascii_lowercase();
        let capital = |s: &str| s.starts_with(|c: char| c.is_ascii_uppercase());
        // `Get-Item`
        let cmdlet = word.split_once('-').is_some_and(|(verb, noun)| {
            let letters = |s: &str| s.chars().all(|c| c.is_ascii_alphanumeric());
            capital(verb) && capital(noun) && letters(verb) && letters(noun)
        });
        self.power |= cmdlet
            || lower.starts_with("$env:")
            || matches!(
                lower.as_str(),
                "sl" | "chdir" | "set-location" | "push-location" | "pop-location"
            );
    }
}

struct Parsed {
    parts: Vec<Part>,
    hints: Hints,
    /// The texts of here-documents that no shell reads directly.
    texts: Vec<String>,
    /// The text ended inside a quote, a substitution or a here-document.
    torn: bool,
}

/// Split into simple commands, each a list of unquoted words.
fn split(input: &str, shell: Shell) -> Parsed {
    let text: Vec<char> = input.chars().collect();
    let mut reader = Reader::new(&text, 0, shell, 0);
    reader.read(false);
    Parsed {
        parts: reader.parts,
        hints: reader.hints,
        texts: reader.texts,
        torn: reader.torn,
    }
}

/// A here-document whose text starts on the next line.
struct HereDoc {
    end: String,
    /// `<<-`: tabs in front of the last line don't count.
    tabs: bool,
    /// With a quoted end word, nothing in the text is run.
    quoted: bool,
}

struct Reader<'a> {
    text: &'a [char],
    at: usize,
    shell: Shell,
    depth: usize,
    parts: Vec<Part>,
    texts: Vec<String>,
    words: Vec<String>,
    word: String,
    in_word: bool,
    waiting: Vec<HereDoc>,
    /// Where the commands of this line start in `parts`.
    line: usize,
    torn: bool,
    hints: Hints,
}

impl<'a> Reader<'a> {
    fn new(text: &'a [char], at: usize, shell: Shell, depth: usize) -> Reader<'a> {
        Reader {
            text,
            at,
            shell,
            depth,
            parts: Vec::new(),
            texts: Vec::new(),
            words: Vec::new(),
            word: String::new(),
            in_word: false,
            waiting: Vec::new(),
            line: 0,
            torn: false,
            hints: Hints::default(),
        }
    }

    fn peek(&self) -> Option<char> {
        self.text.get(self.at).copied()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.at += 1;
        Some(c)
    }

    fn posix(&self) -> bool {
        self.shell == Shell::Posix
    }

    fn add(&mut self, c: char) {
        self.in_word = true;
        self.word.push(c);
    }

    fn end_word(&mut self) {
        if std::mem::take(&mut self.in_word) {
            self.words.push(std::mem::take(&mut self.word));
        }
    }

    fn end_command(&mut self) {
        self.end_word();
        if !self.words.is_empty() {
            let words = std::mem::take(&mut self.words);
            self.hints.first_word(&words[0]);
            self.parts.push(Part::Command(words));
        }
    }

    /// End the command. `link` is what comes after it.
    fn end_with(&mut self, link: Link) {
        self.end_command();
        // `a |` can go on in the next line.
        if !matches!(self.parts.last(), None | Some(Part::Link(_))) {
            self.parts.push(Part::Link(link));
        }
    }

    /// Skip `c` if it comes next.
    fn skip(&mut self, c: char) -> bool {
        let next = self.peek() == Some(c);
        self.at += usize::from(next);
        next
    }

    /// After `&`: `&&`, a part of a redirection such as `2>&1` or `&>`, or the background. In
    /// PowerShell it mostly stands in front of a program and runs it.
    fn ampersand(&mut self) {
        let before = self.at.checked_sub(2).and_then(|i| self.text.get(i));
        let redirects = matches!(before, Some('<' | '>')) || self.peek() == Some('>');
        if self.skip('&') || redirects || !self.posix() {
            self.end_command();
        } else {
            self.end_with(Link::Background);
        }
    }

    /// Whether the `{` or `}` just read belongs to a word: `${a}`, `../{a,b}`, `-I{}`.
    fn brace_in_word(&self, brace: char) -> bool {
        if !self.posix() {
            return false;
        }
        let count = |c| self.word.matches(c).count();
        match brace {
            '}' => self.in_word && count('{') > count('}'),
            _ if self.in_word => true,
            _ => {
                let rest = self.text[self.at..].iter();
                rest.take_while(|c| !c.is_whitespace() && **c != '}')
                    .any(|c| *c == ',')
            }
        }
    }

    /// Read to the end, or with `inside` to the `)` that closes what came before.
    fn read(&mut self, inside: bool) {
        let mut open = 0;
        while let Some(c) = self.next() {
            match c {
                '\'' => {
                    self.look_for_here_string();
                    self.in_word = true;
                    self.quoted_text(false);
                }
                '$' if self.posix() && self.peek() == Some('\'') => {
                    self.at += 1;
                    self.in_word = true;
                    self.quoted_text(true);
                }
                '"' => {
                    self.look_for_here_string();
                    self.in_word = true;
                    self.double_quoted();
                }
                '@' if !self.posix()
                    && !self.in_word
                    && matches!(self.peek(), Some('"' | '\'')) =>
                {
                    self.power_here_string();
                }
                '#' if !self.in_word => self.skip_line(),
                '<' if !self.posix() && self.peek() == Some('#') => {
                    while let Some(c) = self.next() {
                        if c == '#' && self.peek() == Some('>') {
                            break;
                        }
                    }
                    self.at += 1;
                }
                '<' if self.posix() && self.peek() == Some('<') => {
                    self.at += 1;
                    self.here_document();
                }
                // A backslash escapes in POSIX shells, never in PowerShell. Windows paths have it as
                // a separator, so keep it unless it escapes a quote, a space or the end of the line.
                '\\' if self.posix() && self.skip_line_end() => {
                    // `cd C:\x\` at the end of a line is a path.
                    self.hints.posix |= !self.in_word;
                }
                '\\' if self.posix() => {
                    let escaped = self.peek().filter(|c| matches!(c, '"' | '\'' | ' '));
                    self.backslash_hints();
                    self.at += usize::from(escaped.is_some());
                    self.add(escaped.unwrap_or('\\'));
                }
                '`' if self.posix() => self.backticks(),
                // PowerShell's escape character.
                '`' if self.skip_line_end() => {}
                '`' => {
                    if let Some(n) = self.next() {
                        self.add(n);
                    }
                }
                ' ' | '\t' => self.end_word(),
                '\n' => {
                    self.end_with(Link::End);
                    self.here_document_texts();
                    self.line = self.parts.len();
                }
                // Not `$((`, which calculates.
                '$' if self.peek() == Some('(') && self.text.get(self.at + 1) != Some(&'(') => {
                    self.at += 1;
                    self.in_word = true;
                    self.substitution();
                }
                '(' => {
                    self.end_command();
                    self.parts.push(Part::Open);
                    open += 1;
                }
                ')' => {
                    self.end_command();
                    if inside && open == 0 {
                        return;
                    }
                    self.parts.push(Part::Close);
                    open -= i32::from(open > 0);
                }
                '{' | '}' if self.brace_in_word(c) => self.add(c),
                '{' | '}' => {
                    self.end_command();
                    if !self.posix() {
                        self.parts.push(Part::Block(c == '{'));
                    }
                }
                ';' => self.end_with(Link::End),
                '|' if self.skip('|') => self.end_with(Link::Or),
                '|' => {
                    self.skip('&');
                    self.end_with(Link::Pipe);
                }
                '&' => self.ampersand(),
                '\r' => self.end_command(),
                _ => self.add(c),
            }
        }
        self.end_command();
        self.torn |= inside || !self.waiting.is_empty();
    }

    /// After a quote: `@'` at the end of a line starts a text in PowerShell.
    fn look_for_here_string(&mut self) {
        let line_ends = matches!(self.peek(), Some('\r' | '\n'));
        self.hints.power |= line_ends && self.word == "@";
    }

    /// After a backslash outside quotes: `C:\x` is for PowerShell, `my\ repo` for bash.
    fn backslash_hints(&mut self) {
        let drive = matches!(self.word.as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic());
        self.hints.power |= drive;
        let goes_on = |c: &char| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '(');
        self.hints.posix |= self.peek() == Some(' ')
            && self.in_word
            && !self.word.contains('\\')
            && self.text.get(self.at + 1).is_some_and(goes_on);
    }

    /// After a character that joins lines: skip the end of this one.
    fn skip_line_end(&mut self) -> bool {
        let rest = &self.text[self.at..];
        let n = match rest {
            ['\r', '\n', ..] => 2,
            ['\n', ..] => 1,
            _ => return false,
        };
        self.at += n;
        true
    }

    fn skip_line(&mut self) {
        while self.peek().is_some_and(|c| c != '\n') {
            self.at += 1;
        }
    }

    /// The rest of `'...'`, or with `escapes` of `$'...'`.
    fn quoted_text(&mut self, escapes: bool) {
        while let Some(c) = self.next() {
            match c {
                '\'' => return,
                '\\' if escapes => self.word.extend(self.text.get(self.at).copied()),
                _ => self.word.push(c),
            }
            self.at += usize::from(c == '\\' && escapes);
        }
        self.torn = true;
    }

    fn double_quoted(&mut self) {
        while let Some(c) = self.next() {
            match c {
                '"' => return,
                '$' if self.peek() == Some('(') => {
                    self.at += 1;
                    self.substitution();
                }
                '`' if self.posix() => self.backticks(),
                // Inside double quotes a POSIX backslash only escapes `\ " $ \`` and the end of
                // the line; otherwise it stays (Windows paths). In PowerShell the escape is the
                // backtick.
                '\\' if self.posix() && self.skip_line_end() => {}
                '\\' if self.posix() => {
                    let escaped = self.peek().filter(|c| matches!(c, '"' | '\\' | '$' | '`'));
                    self.at += usize::from(escaped.is_some());
                    self.word.push(escaped.unwrap_or('\\'));
                }
                '`' => {
                    let escaped = self.next();
                    self.word.extend(escaped);
                }
                _ => self.word.push(c),
            }
        }
        self.torn = true;
    }

    /// What `$(` starts, up to its `)`.
    fn substitution(&mut self) {
        let start = self.at;
        if self.depth > 20 {
            self.torn = true;
            self.at = self.text.len();
            return;
        }
        let mut inner = Reader::new(self.text, start, self.shell, self.depth + 1);
        inner.read(true);
        self.torn |= inner.torn;
        self.at = inner.at;
        let end = if inner.torn { inner.at } else { inner.at - 1 };
        self.runs(self.text[start..end].iter().collect());
    }

    fn backticks(&mut self) {
        let start = self.at;
        while self.peek().is_some_and(|c| c != '`') {
            self.at += 1;
        }
        self.torn |= self.peek().is_none();
        // PowerShell's way to write a quote.
        self.hints.power |= self.text.get(start) == Some(&'"');
        let text = self.text[start..self.at].iter().collect();
        self.at += 1;
        self.in_word = true;
        self.runs(text);
    }

    fn runs(&mut self, text: String) {
        self.word.push_str(match text.trim() {
            // The root of a repo is in that repo.
            "git rev-parse --show-toplevel" => ".",
            "which git" | "command -v git" => "git",
            _ => "$",
        });
        self.parts.push(Part::Inner(text));
    }

    /// After `<<`: the word that ends the text.
    fn here_document(&mut self) {
        self.end_word();
        if self.peek() == Some('<') {
            // `<<< word`: the program reads this one word. See `classify`.
            self.at += 1;
            self.words.push("<<<".into());
            return;
        }
        let tabs = self.peek() == Some('-');
        self.at += usize::from(tabs);
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.at += 1;
        }
        let (mut end, mut quoted) = (String::new(), false);
        while let Some(c) = self.peek() {
            if c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '<' | '>') {
                break;
            }
            self.at += 1;
            match c {
                '\'' | '"' | '\\' => quoted = true,
                _ => end.push(c),
            }
        }
        if !end.is_empty() {
            self.waiting.push(HereDoc { end, tabs, quoted });
        }
    }

    /// At the start of a line: the texts of the here-documents of the line before.
    fn here_document_texts(&mut self) {
        let shell_reads =
            self.parts[self.line.min(self.parts.len())..]
                .iter()
                .any(|part| match part {
                    Part::Command(words) => words.iter().any(|w| is_shell(&program_name(w))),
                    _ => false,
                });
        for doc in std::mem::take(&mut self.waiting) {
            let start = self.at;
            let mut at = start;
            let end = loop {
                if at >= self.text.len() {
                    break None;
                }
                let stop = self.text[at..].iter().position(|c| *c == '\n');
                let stop = stop.map_or(self.text.len(), |n| at + n);
                let line: String = self.text[at..stop].iter().collect();
                let line = line.trim_end_matches('\r');
                let line = if doc.tabs {
                    line.trim_start_matches('\t')
                } else {
                    line
                };
                if line == doc.end {
                    break Some((at, stop));
                }
                at = stop + 1;
            };
            // Not one after all, as in `$((1 << 2))`, or it is cut off.
            let Some((end, next)) = end else {
                self.torn = true;
                return;
            };
            self.at = (next + 1).min(self.text.len());
            let body = &self.text[start..end];
            if shell_reads {
                self.parts.push(Part::Inner(body.iter().collect()));
                continue;
            }
            self.texts.push(body.iter().collect());
            if !doc.quoted {
                let mut inner = Reader::new(body, 0, self.shell, self.depth + 1);
                inner.text_with_substitutions();
                self.torn |= inner.torn;
                self.parts.append(&mut inner.parts);
            }
        }
    }

    /// Text in which only substitutions are run.
    fn text_with_substitutions(&mut self) {
        while let Some(c) = self.next() {
            match c {
                '\\' if self.posix() => self.at += 1,
                '$' if self.peek() == Some('(') => {
                    self.at += 1;
                    self.substitution();
                }
                '`' if self.posix() => self.backticks(),
                '`' => self.at += 1,
                _ => {}
            }
        }
    }

    /// `@'` or `@"` at the end of a line, up to a line that starts with `'@` or `"@`.
    fn power_here_string(&mut self) {
        let quote = self.next().unwrap_or('"');
        self.in_word = true;
        let start = self.at;
        let end =
            (start..self.text.len()).find(|i| self.text[*i..].starts_with(&['\n', quote, '@']));
        let Some(end) = end else {
            self.torn = true;
            self.at = self.text.len();
            return;
        };
        if quote == '"' {
            let mut inner = Reader::new(&self.text[start..end], 0, self.shell, self.depth + 1);
            inner.text_with_substitutions();
            self.torn |= inner.torn;
            self.parts.append(&mut inner.parts);
        }
        self.at = end + 3;
    }
}

/// The syntax of what the shell `program` runs.
fn shell_of(program: &str) -> Shell {
    match program {
        "pwsh" | "powershell" => Shell::PowerShell,
        _ => Shell::Posix,
    }
}

/// `-c` of a shell: its commands come in the next word.
fn is_text_flag(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "-c" | "-command" | "-lc" | "-ic" | "-cl"
    )
}

fn is_shell(program: &str) -> bool {
    matches!(
        program,
        "sh" | "bash" | "zsh" | "dash" | "pwsh" | "powershell"
    )
}

/// Shell keywords that can come before a command on the same line.
const KEYWORDS: [&str; 9] = [
    "then", "do", "else", "elif", "while", "until", "if", "!", "time",
];

/// Programs that run the rest of their arguments as a command, with the options they take a
/// value for.
fn wrapper_value_options(program: &str) -> Option<&'static [&'static str]> {
    match program {
        "env" => Some(&["-u", "-C", "-S", "--unset", "--chdir"]),
        "sudo" | "doas" => Some(&["-u", "-g", "-C", "-h", "-p", "-U", "-r", "-t"]),
        "xargs" => Some(&["-I", "-n", "-P", "-L", "-s", "-d", "-E", "-a"]),
        "nice" => Some(&["-n"]),
        "exec" | "command" | "nohup" | "builtin" | "stdbuf" => Some(&[]),
        _ => None,
    }
}

fn is_assignment(w: &str) -> bool {
    w.split_once('=').is_some_and(|(k, _)| {
        !k.is_empty()
            && !k.starts_with(|c: char| c.is_ascii_digit())
            && k.chars().all(|c| c.is_alphanumeric() || c == '_')
    })
}

/// Drop everything before the program: keywords, VAR=value, and wrappers with their options.
fn skip_prefix(words: &[String]) -> &[String] {
    let mut i = 0;
    while let Some(w) = words.get(i) {
        let lower = w.to_ascii_lowercase();
        if KEYWORDS.contains(&lower.as_str()) || is_assignment(w) {
            i += 1;
            continue;
        }
        let name = program_name(w);
        let Some(value_opts) = wrapper_value_options(&name) else {
            break;
        };
        i += 1;
        while let Some(opt) = words.get(i) {
            if !opt.starts_with('-') || opt == "-" {
                break;
            }
            i += 1;
            if value_opts.contains(&opt.as_str()) {
                i += 1;
            }
        }
    }
    words.get(i..).unwrap_or(&[])
}

/// Whether a command that comes after a push only shows what it printed.
fn only_shows(words: &[String]) -> bool {
    // What `split` leaves of `2>&1`.
    if matches!(words, [n] if n == "1" || n == "2") {
        return true;
    }
    let program = words.first().map(|word| program_name(word));
    program.is_none_or(|p| matches!(p.as_str(), "cat" | "echo" | "grep" | "head" | "tail"))
}

/// Whether `git` works in the folder that [`TriggerMatch::dir`] says, and sends only the branch it
/// is on or the refs in [`TriggerMatch::sources`].
fn is_plain_push(git_args: &[String], push_args: &[String]) -> bool {
    let before = &git_args[..git_args.len() - push_args.len() - 1];
    let here = matches!(before, []) || matches!(before, [c, _] if c == "-C");
    let more = ["--all", "--branches", "--mirror", "--tags", "--follow-tags"];
    here && !push_args.iter().any(|a| more.contains(&a.as_str()))
}

fn program_name(word: &str) -> String {
    let base = word.rsplit(['/', '\\']).next().unwrap_or(word);
    let lower = base.to_ascii_lowercase();
    lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".cmd"))
        .unwrap_or(&lower)
        .to_string()
}

/// Whether a word in front of the program can lead git to another repo: `GIT_DIR=...`, `env -C ...`.
fn names_a_repo(before: &[String]) -> bool {
    before.iter().any(|w| {
        ["GIT_DIR=", "GIT_WORK_TREE=", "--chdir"]
            .iter()
            .any(|start| w.starts_with(start))
            || (w == "-C" && before.iter().any(|w| program_name(w) == "env"))
    })
}

fn classify(words: &[String], shell: Shell, depth: usize, at: &Place) -> Option<TriggerMatch> {
    let all = words.len();
    let rest = skip_prefix(words);
    let before = &words[..all - rest.len()];
    let words = rest;
    // A variable such as `GIT_DIR` can lead somewhere else.
    let bare = words.len() == all;
    let mut at = at.clone();
    at.named |= names_a_repo(before);
    let program = program_name(words.first()?);
    let rest = &words[1..];
    match program.as_str() {
        "git" => {
            let (sub, after) = git_subcommand(rest, &mut at)?;
            (sub == "push").then(|| TriggerMatch {
                trigger: Trigger::Push,
                dir: at.dir,
                elsewhere: at.unknown || at.named,
                settled: true,
                more: false,
                remote: push_remote(after),
                sources: push_sources(after),
                sends: what_it_sends(after),
                alone: bare && is_plain_push(rest, after),
            })
        }
        "gh" => {
            let mut sub = gh_positionals(rest);
            (sub.next()? == "pr" && sub.next()? == "create").then_some(TriggerMatch {
                trigger: Trigger::Pr,
                dir: at.dir,
                elsewhere: at.unknown || at.named,
                settled: true,
                more: false,
                remote: None,
                sources: Vec::new(),
                sends: Sends::Named,
                alone: bare
                    && !rest
                        .iter()
                        .any(|a| a.starts_with("-R") || a.starts_with("--repo")),
            })
        }
        "eval" => scan(&rest.join(" "), shell, depth + 1, &at),
        name if is_shell(name) => {
            let text = rest.iter().position(|w| is_text_flag(w) || w == "<<<")?;
            // The inner string is in the syntax of the shell that runs it.
            scan(rest.get(text + 1)?, shell_of(name), depth + 1, &at)
        }
        "iex" | "invoke-expression" => scan(&rest.join(" "), Shell::PowerShell, depth + 1, &at),
        // `//c` is how Git Bash has to write it.
        "cmd" => {
            let flags = ["/c", "/k", "//c", "//k"];
            let text = rest
                .iter()
                .position(|w| flags.contains(&w.to_ascii_lowercase().as_str()))?;
            scan(&rest[text + 1..].join(" "), Shell::Posix, depth + 1, &at)
        }
        _ => behind_unknown(words, shell, depth, &at),
    }
}

/// Programs that print or search the words behind them and don't run them.
const TEXT_ONLY: [&str; 14] = [
    "echo", "printf", "grep", "egrep", "fgrep", "rg", "ag", "ack", "cat", "ls", "man", "type",
    "where", "which",
];

/// What a program that preci doesn't know starts: `rtk git push`, `timeout 60 git push`. Another
/// hook can put such a program in front of what the agent wrote. A push that is missed goes out
/// unchecked without a word, and one that is none costs a run, so in doubt it counts.
fn behind_unknown(
    words: &[String],
    shell: Shell,
    depth: usize,
    place: &Place,
) -> Option<TriggerMatch> {
    for (at, word) in words.iter().enumerate() {
        let name = program_name(word);
        if TEXT_ONLY.contains(&name.as_str()) {
            return None;
        }
        let runs = is_shell(&name) || matches!(name.as_str(), "git" | "gh" | "eval");
        if runs {
            let found = classify(&words[at..], shell, depth, place)?;
            return Some(TriggerMatch {
                alone: false,
                ..found
            });
        }
    }
    None
}

/// The git subcommand after global options, and its arguments. `at` follows each `-C <dir>`, and
/// `--git-dir` and `--work-tree` name another repo. Others are skipped.
fn git_subcommand<'a>(args: &'a [String], at: &mut Place) -> Option<(String, &'a [String])> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-C" => at.go(it.next()?),
            "--git-dir" | "--work-tree" => {
                at.named = true;
                it.next()?;
            }
            "-c" | "--namespace" | "--super-prefix" | "--config-env" => {
                it.next()?;
            }
            s if s.starts_with("--git-dir=") || s.starts_with("--work-tree=") => {
                at.named = true;
            }
            s if s.starts_with('-') => {}
            s => return Some((s.to_string(), it.as_slice())),
        }
    }
    None
}

/// The first word after `git push` that is not an option or an option's value.
fn push_remote(args: &[String]) -> Option<String> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--repo" => return it.next().cloned(),
            "-o" | "--push-option" | "--receive-pack" | "--exec" => {
                it.next()?;
            }
            s if s.starts_with("--repo=") => return Some(s["--repo=".len()..].to_string()),
            s if s.starts_with('-') => {}
            s => return Some(s.to_string()),
        }
    }
    None
}

/// See [`TriggerMatch::sources`].
fn push_sources(args: &[String]) -> Vec<String> {
    let (flags, refs) = push_words(args);
    if flags.iter().any(|a| ["-d", "--delete"].contains(a)) {
        return Vec::new();
    }
    refs.into_iter()
        // `git push origin tag v1` is the long form of `refs/tags/v1`.
        .filter(|w| *w != "tag")
        .map(|w| w.split_once(':').map_or(w, |(source, _)| source))
        .filter(|source| !source.is_empty())
        .map(str::to_string)
        .collect()
}

fn what_it_sends(args: &[String]) -> Sends {
    let (flags, refs) = push_words(args);
    let has = |names: &[&str]| flags.iter().any(|flag| names.contains(flag));
    let deletes = |name: &&str| name.len() > 1 && name.starts_with(':');
    let every = has(&["--all", "--branches", "--mirror"]);
    if has(&["-d", "--delete", "-n", "--dry-run"])
        || (!refs.is_empty() && refs.iter().all(deletes))
        || (refs.is_empty() && !every && has(&["--tags"]))
    {
        Sends::Nothing
    } else if every || refs.iter().any(|name| *name == ":" || name.contains('*')) {
        Sends::Every
    } else {
        Sends::Named
    }
}

/// The flags of a push without the values of options, and its refspecs, which are the plain words after
/// the remote, without the `+` of a forced one.
fn push_words(args: &[String]) -> (Vec<&str>, Vec<&str>) {
    let (mut flags, mut words) = (Vec::new(), Vec::new());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--repo" | "-o" | "--push-option" | "--receive-pack" | "--exec" => {
                it.next();
            }
            // A redirection (`2>&1`, `>log`, `> log`) is not a refspec.
            s if s.ends_with(['<', '>']) => {
                it.next();
            }
            s if s.contains(['<', '>']) => {}
            s if s.starts_with('-') => flags.push(s),
            s => words.push(s),
        }
    }
    let refs = words.into_iter().skip(1);
    (flags, refs.map(|w| w.trim_start_matches('+')).collect())
}

/// Positional words of a `gh` command, skipping global options like `-R owner/repo`.
fn gh_positionals(args: &[String]) -> impl Iterator<Item = &str> {
    let mut skip_next = false;
    args.iter().filter_map(move |a| {
        if skip_next {
            skip_next = false;
            return None;
        }
        match a.as_str() {
            "-R" | "--repo" | "--hostname" => {
                skip_next = true;
                None
            }
            s if s.starts_with('-') => None,
            s => Some(s),
        }
    })
}
