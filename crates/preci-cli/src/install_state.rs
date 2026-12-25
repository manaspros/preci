//! What is really installed, for the current repo and environment. The guided setup, `preci add`
//! and `remove`, `preci doctor` and `preci status` all ask [`look`], so they agree.
//!
//! The install record says what preci once did. [`look`] checks that against the agents' config
//! files, the git hook, the settings file and the programs they call, and against where we are:
//! an entry for another repo does nothing here.

use std::path::{Path, PathBuf};

use preci_agents::claude::registration::config_dir_var;
use preci_agents::claude::{ClaudePart, MemoryPart, SKILL};
use preci_agents::claude_like::{self, LikePart};
use preci_agents::codex::CodexPart;
use preci_agents::copilot::CopilotPart;
use preci_agents::cursor::CursorPart;
use preci_agents::githook::{GitHookPart, hooks_moved_to};
use preci_agents::mcp::McpPart;
use preci_agents::skill::SkillPart;
use preci_agents::verify::{EditState, edit_state, look as look_at};
use preci_agents::{
    Edit, EditKind, InstallCtx, Manifest, ManifestEntry, Part, program_exists, settings,
};

use preci_core::paths::shown;

use crate::parts::{self, PartDef};

/// Whom a recorded entry is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Place {
    /// The user, in the folder the agent reads now.
    User,
    /// This repo.
    Here,
    /// A config folder the agent does not read (`CLAUDE_CONFIG_DIR` or `CODEX_HOME` changed).
    Elsewhere(PathBuf),
    /// Another repo.
    Other(PathBuf),
    /// A folder that no longer exists.
    Gone(PathBuf),
}

/// What `preci doctor --fix` may do about a problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Repair {
    /// Run `preci add <part>` again.
    Add { part: &'static str, project: bool },
    /// Drop the records of folders that no longer exist.
    Forget,
}

/// Something that keeps an installed part from working, or a record nothing stands behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Problem {
    pub part: &'static str,
    /// What is wrong, with no full stop.
    pub message: String,
    /// The command that puts it right.
    pub fix: String,
    /// `None` when only a person can decide.
    pub repair: Option<Repair>,
    /// About the MCP registration or the folder the agent reads: the fix is known at once, so
    /// `preci status` gives it instead of pointing at doctor.
    pub direct: bool,
}

/// One part, as it is.
#[derive(Debug, Clone)]
pub(crate) struct PartState {
    pub def: &'static PartDef,
    /// It is there for this user or repo, whole or not (for a switch: it is on).
    pub on: bool,
    /// It does its job here.
    pub works: bool,
    pub problems: Vec<Problem>,
    /// Facts that are not problems, one plain sentence each with no full stop.
    pub notes: Vec<String>,
    /// Other repos it is installed in.
    pub other_repos: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub(crate) struct Installed {
    pub parts: Vec<PartState>,
    pub manifest: Manifest,
    /// Recorded entries for this user and repo that were found in place.
    pub in_place: usize,
    /// The MCP registration is on record, but Claude Code's config could not be read.
    pub mcp_unchecked: bool,
}

impl Installed {
    pub fn part(&self, name: &str) -> &PartState {
        self.parts
            .iter()
            .find(|p| p.def.name == name)
            .expect("every part is looked at")
    }

    pub fn problems(&self) -> impl Iterator<Item = &Problem> {
        self.parts.iter().flat_map(|p| &p.problems)
    }

