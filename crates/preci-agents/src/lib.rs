//! preci per-agent adapters, starting with the reversible install framework.
//!
//! An agent integration is a [`Part`]: it plans a list of [`Edit`]s (JSON or TOML inserts, whole
//! files, or CLI commands). [`apply`] performs them and records what it did in the install
//! manifest; [`remove`] undoes them.
//!
//! # Byte-for-byte restore
//!
//! Before preci first edits a file it stores the original bytes under
//! `<config_dir>/preci/backups/<sha256>`, and records the hash of the file right after its edit.
//! On [`remove`], if the file still has that hash, the original bytes are written back, so the
//! file is identical to what it was. If the user changed the file in the meantime, preci removes
//! only the bytes of its own entries.
//!
//! # Whose entry is it
//!
//! The record is not the only evidence. preci's hooks and MCP entries are recognised by the
//! command they run ([`owned`]), so an entry that is there without a record, or that the user
//! edited, is taken over instead of added a second time, and is found again on [`remove`]. A file
//! preci wrote whole and the user changed is never replaced without a copy in
//! `<config_dir>/preci/replaced/`.

pub mod claude;
pub mod claude_like;
pub mod codex;
mod config_dir;
pub mod copilot;
pub mod cursor;
pub mod githook;
mod jsonpatch;
mod manifest;
pub mod mcp;
mod owned;
mod process;
pub mod settings;
pub mod signoff;
pub mod skill;
mod toml_edit;
pub mod verify;

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use preci_core::git::Repo;
use preci_core::paths::shown;

pub use owned::{program_exists, same_program};

use claude::registration::{Home, Registration};
#[cfg(unix)]
pub use config_dir::system_user_name;
pub use config_dir::{cache_dir, config_dir, home_dir, home_of_the_tester, system_home_dir};
use manifest::sha256_hex;
pub use manifest::{Edit, EditKind, Manifest, ManifestEntry};
use owned::{FlatHook, HookId};

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(
        "preci could not read or write {}: {source}. Check that you can write to it, then run `preci doctor`.",
        shown(path)
    )]
    Io { path: PathBuf, source: io::Error },
    #[error(
        "preci cannot read its install record at {path}: {detail}. Nothing was changed; run `preci doctor` to see what to do."
    )]
    Manifest { path: PathBuf, detail: String },
    #[error(
        "preci left {} unchanged because it is not valid {what}: {detail}. Fix or move that file, then run `preci setup` again.",
        shown(path)
    )]
    InvalidFile {
        path: PathBuf,
        what: String,
        detail: String,
    },
    #[error(
        "a command preci ran failed: {detail}. The command was `{command}`. Run it yourself to see why, then run `preci setup` again."
    )]
    CommandFailed { command: String, detail: String },
    #[error(
        "nothing is installed under the name `{part}`. See what preci has installed with `preci status`."
    )]
    NothingInstalled { part: String },
    #[error(
        "{agent} already has an MCP server named `preci` that runs `{runs}`, so preci left it alone. Remove it with `{remove}`, then run `preci add {part}` again."
    )]
    McpTaken {
        agent: &'static str,
        runs: String,
        /// The command (or the edit) that takes the other server out.
        remove: String,
        part: &'static str,
    },
    /// [`Error::McpTaken`] for an agent that has no command to remove a server.
    #[error(
        "{agent} already has an MCP server named `preci` that runs `{runs}`, so preci left it alone. Take the `preci` entry out of {}, then run `preci add {part}` again.",
        shown(file)
    )]
    McpEntryTaken {
        agent: &'static str,
        runs: String,
        file: PathBuf,
        part: &'static str,
    },
    /// The `claude` command refuses to add the server, and its config does not show why.
    #[error(
        "Claude Code says that it already has an MCP server named `preci`, but preci can't see what it runs, so preci left it alone. Look at it with `claude mcp get preci`. Remove it with `{remove}`, then run `preci add {part}` again."
    )]
    McpUnseen { remove: String, part: String },
    #[error("{0}")]
    Other(String),
}

/// Where preci installs: the user's home ([`home_dir`]), preci's config dir ([`config_dir`]), the preci
/// binary that hooks should call, and the current repository when there is one.
#[derive(Debug, Clone)]
pub struct InstallCtx {
    pub home: PathBuf,
    pub config_dir: PathBuf,
    pub preci_exe: PathBuf,
    pub repo: Option<Repo>,
}

/// One agent integration.
pub trait Part {
    fn name(&self) -> &'static str;
    /// One plain sentence saying what installing this part does.
    fn describe(&self) -> &'static str;
    /// True when the agent this part targets looks installed on this machine.
    fn detect(&self) -> bool;
    fn plan(&self, ctx: &InstallCtx) -> Result<Vec<Edit>>;
}

/// A human-readable change to one file (or the description of a command to run).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    pub path: PathBuf,
    /// Text before the change; `None` when the file did not exist (or for a command).
    pub before: Option<String>,
    /// Text after the change; `None` when the file is deleted (or for a command).
    pub after: Option<String>,
    /// Unified-diff-like rendering of the change.
    pub diff: String,
}

impl std::fmt::Display for FileDiff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.diff)
    }
}

impl FileDiff {
    /// The change in one line: what became of which file, or the command.
    pub fn line(&self) -> String {
        let did = match (&self.before, &self.after) {
            (None, None) => return self.diff.trim_end().to_string(),
            (None, Some(_)) => "created",
            (Some(_), None) => "deleted",
            (Some(_), Some(_)) => "changed",
        };
        format!("{did} {}", shown(&self.path))
    }

    /// The change of one file from `before` to `after`.
    pub fn files(path: &Path, before: Option<&[u8]>, after: Option<&[u8]>) -> FileDiff {
        let text = |b: Option<&[u8]>| b.map(|b| String::from_utf8_lossy(b).into_owned());
        let (before, after) = (text(before), text(after));
        let diff = render_diff(path, before.as_deref(), after.as_deref());
        FileDiff {
            path: path.to_path_buf(),
            before,
            after,
            diff,
        }
    }

    fn command(path: &Path, argv: &[String], undo: bool) -> FileDiff {
        let verb = if undo { "undo by running" } else { "run" };
        FileDiff {
            path: path.to_path_buf(),
            before: None,
            after: None,
            diff: format!("{verb}: {}\n", argv.join(" ")),
        }
    }
}

fn render_diff(path: &Path, before: Option<&str>, after: Option<&str>) -> String {
    const CONTEXT: usize = 3;
    let name = |present: bool, prefix: &str| {
        if present {
            format!("{prefix} {}\n", shown(path))
        } else {
            format!("{prefix} /dev/null\n")
        }
    };
    let b: Vec<&str> = before.unwrap_or("").lines().collect();
    let a: Vec<&str> = after.unwrap_or("").lines().collect();
    let prefix = b.iter().zip(&a).take_while(|(x, y)| x == y).count();
    let suffix = b[prefix..]
        .iter()
        .rev()
        .zip(a[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (b_mid, a_mid) = (&b[prefix..b.len() - suffix], &a[prefix..a.len() - suffix]);
    let ctx_start = prefix.saturating_sub(CONTEXT);
    let ctx_end = (b.len() - suffix + CONTEXT).min(b.len());

    let mut out = name(before.is_some(), "---");
    out.push_str(&name(after.is_some(), "+++"));
    out.push_str(&format!(
        "@@ -{},{} +{},{} @@\n",
        ctx_start + 1,
        ctx_end - ctx_start,
        ctx_start + 1,
        (ctx_end - ctx_start) - b_mid.len() + a_mid.len()
    ));
    for line in &b[ctx_start..prefix] {
        out.push_str(&format!(" {line}\n"));
    }
    for line in b_mid {
        out.push_str(&format!("-{line}\n"));
    }
    for line in a_mid {
        out.push_str(&format!("+{line}\n"));
    }
    for line in &b[b.len() - suffix..ctx_end] {
        out.push_str(&format!(" {line}\n"));
    }
    out
}

// ---------------------------------------------------------------------------------------------
// File helpers

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> Error + '_ {
    move |source| Error::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn read_opt(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_err(path)(e)),
    }
}

fn has_key(json: &[u8], key: &str) -> bool {
    let body = json.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(json);
    serde_json::from_slice::<serde_json::Value>(body).is_ok_and(|v| v.get(key).is_some())
}

/// True when the hooks file at `path` already names a `version`, which preci then leaves alone.
pub(crate) fn has_version(path: &Path) -> bool {
    fs::read(path).is_ok_and(|b| has_key(&b, "version"))
}

/// Write via a temp file and rename, for preci's own files (manifest, backups).
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(io_err(parent))?;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.preci-tmp"));
    fs::write(&tmp, bytes).map_err(io_err(&tmp))?;
    fs::rename(&tmp, path).map_err(io_err(path))
}

/// Write a user's file whole or not at all. Links and permissions stay.
fn write_user_file(path: &Path, bytes: Option<&[u8]>) -> Result<()> {
    match bytes {
        Some(bytes) => {
            preci_core::atomic::write_users(path, bytes).map_err(io_err(path))?;
            make_executable_if_script(path, bytes)
        }
        None => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_err(path)(e)),
        },
    }
}

/// A file that starts with `#!` (a git hook) must be executable or git ignores it.
#[cfg(unix)]
fn make_executable_if_script(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if !bytes.starts_with(b"#!") {
        return Ok(());
    }
    let mut perms = fs::metadata(path).map_err(io_err(path))?.permissions();
    perms.set_mode(perms.mode() | 0o111);
    fs::set_permissions(path, perms).map_err(io_err(path))
}

#[cfg(not(unix))]
fn make_executable_if_script(_path: &Path, _bytes: &[u8]) -> Result<()> {
    Ok(())
}

fn run_command(argv: &[String], at: Option<&Home>) -> Result<()> {
    let display = argv.join(" ");
    let Some((program, args)) = argv.split_first() else {
        return Err(Error::Other(
            "preci planned an empty command. This is a preci bug; run `preci doctor` and report it."
                .into(),
        ));
    };
    let mut command =
        process::command_for(program, args).map_err(|detail| Error::CommandFailed {
            command: display.clone(),
            detail,
        })?;
    if let Some(home) = at {
        home.prepare(&mut command);
    }
    let output = command
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| Error::CommandFailed {
            command: display.clone(),
            detail: e.to_string(),
        })?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(Error::CommandFailed {
        command: display,
        detail: match stderr.trim().trim_end_matches('.') {
            "" => output.status.to_string(),
            why => format!("{why} ({})", output.status),
        },
    })
}