    /// Whether anything of preci's is there for this user or repo, apart from the switches.
    pub fn anything(&self) -> bool {
        let mine = |p: &PartState| !parts::OF_THE_REPO.contains(&p.def.name);
        self.parts
            .iter()
            .any(|p| p.on && !p.def.on_by_default && mine(p))
    }
}

/// The folder Claude Code reads the user's settings from: `CLAUDE_CONFIG_DIR`, else `~/.claude`.
fn claude_dir(ctx: &InstallCtx) -> PathBuf {
    config_dir_var().map_or_else(|| ctx.home.join(".claude"), PathBuf::from)
}

fn same_path(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// Whether `dir` was deleted. A folder on a drive that is not there now does not count.
fn is_gone(dir: &Path) -> bool {
    !dir.exists() && dir.ancestors().last().is_some_and(Path::exists) && !is_unmounted(dir)
}

/// Whether `dir` is on a disk that is not mounted now, as far as one can tell. On Windows the
/// drive letter is missing then, which [`is_gone`] sees.
#[cfg(unix)]
fn is_unmounted(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let fstab = std::fs::read_to_string("/etc/fstab").unwrap_or_default();
    on_unmounted_disk(dir, &fstab, |p| std::fs::metadata(p).ok().map(|m| m.dev()))
}

#[cfg(not(unix))]
fn is_unmounted(_: &Path) -> bool {
    false
}

/// A mounted disk has another device number than the folder around it. `dir` is on a missing disk
/// when it is below a mount point of `fstab` that has none now, or below one of the folders where
/// systems mount disks and nothing on the way to it is mounted.
#[cfg(any(unix, test))]
fn on_unmounted_disk(dir: &Path, fstab: &str, device: impl Fn(&Path) -> Option<u64>) -> bool {
    let mounted = |point: &Path| {
        let own = device(point);
        own.is_some() && point.parent().is_none_or(|p| device(p) != own)
    };
    let listed = fstab
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_whitespace().nth(1))
        .map(|p| p.replace("\\040", " "));
    for point in listed {
        let point = Path::new(&point);
        if point.has_root() && dir.starts_with(point) && !mounted(point) {
            return true;
        }
    }
    ["/Volumes", "/mnt", "/media", "/run/media"]
        .iter()
        .any(|disks| {
            dir.starts_with(disks)
                && !dir
                    .ancestors()
                    .take_while(|p| p.starts_with(disks))
                    .any(mounted)
        })
}

/// Whom `entry` is for.
pub(crate) fn place_of(entry: &ManifestEntry, ctx: &InstallCtx) -> Place {
    let file = &entry.edit.file;
    let up = |n: usize| file.ancestors().nth(n).unwrap_or(file).to_path_buf();
    let id = entry.edit.preci_id.as_str();
    if id == "git-hook.pre-push" {
        let common = up(2);
        if ctx
            .repo
            .as_ref()
            .is_some_and(|r| same_path(&r.common_dir, &common))
        {
            return Place::Here;
        }
        let root = match common.parent() {
            Some(root) if common.ends_with(".git") => root.to_path_buf(),
            _ => common.clone(),
        };
        return if is_gone(&common) {
            Place::Gone(root)
        } else {
            Place::Other(root)
        };
    }
    let (dir, current) = if id.starts_with("claude.") {
        (
            up(if id == "claude.skill" { 3 } else { 1 }),
            claude_dir(ctx),
        )
    } else if id.starts_with("codex.") {
        (up(1), CodexPart::new().codex_home(ctx))
    } else if id.starts_with("copilot.") {
        // `mcp-config.json` is in the folder itself, the hooks file one level down.
        let levels = if id == "copilot.mcp" { 1 } else { 2 };
        (up(levels), CopilotPart::new().copilot_home(ctx))
    } else if id.starts_with("cursor.") {
        (up(1), CursorPart::new().cursor_home(ctx))
    } else if let Some(like) = id.split('.').next().and_then(claude_like::by_name) {
        // Only the file of `grok` is one level down.
        let levels = if like.name == "grok" { 2 } else { 1 };
        (up(levels), like.folder(&ctx.home))
    } else {
        return Place::User;
    };
    if same_path(&dir, &current) {
        return Place::User;
    }
    let root = dir.parent().unwrap_or(&dir).to_path_buf();
    let default = ctx.home.join(".claude");
    if dir.ends_with(".claude") && !same_path(&dir, &default) {
        if ctx.repo.as_ref().is_some_and(|r| same_path(&r.root, &root)) {
            return Place::Here;
        }
        if is_gone(&root) {
            return Place::Gone(root);
        }
        if root.join(".git").exists() {
            return Place::Other(root);
        }
    }
    if is_gone(&dir) && is_gone(&root) {
        return Place::Gone(dir);
    }
    Place::Elsewhere(dir)
}

/// The parts as they would be installed now, for the user or (Claude Code) for this repo.
pub(crate) fn planned(name: &str, project: bool, ctx: &InstallCtx) -> Vec<Edit> {
    let part: Box<dyn Part> = match name {
        "claude" => Box::new(ClaudePart::new(project).config_dir(config_dir_var())),
        "codex" => Box::new(CodexPart::new()),
        "copilot" => Box::new(CopilotPart::new()),
        "cursor" => Box::new(CursorPart::new()),
        "skill" => Box::new(SkillPart),
        "git-hook" => Box::new(GitHookPart::new()),
        "mcp" => Box::new(McpPart::detected().claude_config_dir(config_dir_var())),
        "memory" => Box::new(MemoryPart::default().config_dir(config_dir_var())),
        name => match claude_like::by_name(name) {
            Some(like) => Box::new(LikePart::new(like)),
            None => return vec![],
        },
    };
    // A part that cannot be installed here has nothing here.
    part.plan(ctx).unwrap_or_default()
}

/// Look at every part.
pub(crate) fn look(ctx: &InstallCtx) -> Result<Installed, preci_agents::Error> {
    let manifest = Manifest::load(&ctx.config_dir)?;
    let (settings, _) = settings::load_checked(&ctx.config_dir);
    let mut all = Installed {
        parts: vec![],
        in_place: 0,
        mcp_unchecked: false,
        manifest,
    };
    for def in &parts::ALL {
        let mut state = PartState {
            def,
            on: false,
            works: false,
            problems: vec![],
            notes: vec![],
            other_repos: vec![],
        };
        match def.name {
            "guard" => look_at_switch(&mut state, settings.guard, &mut all, ctx),
            "flaky" => look_at_switch(&mut state, settings.flaky, &mut all, ctx),
            "signoff" => look_at_switch(&mut state, settings.signoff, &mut all, ctx),
            name if parts::OF_THE_REPO.contains(&name) => {
                let found = crate::repo_parts::look(name, ctx);
                (state.on, state.works) = (found.on, found.on);
                state.notes = found.notes;
            }
            "ci" => look_at_switch(&mut state, settings.ci, &mut all, ctx),
            "stats" => look_at_switch(&mut state, settings.stats, &mut all, ctx),
            "fix" => look_at_switch(&mut state, settings.fix, &mut all, ctx),
            _ => look_at_part(&mut state, &mut all, ctx),
        }
        all.parts.push(state);
    }
    Ok(all)
}

/// A switch in preci's settings file: the file decides, the record only explains.
fn look_at_switch(state: &mut PartState, on: bool, all: &mut Installed, ctx: &InstallCtx) {
    let name = state.def.name;
    state.on = on;
    state.works = on;
    let record = if state.def.on_by_default {
        format!("{name}-off")
    } else {
        name.to_string()
    };
    for e in all.manifest.entries.iter().filter(|e| e.part == record) {
        if look_at(&e.edit, ctx) == EditState::Present {
            all.in_place += 1;
            continue;
        }
        let (says, now) = if state.def.on_by_default {
            ("off", "the settings file no longer says so")
        } else {
            ("on", "its entry is missing from the settings file")
        };
        state.problems.push(Problem {
            part: name,
            message: format!("{name}: preci's record says it is {says}, but {now}"),
            fix: format!("preci add {name}"),
            repair: (!state.def.on_by_default).then_some(Repair::Add {
                part: name,
                project: false,
            }),
            direct: false,
        });
    }
}

/// What was found for one part in one place.
#[derive(Default)]
struct Found {
    missing: Vec<Edit>,
    /// Programs that are called and are not there, each once.
    gone_programs: Vec<String>,
    /// Changed files that no longer run preci.
    broken_files: Vec<PathBuf>,
    changed_files: Vec<PathBuf>,
    mcp_missing: bool,
    taken: Option<String>,
    unchecked: bool,
    in_place: usize,
}

fn is_mcp(edit: &Edit) -> bool {
    matches!(
        edit.preci_id.as_str(),
        "claude.mcp" | "codex.mcp" | "copilot.mcp" | "cursor.mcp"
    )
}

fn find<'a>(edits: impl Iterator<Item = &'a Edit>, ctx: &InstallCtx) -> Found {
    let mut f = Found::default();
    for edit in edits {
        match look_at(edit, ctx) {
            EditState::Present => f.in_place += 1,
            EditState::Unchecked => f.unchecked = true,
            EditState::Missing if edit.preci_id == "claude.mcp" => f.mcp_missing = true,
            EditState::Missing => f.missing.push(edit.clone()),
            EditState::Changed { works: true } => f.changed_files.push(edit.file.clone()),
            EditState::Changed { works: false } => f.broken_files.push(edit.file.clone()),
            EditState::Taken { runs } => f.taken = Some(runs),
            EditState::ProgramGone { program } => {
                if !f.gone_programs.contains(&program) {
                    f.gone_programs.push(program);
                }
            }
        }
    }
    f
}