/// Delete backup blobs no manifest entry points at any more.
fn gc_backups(manifest: &Manifest, config_dir: &Path) {
    let used: HashSet<&Path> = manifest
        .entries
        .iter()
        .filter_map(|e| e.original_bytes_path.as_deref())
        .collect();
    let Ok(dir) = fs::read_dir(Manifest::backups_dir(config_dir)) else {
        return;
    };
    for entry in dir.flatten() {
        if !used.contains(entry.path().as_path()) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Edits on file bytes

fn is_command(edit: &Edit) -> bool {
    matches!(edit.kind, EditKind::Command { .. })
}

/// Two edits that do exactly the same thing to the same place. Different parts may plan the
/// same edit (for example the MCP registration of `claude` and of `mcp`); such an edit is shared:
/// it is made once and undone only when the last part that planned it is removed.
fn same_edit(a: &Edit, b: &Edit) -> bool {
    a.file == b.file
        && a.preci_id == b.preci_id
        && serde_json::to_string(&a.kind).ok() == serde_json::to_string(&b.kind).ok()
}

/// True when a part other than `part` has recorded the same edit.
fn shared_with_other(manifest: &Manifest, part: &str, edit: &Edit) -> bool {
    manifest
        .entries
        .iter()
        .any(|e| e.part != part && same_edit(&e.edit, edit))
}

fn is_file_entry(entry: &ManifestEntry, file: &Path) -> bool {
    !is_command(&entry.edit) && entry.edit.file == file
}

/// Whether `entry` is a whole file that is `file` by another name: a folder on the way is a link.
/// Agents share their skills like that.
fn is_twin(entry: &ManifestEntry, file: &Path) -> bool {
    let same = || matches!((entry.edit.file.canonicalize(), file.canonicalize()), (Ok(a), Ok(b)) if a == b);
    matches!(entry.edit.kind, EditKind::WriteFile { .. }) && entry.edit.file != file && same()
}

fn apply_file_edit(edit: &Edit, work: Option<Vec<u8>>) -> Result<Option<Vec<u8>>> {
    match &edit.kind {
        EditKind::JsonInsert { pointer, value } => {
            jsonpatch::insert(&edit.file, work.as_deref(), pointer, value).map(Some)
        }
        EditKind::TomlInsert { table, value } => {
            toml_edit::insert(&edit.file, work.as_deref(), table, value).map(Some)
        }
        EditKind::WriteFile { contents } => Ok(Some(contents.clone().into_bytes())),
        EditKind::Command { .. } => Ok(work),
    }
}

/// Undo one edit on the file's current bytes, touching nothing that is not preci's.
fn undo_file_edit(
    edit: &Edit,
    work: Option<Vec<u8>>,
    original: &Original,
) -> Result<Option<Vec<u8>>> {
    let Some(current) = work.as_deref() else {
        return Ok(work);
    };
    if server_of_others(edit, current).is_some() {
        return Ok(work);
    }
    let changed = match &edit.kind {
        // A hooks file the user has added hooks to still needs its `version`.
        EditKind::JsonInsert { pointer, .. }
            if pointer == "/version" && has_key(current, "hooks") =>
        {
            None
        }
        EditKind::JsonInsert { pointer, value } => {
            jsonpatch::remove(&edit.file, current, pointer, value)?
        }
        EditKind::TomlInsert { table, .. } => toml_edit::remove(&edit.file, current, table)?,
        // A file preci wrote whole is only reverted if nobody has edited it since.
        EditKind::WriteFile { contents } => {
            return Ok(match original {
                _ if current != contents.as_bytes() => work,
                Original::Absent => None,
                Original::Bytes(bytes) => Some(bytes.clone()),
                // The original is gone from the backup store: never delete a file we cannot
                // put back.
                Original::Missing => work,
            });
        }
        EditKind::Command { .. } => None,
    };
    Ok(changed.or(work))
}

/// What a file looked like before preci first edited it.
enum Original {
    /// The file did not exist.
    Absent,
    Bytes(Vec<u8>),
    /// The file existed but its backup is no longer readable.
    Missing,
}

impl Original {
    fn load(backup: Option<&Path>) -> Original {
        match backup {
            None => Original::Absent,
            Some(path) => fs::read(path).map_or(Original::Missing, Original::Bytes),
        }
    }

    fn into_bytes(self) -> Option<Vec<u8>> {
        match self {
            Original::Bytes(b) => Some(b),
            Original::Absent | Original::Missing => None,
        }
    }
}

fn is_empty_for(edit: &Edit, bytes: &[u8]) -> bool {
    match edit.kind {
        EditKind::JsonInsert { .. } => jsonpatch::is_empty_document(bytes),
        EditKind::TomlInsert { .. } => toml_edit::is_empty_document(bytes),
        _ => false,
    }
}

// ---------------------------------------------------------------------------------------------
// apply / remove

/// Recorded as `after_sha256` once a file has been changed by someone other than preci.
const USER_MODIFIED: &str = "user-modified";

/// Key that identifies one edit in the manifest: (part, preci_id, file).
type EditKey = (String, String, PathBuf);

fn entry_key(entry: &ManifestEntry) -> EditKey {
    (
        entry.part.clone(),
        entry.edit.preci_id.clone(),
        entry.edit.file.clone(),
    )
}

/// What an install or a removal did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    pub diffs: Vec<FileDiff>,
    /// Plain sentences the person should read: a copy that was kept, a file that was left.
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ApplyOpts {
    /// Write nothing and run nothing.
    pub dry_run: bool,
    /// Leave a whole file the user changed as it is, instead of replacing it with a copy kept.
    /// For installs nobody asked for by name (`preci doctor --fix`, the guided setup).
    pub keep_changed: bool,
}

/// What [`remove_in`] covers.
#[derive(Default)]
pub struct RemoveOpts<'a> {
    /// Write nothing and run nothing.
    pub dry_run: bool,
    /// Only undo the entries this accepts; the rest stay installed and recorded.
    pub only: Option<&'a dyn Fn(&ManifestEntry) -> bool>,
    /// What the part would install here. Anything of it that is there without a record is
    /// removed too.
    pub planned: Vec<Edit>,
}

/// Install `parts`: [`apply_with`] without the notes.
pub fn apply(parts: &[&dyn Part], ctx: &InstallCtx, dry_run: bool) -> Result<Vec<FileDiff>> {
    let opts = ApplyOpts {
        dry_run,
        keep_changed: false,
    };
    Ok(apply_with(parts, ctx, opts)?.diffs)
}

/// Install `parts`.
///
/// Replace scope: an edit already in the manifest is replaced (not duplicated) only when its
/// `(part, preci_id, file)` matches a freshly planned edit, so applying twice leaves one entry.
/// Entries of the same part for other files are never touched: a repo-scoped part applied in
/// repo B leaves its edits in repo A alone. An edit a newer plan no longer produces is not
/// removed by `apply`; use [`remove`] for that.
///
/// With `dry_run` nothing is written and no command runs; the returned diffs show what would
/// change.
pub fn apply_with(parts: &[&dyn Part], ctx: &InstallCtx, opts: ApplyOpts) -> Result<Changes> {
    let mut manifest = Manifest::load(&ctx.config_dir)?;
    let mut planned: Vec<(String, Edit)> = Vec::new();
    for part in parts {
        for edit in part.plan(ctx)? {
            planned.push((part.name().to_string(), edit));
        }
    }
    let mut files: Vec<PathBuf> = Vec::new();
    for (_, edit) in planned.iter().filter(|(_, e)| !is_command(e)) {
        if !files.contains(&edit.file) {
            files.push(edit.file.clone());
        }
    }

    let mut out = Changes::default();
    for file in &files {
        let mine: Vec<&(String, Edit)> = planned
            .iter()
            .filter(|(_, e)| !is_command(e) && e.file == *file)
            .collect();
        apply_to_file(&mut manifest, mine, file, ctx, opts, &mut out)?;
    }
    for (part, edit) in planned.iter().filter(|(_, e)| is_command(e)) {
        apply_command(&mut manifest, part, edit, ctx, opts.dry_run, &mut out.diffs)?;
    }
    if !opts.dry_run {
        gc_backups(&manifest, &ctx.config_dir);
    }
    Ok(out)
}

/// The recorded entry a freshly planned edit replaces.
fn recorded<'a>(manifest: &'a Manifest, part: &str, edit: &Edit) -> Option<&'a ManifestEntry> {
    manifest
        .entries
        .iter()
        .find(|e| e.part == part && e.edit.preci_id == edit.preci_id && e.edit.file == edit.file)
}

/// What the MCP server named `preci` in `bytes` runs, when that is not preci.
fn server_of_others(edit: &Edit, bytes: &[u8]) -> Option<String> {
    let planned = owned::planned_server(edit)?;
    let (command, args) = owned::server_in(edit, bytes)?;
    (!owned::is_our_server(&command, &args, &planned)).then(|| command_line(&command, &args))
}

fn taken(edit: &Edit, runs: String) -> Error {
    let (agent, part) = match edit.preci_id.as_str() {
        "copilot.mcp" => ("Copilot CLI", "copilot"),
        "cursor.mcp" => ("Cursor", "cursor"),
        _ => {
            return Error::McpTaken {
                agent: "Codex",
                runs,
                remove: "codex mcp remove preci".into(),
                part: "codex",
            };
        }
    };
    Error::McpEntryTaken {
        agent,
        runs,
        file: edit.file.clone(),
        part,
    }
}

/// Whether `bytes`, without preci's entry, hold nothing that somebody else wrote. A hooks file
/// that preci made starts with a `version`.
fn nothing_left(edit: &Edit, bytes: &[u8]) -> bool {
    let only_version = || jsonpatch::read_value(bytes) == Some(serde_json::json!({"version": 1}));
    is_empty_for(edit, bytes) || (FlatHook::of(edit).is_some() && only_version())
}

/// Put `edit` into the file's bytes. `old` is the same edit as preci last recorded it.
fn place(edit: &Edit, old: Option<&Edit>, work: Option<Vec<u8>>) -> Result<Option<Vec<u8>>> {
    if let EditKind::JsonInsert { pointer, value } = &edit.kind
        && let Some(hook) = HookId::of(edit)
    {
        let was = old.and_then(|o| match &o.kind {
            EditKind::JsonInsert { value, .. } => Some(value),
            _ => None,
        });
        return jsonpatch::place_hook(&edit.file, work.as_deref(), pointer, value, &hook, was)
            .map(Some);
    }
    if let EditKind::JsonInsert { pointer, value } = &edit.kind
        && let Some(hook) = FlatHook::of(edit)
    {
        let was = old.and_then(|o| match &o.kind {
            EditKind::JsonInsert { value, .. } => Some(value),
            _ => None,
        });
        return jsonpatch::place_flat_hook(&edit.file, work.as_deref(), pointer, value, &hook, was)
            .map(Some);
    }
    if let (Some(planned), Some(bytes)) = (owned::planned_server(edit), work.as_deref())
        && let Some((command, _)) = owned::server_in(edit, bytes)
    {
        if let Some(runs) = server_of_others(edit, bytes) {
            return Err(taken(edit, runs));
        }
        if same_program(&command, &planned) {
            return Ok(work);
        }
        // Only the program moved: whatever else the user set on the server stays.
        if let EditKind::JsonInsert { pointer, .. } = &edit.kind {
            let key = format!("{pointer}/command");
            return jsonpatch::insert(&edit.file, Some(bytes), &key, &planned.into()).map(Some);
        }
        let key = format!("{}.command", owned::MCP_TABLE);
        let program = ::toml_edit::value(planned);
        return toml_edit::insert(&edit.file, Some(bytes), &key, &program).map(Some);
    }
    let work = match old {
        Some(old) => undo_file_edit(old, work, &Original::Absent)?,
        None => work,
    };
    apply_file_edit(edit, work)
}

fn server_is_ours(edit: &Edit, bytes: &[u8]) -> bool {
    owned::server_in(edit, bytes).is_some() && server_of_others(edit, bytes).is_none()
}

/// Take every copy of `edit` that is preci's out of the file's bytes, whether or not it was
/// recorded or edited since. `Ok(None)` when there is none; `Ok(Some(None))` when the file is
/// preci's as a whole.
fn strip(edit: &Edit, bytes: &[u8]) -> Result<Option<Option<Vec<u8>>>> {
    Ok(match &edit.kind {
        EditKind::JsonInsert { pointer, value } => {
            if let Some(hook) = HookId::of(edit) {
                jsonpatch::remove_hooks(&edit.file, bytes, pointer, &hook)?.map(Some)
            } else if let Some(hook) = FlatHook::of(edit) {
                jsonpatch::remove_flat_hooks(&edit.file, bytes, pointer, &hook)?.map(Some)
            } else if server_is_ours(edit, bytes) {
                jsonpatch::remove(&edit.file, bytes, pointer, value)?.map(Some)
            } else {
                None
            }
        }
        EditKind::TomlInsert { table, .. } => {
            let ours = match owned::planned_server(edit) {
                Some(_) => server_is_ours(edit, bytes),
                None => {
                    owned::is_switch(edit) && verify::edit_state(edit) == verify::EditState::Present
                }
            };
            if ours {
                toml_edit::remove(&edit.file, bytes, table)?.map(Some)
            } else {
                None
            }
        }
        EditKind::WriteFile { contents } => match edit.preci_id.as_str() {
            "claude.skill" | skill::ID if bytes == contents.as_bytes() => Some(None),
            "git-hook.pre-push" if githook::is_script(bytes) => Some(None),
            _ => None,
        },
        EditKind::Command { .. } => None,
    })
}

/// Copy what is the user's to `<config_dir>/preci/replaced/`, which preci never cleans up. The
/// copy's name starts with `name`. Returns where the copy is.
fn keep_copy(name: &str, bytes: &[u8], ctx: &InstallCtx, dry_run: bool) -> Result<PathBuf> {
    let copy = Manifest::path(&ctx.config_dir)
        .with_file_name("replaced")
        .join(format!("{name}.{}", &sha256_hex(bytes)[..12]));
    if !dry_run {
        write_atomic(&copy, bytes)?;
    }
    Ok(copy)
}

/// Settings of the user's on preci's server go with the server, which can't stand without its
/// program. So they are kept, and named.
fn keep_extra(
    extra: Option<owned::Extra>,
    file: &Path,
    ctx: &InstallCtx,
    dry_run: bool,
    out: &mut Changes,
) -> Result<()> {
    let Some(extra) = extra else {
        return Ok(());
    };
    let copy = keep_copy("mcp-server-preci", extra.text.as_bytes(), ctx, dry_run)?;
    out.notes.push(format!(
        "preci: the MCP server `preci` in {} had settings of yours ({}). The entry {} {}.",
        shown(file),
        extra.names,
        if dry_run {
            "would be kept in"
        } else {
            "is kept in"
        },
        shown(&copy)
    ));
    Ok(())
}