impl Found {
    /// Whether what is there runs preci on a push. A missing skill or MCP server does not stop
    /// that.
    fn hooks_work(&self) -> bool {
        self.gone_programs.is_empty()
            && self.broken_files.is_empty()
            && !self
                .missing
                .iter()
                .any(|e| !is_mcp(e) && e.preci_id != "claude.skill")
    }
}

/// `add <part>` as a command, and as a repair.
fn add_again(part: &'static str, project: bool) -> (String, Repair) {
    let flag = if project { " --project" } else { "" };
    (
        format!("preci add {part}{flag}"),
        Repair::Add { part, project },
    )
}

const NO_MCP: &str = "its search tools (the MCP server) are not registered in Claude Code";

/// Claude Code, Codex, the git hook or the search tools.
fn look_at_part(state: &mut PartState, all: &mut Installed, ctx: &InstallCtx) {
    let name = state.def.name;
    let entries: Vec<(Place, Edit)> = all
        .manifest
        .entries
        .iter()
        .filter(|e| e.part == name)
        .map(|e| (place_of(e, ctx), e.edit.clone()))
        .collect();
    let at = |place: &Place| {
        entries
            .iter()
            .filter(|(p, _)| p == place)
            .map(|(_, e)| e)
            .collect::<Vec<_>>()
    };
    let repo_scoped = matches!(name, "claude" | "git-hook");

    for place in [Place::User, Place::Here] {
        let project = name == "claude" && place == Place::Here;
        if place == Place::Here && !(repo_scoped && ctx.repo.is_some()) {
            continue;
        }
        let recorded = at(&place);
        if recorded.is_empty() {
            if place == Place::User && name == "git-hook" {
                continue;
            }
            look_for_unrecorded(state, all, project, ctx);
            continue;
        }
        let found = find(recorded.iter().copied(), ctx);
        state.on = true;
        all.in_place += found.in_place;
        all.mcp_unchecked |= found.unchecked;
        state.works |= if name == "mcp" {
            found.in_place > 0 || found.unchecked
        } else {
            found.hooks_work()
        };
        report(state, &found, &recorded, project);
        if let Some(like) = claude_like::by_name(name)
            && let Some(file) = like.switched_off(&like.folder(&ctx.home))
        {
            state.works = false;
            state.problems.push(Problem {
                part: name,
                message: format!(
                    "{name}: `hooksDisabled` in {} turns off all hooks, so preci's don't run. Take it out if you want them",
                    shown(&file)
                ),
                fix: "preci status".into(),
                repair: None,
                direct: true,
            });
        }
        if name == "claude" && !recorded.iter().any(|e| is_mcp(e)) {
            look_for_registration(state, all, project, ctx);
        }
    }
    if name == "git-hook" {
        look_at_other_hook_managers(state, ctx);
    }
    if name == "mcp" {
        look_at_shared_registration(state, all, ctx);
    }

    for (place, _) in &entries {
        match place {
            Place::Other(root) if !state.other_repos.contains(root) => {
                state.other_repos.push(root.clone());
                let found = find(at(place).into_iter(), ctx);
                let shown = shown(root);
                if !found.hooks_work() || found.mcp_missing {
                    let flag = if name == "claude" { " --project" } else { "" };
                    state.notes.push(format!(
                        "{name} does not work in another repo, {shown} — fix it there: cd \"{shown}\"; preci add {name}{flag}"
                    ));
                }
            }
            _ => {}
        }
    }
    if !state.on && !state.other_repos.is_empty() && state.notes.is_empty() {
        state.notes.push(format!(
            "{name} is installed in another repo ({}), not here — add: preci add {name}",
            list(&state.other_repos)
        ));
    }
    let mut seen: Vec<&PathBuf> = vec![];
    for (place, _) in &entries {
        match place {
            Place::Gone(dir) if !seen.contains(&dir) => {
                seen.push(dir);
                state.problems.push(Problem {
                    part: name,
                    message: format!(
                        "{name}: recorded for {}, which no longer exists",
                        shown(dir)
                    ),
                    fix: "preci doctor --fix".into(),
                    repair: Some(Repair::Forget),
                    direct: false,
                });
            }
            // Only worth a word when nothing works where the agent looks.
            Place::Elsewhere(dir) if !state.on && !seen.contains(&dir) => {
                seen.push(dir);
                let (agent, now) = match name {
                    "codex" => ("Codex", CodexPart::new().codex_home(ctx)),
                    "copilot" => ("Copilot CLI", CopilotPart::new().copilot_home(ctx)),
                    "cursor" => ("Cursor", CursorPart::new().cursor_home(ctx)),
                    name => match claude_like::by_name(name) {
                        Some(like) => (like.title, like.folder(&ctx.home)),
                        None => ("Claude Code", claude_dir(ctx)),
                    },
                };
                let (what, effect) = if name == "mcp" {
                    ("search tools", "it does not see them")
                } else {
                    ("hooks", "they do not run")
                };
                let (fix, repair) = add_again(name, false);
                state.problems.push(Problem {
                    part: name,
                    message: format!(
                        "{agent} reads its settings from {}, but preci's {what} are in {}, so {effect}",
                        shown(&now),
                        shown(dir)
                    ),
                    fix,
                    repair: Some(repair),
                    direct: true,
                });
            }
            _ => {}
        }
    }
}

pub(crate) fn list(paths: &[PathBuf]) -> String {
    let shown: Vec<String> = paths.iter().map(|p| shown(p)).collect();
    shown.join(", ")
}

/// Turn what was found in one place into problems and notes.
fn report(state: &mut PartState, found: &Found, recorded: &[&Edit], project: bool) {
    let name = state.def.name;
    let (fix, repair) = add_again(name, project);
    let mut problem = |message: String, fix: &str, repair: Option<&Repair>, direct: bool| {
        state.problems.push(Problem {
            part: name,
            message,
            fix: fix.to_string(),
            repair: repair.cloned(),
            direct,
        });
    };
    if !found.missing.is_empty() {
        let mut files: Vec<PathBuf> = vec![];
        for e in &found.missing {
            if !files.contains(&e.file) {
                files.push(e.file.clone());
            }
        }
        let ids: Vec<&str> = found.missing.iter().map(|e| e.preci_id.as_str()).collect();
        let (ies, are) = if ids.len() == 1 {
            ("y", "is")
        } else {
            ("ies", "are")
        };
        problem(
            format!(
                "{name}: preci's entr{ies} ({}) {are} missing from {}",
                ids.join(", "),
                list(&files)
            ),
            &fix,
            Some(&repair),
            false,
        );
    }
    let bare = |program: &String| !program.contains(['/', '\\']);
    if project && found.gone_programs.iter().any(bare) {
        // Adding it again writes the same name.
        let message = format!("{name}: {}", crate::cmd::add::NOT_ON_PATH);
        problem(message, "preci status", None, false);
    } else if !found.gone_programs.is_empty() {
        problem(
            format!(
                "{name}: it calls preci at {}, which no longer exists, so nothing is checked",
                found.gone_programs.join(", ")
            ),
            &fix,
            Some(&repair),
            false,
        );
    }
    for file in &found.broken_files {
        problem(
            format!(
                "{name}: you changed {} and it no longer runs preci (adding it again keeps a copy of your version)",
                shown(file)
            ),
            &fix,
            None,
            false,
        );
    }
    // Agents that read two folders would get two texts.
    let old_skill = |e: &&Edit| {
        e.preci_id.ends_with(".skill")
            && edit_state(e) == EditState::Present
            && matches!(&e.kind, EditKind::WriteFile { contents } if contents != SKILL)
    };
    if let Some(skill) = recorded.iter().find(|e| old_skill(e)) {
        problem(
            format!(
                "{name}: the skill in {} is from another version of preci",
                shown(&skill.file)
            ),
            &fix,
            Some(&repair),
            false,
        );
    }
    if found.mcp_missing {
        // Without the command the repair would change nothing.
        let cli = ClaudePart::new(false).cli_found();
        problem(
            format!("{name}: {NO_MCP} any more"),
            &fix,
            cli.then_some(&repair),
            true,
        );
    }
    if let Some(runs) = &found.taken {
        let codex = recorded
            .iter()
            .any(|e| is_mcp(e) && e.preci_id == "codex.mcp");
        let p = taken(name, runs, codex && name != "claude", project);
        problem(p.message, &p.fix, None, true);
    }
    for file in &found.changed_files {
        state.notes.push(format!(
            "you changed {}, so preci leaves it as it is",
            shown(file)
        ));
    }
}