/// [`keep_extra`] when the change from `before` to `after` takes the server of `edit` out.
fn keep_server_extra(
    edit: &Edit,
    before: Option<&[u8]>,
    after: Option<&[u8]>,
    ctx: &InstallCtx,
    dry_run: bool,
    out: &mut Changes,
) -> Result<()> {
    let gone = after.is_none_or(|b| owned::server_in(edit, b).is_none());
    let extra = before
        .filter(|b| gone && server_is_ours(edit, b))
        .and_then(|b| owned::server_extra(edit, b));
    keep_extra(extra, &edit.file, ctx, dry_run, out)
}

fn apply_to_file(
    manifest: &mut Manifest,
    mut mine: Vec<&(String, Edit)>,
    file: &Path,
    ctx: &InstallCtx,
    opts: ApplyOpts,
    out: &mut Changes,
) -> Result<()> {
    let current = read_opt(file)?;

    // A whole file that holds something else than preci's own text was changed by the user (or
    // is the user's). It is kept, or replaced with a copy put aside first.
    let mut copy: Option<PathBuf> = None;
    // The git hook with lines of the user's, which stay.
    let mut mixed: Option<Vec<u8>> = None;
    let mut had_record = false;
    if let (Some(bytes), [(part, edit)]) = (&current, mine.as_slice())
        && let EditKind::WriteFile { contents } = &edit.kind
        && bytes != contents.as_bytes()
        && strip(edit, bytes)?.is_none()
    {
        let twin = || manifest.entries.iter().find(|e| is_twin(e, file));
        let old = recorded(manifest, part, edit).or_else(twin);
        had_record = old.is_some();
        let as_recorded = old.is_some_and(|o| {
            matches!(&o.edit.kind, EditKind::WriteFile { contents } if contents.as_bytes() == bytes)
        });
        if !had_record && edit.preci_id == skill::ID {
            return Err(skill::not_ours(file));
        }
        if !as_recorded && opts.keep_changed {
            out.notes.push(format!(
                "preci: you changed {}, so preci left it as it is.",
                shown(file)
            ));
            mine.clear();
        } else if !as_recorded {
            if edit.preci_id == "git-hook.pre-push" {
                mixed = githook::with_program(bytes, contents);
            }
            if mixed.is_some() {
                out.notes.push(format!(
                    "preci: {} has lines that are not preci's, so they stay. Look at that file if you do not want them.",
                    shown(file)
                ));
            } else {
                let name = file.file_name().unwrap_or_default().to_string_lossy();
                copy = Some(keep_copy(&name, bytes, ctx, opts.dry_run)?);
            }
        }
    }
    if mine.is_empty() {
        return Ok(());
    }

    // What the file looked like before preci ever touched it. Entries of preci's that are there
    // without a record are not part of that.
    let existing: Option<ManifestEntry> = manifest
        .entries
        .iter()
        .find(|e| is_file_entry(e, file))
        .cloned();
    let mut first_bytes: Option<Vec<u8>> = None;
    let (before_sha, original_path) = match &existing {
        Some(e) => (e.before_sha256.clone(), e.original_bytes_path.clone()),
        None => {
            let mut original = current.clone();
            for (_, edit) in &mine {
                if let Some(bytes) = original.as_deref()
                    && let Some(rest) = strip(edit, bytes)?
                {
                    original = rest.filter(|b| !nothing_left(edit, b));
                }
            }
            let sha = original.as_deref().map(sha256_hex);
            first_bytes = original;
            let path = sha
                .as_ref()
                .map(|s| Manifest::backups_dir(&ctx.config_dir).join(s));
            (sha, path)
        }
    };

    let untouched = existing
        .as_ref()
        .is_none_or(|e| current.as_deref().map(sha256_hex) == e.after_sha256);
    let mut work = current.clone();
    for (part, edit) in &mine {
        let old = recorded(manifest, part, edit).map(|e| &e.edit);
        work = match mixed.take() {
            Some(mixed) => Some(mixed),
            None => place(edit, old, work)?,
        };
    }
    if let Some(line) = work.as_deref().and_then(owned::line_of_others) {
        out.notes.push(format!(
            "preci: {} has a command that also runs preci: `{line}`. It is not preci's, so it stays, and preci may run twice. Look at that file.",
            shown(file)
        ));
    }

    if let Some(copy) = &copy {
        out.notes.push(format!(
            "preci: {} {}. {} {} {}.",
            if had_record {
                "you had changed"
            } else {
                "preci did not write what was in"
            },
            shown(file),
            if had_record { "Your version" } else { "It" },
            if opts.dry_run {
                "would be kept in"
            } else {
                "is kept in"
            },
            shown(copy)
        ));
    }
    if work != current {
        out.diffs
            .push(FileDiff::files(file, current.as_deref(), work.as_deref()));
    }
    if opts.dry_run {
        return Ok(());
    }

    // Always keep the original bytes of a pre-existing file, even when preci's edit leaves them
    // unchanged (for example a whole-file write of identical contents): remove must be able to
    // tell "preci's copy" from "the user's file" and must never delete the latter.
    if let (Some(bytes), Some(path)) = (&first_bytes, &original_path)
        && !path.exists()
    {
        write_atomic(path, bytes)?;
    }
    let missing = file.ancestors().skip(1).take_while(|dir| !dir.exists());
    let missing: Vec<&Path> = missing.collect();
    if work != current {
        write_user_file(file, work.as_deref())?;
    }
    for (part, edit) in mine {
        let made_folders = skill_levels(edit).and_then(|levels| {
            let mut made = match recorded(manifest, part, edit) {
                Some(old) => old.made_folders.clone()?,
                None => Vec::new(),
            };
            made.extend(missing.iter().take(levels).map(|dir| dir.to_path_buf()));
            Some(made)
        });
        for twin in manifest.entries.iter_mut().filter(|e| is_twin(e, file)) {
            twin.edit.kind = edit.kind.clone();
        }
        manifest.entries.retain(|e| {
            !(e.part == *part
                && !is_command(&e.edit)
                && e.edit.preci_id == edit.preci_id
                && e.edit.file == edit.file)
        });
        share(manifest, edit);
        manifest.entries.push(ManifestEntry {
            part: part.clone(),
            edit: edit.clone(),
            before_sha256: before_sha.clone(),
            original_bytes_path: original_path.clone(),
            after_sha256: None,
            made_folders,
        });
    }
    // If the file was edited by someone else since preci last touched it, remember that, so a
    // later `remove` edits surgically instead of restoring bytes that would drop their changes.
    let after = if untouched {
        work.as_deref().map(sha256_hex)
    } else {
        Some(USER_MODIFIED.to_string())
    };
    for entry in manifest
        .entries
        .iter_mut()
        .filter(|e| is_file_entry(e, file))
    {
        entry.after_sha256 = after.clone();
    }
    manifest.save(&ctx.config_dir)
}