fn taken(name: &'static str, runs: &str, codex: bool, project: bool) -> Problem {
    let scope = if project { "project" } else { "user" };
    let (agent, fix) = if codex {
        ("Codex", "codex mcp remove preci".to_string())
    } else if let "copilot" | "cursor" = name {
        // They have no command for it. Adding the part again names the file.
        let agent = if name == "cursor" {
            "Cursor"
        } else {
            "Copilot CLI"
        };
        (agent, format!("preci add {name}"))
    } else {
        (
            "Claude Code",
            format!("claude mcp remove preci --scope {scope}"),
        )
    };
    Problem {
        part: name,
        message: format!(
            "{name}: {agent} has an MCP server named `preci` that runs `{runs}`, not preci, so the search tools are not there (remove it, then add {name} again)"
        ),
        fix,
        repair: None,
        direct: true,
    }
}

/// preci's own entries that are there although the record has none for this place.
fn look_for_unrecorded(
    state: &mut PartState,
    all: &mut Installed,
    project: bool,
    ctx: &InstallCtx,
) {
    let name = state.def.name;
    // A skill file without a record may be anyone's.
    if matches!(name, "mcp" | "skill") {
        return;
    }
    let plan = planned(name, project, ctx);
    // The hooks are what makes the part; a skill file alone is not an install.
    let hooks: Vec<&Edit> = plan
        .iter()
        .filter(|e| !is_mcp(e) && e.preci_id != "claude.skill" && !e.preci_id.ends_with(".version"))
        .collect();
    let found = find(hooks.iter().copied(), ctx);
    if hooks.is_empty() || found.missing.len() + found.broken_files.len() == hooks.len() {
        return;
    }
    state.on = true;
    state.works |= found.hooks_work();
    if !found.hooks_work() {
        report(state, &found, &[], project);
        return;
    }
    let (fix, repair) = add_again(name, project);
    state.problems.push(Problem {
        part: name,
        message: format!(
            "{name}: preci's hooks are in {}, but not in its install record, so it cannot undo them exactly",
            shown(&hooks[0].file)
        ),
        fix,
        repair: Some(repair),
        direct: false,
    });
    if name == "claude" {
        look_for_registration(state, all, project, ctx);
    }
}