/// The MCP registration that several parts share is one thing on disk: when one part writes it
/// anew (preci moved), what the others recorded about it changes with it.
fn share(manifest: &mut Manifest, edit: &Edit) {
    if owned::planned_server(edit).is_none() {
        return;
    }
    for e in &mut manifest.entries {
        if e.edit.preci_id == edit.preci_id && e.edit.file == edit.file {
            e.edit = edit.clone();
        }
    }
}

/// A command line as a person would type it.
fn command_line(command: &str, args: &[String]) -> String {
    std::iter::once(command)
        .chain(args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

/// What has to happen for a planned command to hold.
enum Need {
    Nothing,
    Run,
    /// Undo what is there, then run.
    Replace(Vec<String>),
}

fn command_need(
    manifest: &Manifest,
    part: &str,
    edit: &Edit,
    home: Option<&Home>,
    argv: &[String],
    undo: &[String],
) -> Result<Need> {
    let seen = home.map_or(Registration::Unknown, Home::read);
    let planned = owned::planned_server(edit).unwrap_or_default();
    match seen {
        Registration::Missing => Ok(Need::Run),
        Registration::Runs { command, args } => {
            let recorded = manifest
                .entries
                .iter()
                .filter(|e| e.edit.preci_id == edit.preci_id && e.edit.file == edit.file)
                .filter_map(|e| owned::planned_server(&e.edit))
                .any(|p| same_program(&p, &command));
            if !owned::is_our_server(&command, &args, &planned) {
                // Fall through to the refusal below.
            } else if same_program(&command, &planned) {
                return Ok(Need::Nothing);
            } else if recorded || !program_exists(&command) {
                // Claude Code has no command that changes only the program.
                if let Some(home) = home
                    && let Some(extra) = home.extra()
                {
                    return Err(Error::Other(format!(
                        "Claude Code runs preci from `{command}`, and that MCP server also has settings of yours ({}), so preci left it alone. In {}, set its `command` to `{planned}`, then run `preci add {part}` again.",
                        extra.names,
                        shown(&home.file())
                    )));
                }
                return Ok(Need::Replace(undo.to_vec()));
            }
            Err(Error::McpTaken {
                agent: "Claude Code",
                runs: command_line(&command, &args),
                remove: home.map_or_else(|| undo.join(" "), |h| h.by_hand(undo)),
                part: "claude",
            })
        }
        // Nothing to look at: the record decides.
        Registration::Unknown => {
            if shared_with_other(manifest, part, edit) {
                return Ok(Need::Nothing);
            }
            Ok(match recorded(manifest, part, edit).map(|e| &e.edit) {
                Some(old) if same_edit(old, edit) => Need::Nothing,
                Some(Edit {
                    kind: EditKind::Command { argv: was, undo },
                    ..
                }) if was != argv => {
                    let old = &recorded(manifest, part, edit).expect("just found").edit;
                    if shared_with_other(manifest, part, old) {
                        Need::Run
                    } else {
                        Need::Replace(undo.clone())
                    }
                }
                Some(_) => Need::Nothing,
                None => Need::Run,
            })
        }
    }
}

fn apply_command(
    manifest: &mut Manifest,
    part: &str,
    edit: &Edit,
    ctx: &InstallCtx,
    dry_run: bool,
    diffs: &mut Vec<FileDiff>,
) -> Result<()> {
    let EditKind::Command { argv, undo } = &edit.kind else {
        return Ok(());
    };
    let home = Home::of(edit, &ctx.home);
    let need = command_need(manifest, part, edit, home.as_ref(), argv, undo)?;
    if let Need::Replace(undo) = &need {
        diffs.push(FileDiff::command(&edit.file, undo, true));
        if !dry_run {
            run_command(undo, home.as_ref())?;
        }
    }
    if !matches!(need, Need::Nothing) {
        let ran = if dry_run {
            Ok(())
        } else {
            run_command(argv, home.as_ref())
        };
        match ran {
            Ok(()) => diffs.push(FileDiff::command(&edit.file, argv, false)),
            // It was not there when preci looked. One that is preci's own is as good.
            Err(Error::CommandFailed { detail, .. }) if detail.contains("already exists") => {
                let now = command_need(manifest, part, edit, home.as_ref(), argv, undo)?;
                if !matches!(now, Need::Nothing) {
                    return Err(Error::McpUnseen {
                        remove: home.map_or_else(|| undo.join(" "), |h| h.by_hand(undo)),
                        part: part.to_string(),
                    });
                }
            }
            Err(e) => return Err(e),
        }
    }
    if dry_run {
        return Ok(());
    }
    manifest.entries.retain(|e| {
        !(e.part == part
            && is_command(&e.edit)
            && e.edit.preci_id == edit.preci_id
            && e.edit.file == edit.file)
    });
    share(manifest, edit);
    manifest.entries.push(ManifestEntry {
        part: part.to_string(),
        edit: edit.clone(),
        before_sha256: None,
        original_bytes_path: None,
        after_sha256: None,
        made_folders: None,
    });
    manifest.save(&ctx.config_dir)
}

/// Undo everything the named part installed. Files are restored byte for byte when untouched
/// since preci's edit; otherwise only preci's own entries are taken out.
///
/// If an undo command fails (for example the agent's CLI was uninstalled), preci prints a
/// warning with the command to run by hand, drops the entry and carries on. A part with no
/// entries gives [`Error::NothingInstalled`].
pub fn remove(part: &str, ctx: &InstallCtx) -> Result<Vec<FileDiff>> {
    remove_with(part, ctx, false)
}

/// [`remove`], optionally as a dry run: nothing is written and no command runs, and the returned
/// diffs show what would change.
pub fn remove_with(part: &str, ctx: &InstallCtx, dry_run: bool) -> Result<Vec<FileDiff>> {
    let out = remove_in(
        part,
        ctx,
        &RemoveOpts {
            dry_run,
            ..RemoveOpts::default()
        },
    )?;
    for note in &out.notes {
        eprintln!("{note}");
    }
    Ok(out.diffs)
}

/// [`remove`] for some of a part's entries, and for what is there without a record.
pub fn remove_in(part: &str, ctx: &InstallCtx, opts: &RemoveOpts) -> Result<Changes> {
    let mut manifest = Manifest::load(&ctx.config_dir)?;
    let chosen = |e: &ManifestEntry| e.part == part && opts.only.is_none_or(|only| only(e));
    let recorded_any = manifest.entries.iter().any(chosen);
    let mut out = Changes::default();

    let mut files: Vec<PathBuf> = Vec::new();
    for e in manifest
        .entries
        .iter()
        .filter(|e| chosen(e) && !is_command(&e.edit))
    {
        if !files.contains(&e.edit.file) {
            files.push(e.edit.file.clone());
        }
    }
    for file in &files {
        remove_from_file(&mut manifest, part, file, ctx, opts.dry_run, &mut out)?;
    }

    let commands: Vec<ManifestEntry> = manifest
        .entries
        .iter()
        .filter(|e| chosen(e) && is_command(&e.edit))
        .cloned()
        .collect();
    for entry in commands.iter().rev() {
        // Another part may still need this registration: then only this part's claim goes away.
        if !shared_with_other(&manifest, part, &entry.edit) {
            undo_command(&entry.edit, true, ctx, opts.dry_run, &mut out)?;
        }
        if !opts.dry_run {
            manifest
                .entries
                .retain(|e| !(is_command(&e.edit) && entry_key(e) == entry_key(entry)));
            manifest.save(&ctx.config_dir)?;
        }
    }

    let mut found_more = false;
    for edit in &opts.planned {
        if files.contains(&edit.file) && !is_command(edit)
            || commands
                .iter()
                .any(|c| c.edit.preci_id == edit.preci_id && c.edit.file == edit.file)
            || shared_with_other(&manifest, part, edit)
            || manifest.entries.iter().any(|e| is_twin(e, &edit.file))
        {
            continue;
        }
        if is_command(edit) {
            found_more |= undo_command(edit, false, ctx, opts.dry_run, &mut out)?;
        } else if let Some(bytes) = read_opt(&edit.file)?
            && let Some(rest) = strip(edit, &bytes)?
        {
            found_more = true;
            let (before, dry) = (Some(bytes.as_slice()), opts.dry_run);
            keep_server_extra(edit, before, rest.as_deref(), ctx, dry, &mut out)?;
            out.diffs
                .push(FileDiff::files(&edit.file, Some(&bytes), rest.as_deref()));
            if !opts.dry_run {
                write_user_file(&edit.file, rest.as_deref())?;
                tidy_folders(edit, None);
            }
        }
    }
    if !recorded_any && !found_more {
        for edit in opts.planned.iter().filter(|e| !is_command(e)) {
            let bytes = read_opt(&edit.file)?.unwrap_or_default();
            if let Some(line) = owned::line_of_others(&bytes) {
                return Err(Error::Other(format!(
                    "nothing of {part} here is preci's own. {} has a command that also runs preci, `{line}`, and preci leaves it alone. Take preci out of it in that file, then run `preci status`.",
                    shown(&edit.file)
                )));
            }
        }
        return Err(Error::NothingInstalled {
            part: part.to_string(),
        });
    }
    if !opts.dry_run {
        gc_backups(&manifest, &ctx.config_dir);
    }
    Ok(out)
}

/// Run the undo of a command edit, unless what it would undo is gone or is not preci's. An undo
/// that fails is a note with the command to run by hand. `recorded` says whether preci has a
/// record of it; without one it acts only on a registration it can see. True when it ran (or
/// would run).
fn undo_command(
    edit: &Edit,
    recorded: bool,
    ctx: &InstallCtx,
    dry_run: bool,
    out: &mut Changes,
) -> Result<bool> {
    let EditKind::Command { undo, .. } = &edit.kind else {
        return Ok(false);
    };
    let home = Home::of(edit, &ctx.home);
    match home.as_ref().map_or(Registration::Unknown, Home::read) {
        Registration::Missing => return Ok(false),
        Registration::Unknown if !recorded => return Ok(false),
        Registration::Unknown => {}
        Registration::Runs { command, args } => {
            let planned = owned::planned_server(edit).unwrap_or_default();
            if !owned::is_our_server(&command, &args, &planned) {
                if recorded {
                    out.notes.push(format!(
                        "preci: the MCP server named `preci` in Claude Code runs `{}`, which is not preci's, so it stays.",
                        command_line(&command, &args)
                    ));
                }
                return Ok(false);
            }
        }
    }
    let extra = home.as_ref().and_then(Home::extra);
    if !dry_run && let Err(e) = run_command(undo, home.as_ref()) {
        let detail = match e {
            Error::CommandFailed { detail, .. } => detail,
            other => other.to_string(),
        };
        out.notes.push(format!(
            "preci: warning: could not undo an earlier change ({detail}). \
             It is no longer tracked; to finish removing it, run: {}",
            home.map_or_else(|| undo.join(" "), |h| h.by_hand(undo))
        ));
        return Ok(true);
    }
    if let Some(home) = &home {
        keep_extra(extra, &home.file(), ctx, dry_run, out)?;
    }
    out.diffs.push(FileDiff::command(&edit.file, undo, true));
    Ok(true)
}

/// How many folders above a skill preci may have made for it. `None` for any other file.
fn skill_levels(edit: &Edit) -> Option<usize> {
    match edit.preci_id.as_str() {
        "claude.skill" => Some(2),
        skill::ID => Some(3),
        _ => None,
    }
}

/// Remove the folders that preci made for its skill, when nothing else is in them. Without a list
/// of them, those that nobody else needs.
fn tidy_folders(edit: &Edit, made: Option<&[PathBuf]>) {
    let Some(levels) = skill_levels(edit) else {
        return;
    };
    if edit.file.exists() {
        return;
    }
    // On Windows, removing a link to a folder that isn't empty works.
    let is_link = |dir: &Path| fs::symlink_metadata(dir).is_ok_and(|m| m.is_symlink());
    // `remove_dir` fails, on purpose, for a folder that is not empty.
    if let Some(made) = made {
        // They can be on both sides of a link, so go by the list, the deepest first.
        let mut made: Vec<&PathBuf> = made.iter().filter(|dir| !is_link(dir)).collect();
        made.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
        for dir in made {
            let _ = fs::remove_dir(dir);
        }
        return;
    }
    for dir in edit.file.ancestors().skip(1).take(levels) {
        if is_link(dir) || fs::remove_dir(dir).is_err() {
            break;
        }
    }
}

fn remove_from_file(
    manifest: &mut Manifest,
    part: &str,
    file: &Path,
    ctx: &InstallCtx,
    dry_run: bool,
    out: &mut Changes,
) -> Result<()> {
    let current = read_opt(file)?;
    let mine: Vec<ManifestEntry> = manifest
        .entries
        .iter()
        .filter(|e| e.part == part && is_file_entry(e, file))
        .cloned()
        .collect();
    let others_on_file = manifest
        .entries
        .iter()
        .any(|e| e.part != part && is_file_entry(e, file));
    let first = &mine[0];
    let twin = manifest.entries.iter_mut().find(|e| is_twin(e, file));
    if let Some(twin) = twin.filter(|_| skill_levels(&first.edit).is_some()) {
        // The other part now has to remove the folders that this one made.
        let made = twin.made_folders.take().zip(first.made_folders.clone());
        twin.made_folders = made.map(|(theirs, ours)| [theirs, ours].concat());
        out.notes.push(format!(
            "preci: {} is also the skill of `{}`, through a link, so it stays.",
            shown(file),
            twin.part
        ));
        manifest
            .entries
            .retain(|e| !(e.part == part && is_file_entry(e, file)));
        return match dry_run {
            true => Ok(()),
            false => manifest.save(&ctx.config_dir),
        };
    }
    let original = Original::load(first.original_bytes_path.as_deref());
    // A server that another part still needs keeps what the user set on it.
    let set_by_user = manifest.entries.iter().any(|e| {
        let bytes = current.as_deref().unwrap_or_default();
        e.part != part && is_file_entry(e, file) && owned::server_extra(&e.edit, bytes).is_some()
    });
    let untouched = !set_by_user && current.as_deref().map(sha256_hex) == first.after_sha256;

    // The file is exactly what preci left: rebuild it from the original bytes, replaying
    // the edits of any other part, so nothing preci did not write is lost or reformatted.
    let mut file_untouched = false;
    let mut work = if untouched && !matches!(original, Original::Missing) {
        file_untouched = true;
        let mut work = original.into_bytes();
        for other in manifest
            .entries
            .iter()
            .filter(|e| e.part != part && is_file_entry(e, file))
        {
            work = apply_file_edit(&other.edit, work)?;
        }
        work
    } else {
        let mut work = current.clone();
        for entry in mine.iter().rev() {
            // An edit another part still needs stays.
            if !shared_with_other(manifest, part, &entry.edit)
                && HookId::of(&entry.edit).is_none()
                && FlatHook::of(&entry.edit).is_none()
            {
                work = undo_file_edit(&entry.edit, work, &original)?;
            }
        }
        work
    };
    // Copies of preci's entries that the record does not know, or that the user edited.
    for entry in &mine {
        if matches!(entry.edit.kind, EditKind::WriteFile { .. })
            || shared_with_other(manifest, part, &entry.edit)
        {
            continue;
        }
        if let Some(bytes) = work.as_deref()
            && let Some(rest) = strip(&entry.edit, bytes)?
        {
            work = rest;
        }
    }
    // A file preci created that is empty again is deleted too.
    if first.before_sha256.is_none()
        && !others_on_file
        && work
            .as_deref()
            .is_some_and(|b| nothing_left(&first.edit, b))
    {
        work = None;
    }
    for entry in &mine {
        let (before, after) = (current.as_deref(), work.as_deref());
        keep_server_extra(&entry.edit, before, after, ctx, dry_run, out)?;
    }
    if let (EditKind::WriteFile { .. }, Some(bytes)) = (&first.edit.kind, &work) {
        // The hook can have had the user's lines before preci had a record of it.
        let still_runs = first.edit.preci_id == "git-hook.pre-push"
            && githook::program_called(&String::from_utf8_lossy(bytes)).is_some();
        if still_runs || (!file_untouched && work == current) {
            let effect = if still_runs {
                " It still runs preci."
            } else {
                ""
            };
            // The backup store is cleaned up once the record is gone.
            let before = match Original::load(first.original_bytes_path.as_deref()) {
                Original::Bytes(b) if b != *bytes => {
                    let name = file.file_name().unwrap_or_default().to_string_lossy();
                    let copy = keep_copy(&name, &b, ctx, dry_run)?;
                    format!(" What was there before preci is in {}.", shown(&copy))
                }
                _ => String::new(),
            };
            out.notes.push(format!(
                "preci: you changed {}, so preci left it in place.{effect} Delete it, or preci's lines in it, if you do not want it.{before}",
                shown(file)
            ));
        }
    }

    if work != current {
        out.diffs
            .push(FileDiff::files(file, current.as_deref(), work.as_deref()));
        if !dry_run {
            write_user_file(file, work.as_deref())?;
            tidy_folders(&first.edit, first.made_folders.as_deref());
        }
    }
    manifest
        .entries
        .retain(|e| !(e.part == part && is_file_entry(e, file)));
    let after = if file_untouched {
        work.as_deref().map(sha256_hex)
    } else {
        Some(USER_MODIFIED.to_string())
    };
    for entry in manifest
        .entries
        .iter_mut()
        .filter(|e| is_file_entry(e, file))
    {
        entry.after_sha256 = after.clone();
    }
    if !dry_run {
        manifest.save(&ctx.config_dir)?;
    }
    Ok(())
}

/// Drop the records `gone` accepts without undoing anything, because there is nothing left to
/// undo (the repo was deleted). Returns how many were dropped.
pub fn forget(ctx: &InstallCtx, gone: &dyn Fn(&ManifestEntry) -> bool) -> Result<usize> {
    let mut manifest = Manifest::load(&ctx.config_dir)?;
    let before = manifest.entries.len();
    manifest.entries.retain(|e| !gone(e));
    let dropped = before - manifest.entries.len();
    if dropped > 0 {
        manifest.save(&ctx.config_dir)?;
        gc_backups(&manifest, &ctx.config_dir);
    }
    Ok(dropped)
}