/// Claude Code's hooks are recorded without an MCP registration: is there one all the same?
fn look_for_registration(state: &mut PartState, all: &Installed, project: bool, ctx: &InstallCtx) {
    let recorded = all.manifest.entries.iter().any(|e| {
        e.edit.preci_id == "claude.mcp"
            && matches!(place_of(e, ctx), Place::User | Place::Here)
            && look_at(&e.edit, ctx) != EditState::Missing
    });
    let seen = planned("claude", project, ctx)
        .iter()
        .find(|e| is_mcp(e))
        .map(|e| look_at(e, ctx));
    match seen {
        Some(EditState::Present) => {}
        Some(EditState::Taken { runs }) => {
            state.problems.push(taken("claude", &runs, false, project));
        }
        _ if recorded => {}
        _ => {
            let (fix, repair) = add_again("claude", project);
            state.problems.push(Problem {
                part: "claude",
                message: format!(
                    "preci's hooks are installed, but {NO_MCP}. That needs the `claude` command on your PATH"
                ),
                fix,
                repair: ClaudePart::new(false).cli_found().then_some(repair),
                direct: true,
            });
        }
    }
}

/// The search tools are there when any part registered them, or when they simply are there.
fn look_at_shared_registration(state: &mut PartState, all: &mut Installed, ctx: &InstallCtx) {
    let recorded = all
        .manifest
        .entries
        .iter()
        .filter(|e| is_mcp(&e.edit) && matches!(place_of(e, ctx), Place::User | Place::Here))
        .map(|e| e.edit.clone());
    let edits: Vec<Edit> = recorded.chain(planned("mcp", false, ctx)).collect();
    for (i, edit) in edits.iter().enumerate() {
        let on_record = i < edits.len() - planned("mcp", false, ctx).len();
        match look_at(edit, ctx) {
            EditState::Present => (state.on, state.works) = (true, true),
            EditState::Unchecked if on_record => {
                (state.on, state.works) = (true, true);
                all.mcp_unchecked = true;
            }
            _ => {}
        }
    }
}

/// The git hook when `core.hooksPath`, lefthook or husky decides what git runs.
fn look_at_other_hook_managers(state: &mut PartState, ctx: &InstallCtx) {
    let Some(repo) = &ctx.repo else { return };
    if let Ok(Some(wired)) = GitHookPart::new().wired(ctx) {
        state.on = true;
        let works = program_exists(&wired.program);
        state.works |= works;
        if works {
            state.notes.push(format!(
                "git-hook is wired by hand in {}",
                shown(&wired.file)
            ));
        } else {
            state.problems.push(Problem {
                part: "git-hook",
                message: format!(
                    "git-hook: {} calls preci at {}, which no longer exists, so pushes are not checked",
                    shown(&wired.file),
                    wired.program
                ),
                fix: "preci add git-hook".into(),
                repair: None,
                direct: false,
            });
        }
        return;
    }
    if state.on
        && let Some(dir) = hooks_moved_to(repo)
    {
        state.works = false;
        state.problems.push(Problem {
            part: "git-hook",
            message: format!(
                "git-hook: git reads its hooks from {} (core.hooksPath), so the one preci wrote does not run",
                shown(&dir)
            ),
            fix: "preci add git-hook".into(),
            repair: None,
            direct: false,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use preci_agents::settings::FlagOffPart;
    use preci_agents::signoff::SignoffPart;
    use preci_agents::{EditKind, apply};

    fn ctx(dir: &Path) -> InstallCtx {
        InstallCtx {
            home: dir.join("home"),
            config_dir: dir.join("cfg"),
            preci_exe: std::env::current_exe().unwrap(),
            repo: None,
        }
    }

    #[test]
    fn a_repo_on_a_disk_that_is_not_mounted_is_not_gone() {
        // Device 1 is the system disk, 2 an extra one.
        let devices = |extra: &'static [&'static str]| {
            move |p: &Path| {
                let there = [
                    "/",
                    "/Volumes",
                    "/mnt",
                    "/mnt/usb",
                    "/media",
                    "/media/me",
                    "/data",
                ];
                if extra.iter().any(|e| p == Path::new(e)) {
                    Some(2)
                } else {
                    there.iter().any(|t| p == Path::new(t)).then_some(1)
                }
            }
        };
        let fstab = "# disks\nUUID=1 / ext4 defaults 0 1\nUUID=2 /data ext4 defaults 0 2\nUUID=3 none swap sw 0 0\n";
        let missing = |dir: &str, extra| on_unmounted_disk(Path::new(dir), fstab, devices(extra));
        for dir in [
            "/Volumes/Work/app",
            "/mnt/usb/app",
            "/media/me/stick/app",
            "/data/app",
        ] {
            assert!(missing(dir, &[]), "{dir} is on a missing disk");
        }
        for (dir, disk) in [
            ("/Volumes/Work/app", &["/Volumes/Work"] as &[&str]),
            ("/mnt/usb/app", &["/mnt/usb"]),
            ("/media/me/stick/app", &["/media/me/stick"]),
            ("/data/app", &["/data"]),
        ] {
            assert!(!missing(dir, disk), "{dir} was deleted");
        }
        assert!(!missing("/home/me/app", &[]));
    }

    fn on(name: &str, ctx: &InstallCtx) -> bool {
        look(ctx).unwrap().part(name).on
    }

    #[test]
    fn switches_and_shared_registrations_count_as_they_are() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        // On by default; off only while the settings file says so.
        assert!(on("guard", &ctx) && on("flaky", &ctx) && !on("signoff", &ctx));
        apply(&[&FlagOffPart::guard(), &SignoffPart], &ctx, false).unwrap();
        assert!(!on("guard", &ctx) && on("flaky", &ctx) && on("signoff", &ctx));

        // The search tools count as installed when `claude` (or `codex`) registered them.
        let mut m = Manifest::load(&ctx.config_dir).unwrap();
        m.entries.push(ManifestEntry {
            part: "claude".into(),
            edit: Edit {
                file: claude_dir(&ctx).join("settings.json"),
                kind: EditKind::Command {
                    argv: vec!["claude".into(), "--".into(), "preci".into()],
                    undo: vec![],
                },
                preci_id: "claude.mcp".into(),
            },
            before_sha256: None,
            original_bytes_path: None,
            after_sha256: None,
            made_folders: None,
        });
        m.save(&ctx.config_dir).unwrap();
        assert!(on("claude", &ctx));
        assert!(on("mcp", &ctx));
    }
}
