//! preci's own user settings: `<config_dir>/preci/settings.toml`.
//!
//! The file holds the on/off switches that `preci add` and `preci remove` flip for the parts that
//! have no agent config to edit:
//!
//! ```toml
//! [signoff]
//! enabled = true     # written by `preci add signoff`
//! [ci]
//! enabled = true     # written by `preci add ci` (`stats` and `fix` the same way)
//! [guard]
//! enabled = false    # written by `preci remove guard`
//! [flaky]
//! enabled = false    # written by `preci remove flaky`
//! ```
//!
//! The test guard and the flaky-test history are on by default, so only their "off" state is ever
//! written. Every write goes through the install manifest, so removing the part undoes exactly
//! that edit.

use std::path::{Path, PathBuf};

use ::toml_edit::{DocumentMut, Item, value};

use crate::{Edit, EditKind, InstallCtx, Part, Result};

/// The switches the run pipeline and the hooks read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// Evaluate the test-integrity guard. Default on.
    pub guard: bool,
    /// Keep the flaky-test history and label flaky tests. Default on.
    pub flaky: bool,
    /// Post the commit status after a green push. Default off.
    pub signoff: bool,
    /// `preci ci` and its MCP tool. Default off.
    pub ci: bool,
    /// Count what `preci stats` shows. Default off.
    pub stats: bool,
    /// `preci fix`, and the hint at it in digests. Default off.
    pub fix: bool,
    /// How many of the cores the checks may use. `None`: all.
    pub cores: Option<Cores>,
}

/// A limit on the cores, chosen for this computer with `preci cores`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cores {
    Half,
    Most(usize),
}

impl Cores {
    /// How many that is on a computer with `cores`.
    pub fn of(self, cores: usize) -> usize {
        match self {
            Cores::Half => cores / 2,
            Cores::Most(n) => n,
        }
        .max(1)
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            guard: true,
            flaky: true,
            signoff: false,
            ci: false,
            stats: false,
            fix: false,
            cores: None,
        }
    }
}

/// `<config_dir>/preci/settings.toml`.
pub fn settings_path(config_dir: &Path) -> PathBuf {
    config_dir.join("preci").join("settings.toml")
}

/// Read the settings under `config_dir`. A missing file means the defaults. A file preci
/// cannot read or parse also gives the defaults (a broken settings file must never stop a push),
/// but [`load_checked`] says so; use that where the person can be told.
pub fn load(config_dir: &Path) -> Settings {
    load_checked(config_dir).0
}

/// [`load`], plus a plain-English problem (what, why, what next) when the file exists but could
/// not be used. `preci status` and `preci doctor` show it.
pub fn load_checked(config_dir: &Path) -> (Settings, Option<String>) {
    let defaults = Settings::default();
    let path = settings_path(config_dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (defaults, None),
        Err(e) => return (defaults, Some(problem(&path, &e.to_string()))),
    };
    let doc = match text.parse::<DocumentMut>() {
        Ok(d) => d,
        Err(e) => return (defaults, Some(problem(&path, &e.to_string()))),
    };
    let flag = |section: &str, default: bool| {
        doc.get(section)
            .and_then(Item::as_table_like)
            .and_then(|t| t.get("enabled"))
            .and_then(Item::as_bool)
            .unwrap_or(default)
    };
    let settings = Settings {
        guard: flag("guard", defaults.guard),
        flaky: flag("flaky", defaults.flaky),
        signoff: flag("signoff", defaults.signoff),
        ci: flag("ci", false),
        stats: flag("stats", false),
        fix: flag("fix", false),
        cores: cores_of(&doc).unwrap_or(None),
    };
    let problem = cores_of(&doc).err().map(|()| {
        format!(
            "preci does not know the number of cores in {}, so checks may use every core. To set it, run `preci cores half`.",
            path.display()
        )
    });
    (settings, problem)
}

const CORES: &str = "cores.most";

/// `Err`: there is a value, and it means nothing.
fn cores_of(doc: &DocumentMut) -> Result<Option<Cores>, ()> {
    let Some(cores) = doc.get("cores") else {
        return Ok(None);
    };
    let table = cores.as_table_like().ok_or(())?;
    let Some(most) = table.get("most") else {
        return Ok(None);
    };
    if most.as_str() == Some("half") {
        return Ok(Some(Cores::Half));
    }
    let n = most.as_integer().and_then(|n| usize::try_from(n).ok());
    n.filter(|n| *n > 0).map(Cores::Most).map(Some).ok_or(())
}

/// Set or take back the limit on cores. `None`: all of them.
pub fn set_cores(config_dir: &Path, cores: Option<Cores>) -> Result<()> {
    let path = settings_path(config_dir);
    let before = crate::read_opt(&path)?;
    let after = match cores {
        Some(cores) => {
            let written = match cores {
                Cores::Half => value("half"),
                Cores::Most(n) => value(i64::try_from(n).unwrap_or(i64::MAX)),
            };
            Some(crate::toml_edit::insert(
                &path,
                before.as_deref(),
                CORES,
                &written,
            )?)
        }
        None => match before.as_deref() {
            Some(bytes) => crate::toml_edit::remove(&path, bytes, CORES)?,
            None => None,
        },
    };
    match after {
        Some(after) => crate::write_user_file(&path, Some(&after)),
        None => Ok(()),
    }
}

fn problem(path: &Path, detail: &str) -> String {
    format!(
        "preci cannot use its settings file {} ({}), so it is using the defaults (guard on, flaky tracking on, signoff off). Fix or delete that file, then run `preci doctor`.",
        path.display(),
        detail.lines().next().unwrap_or("unreadable").trim()
    )
}

/// [`load`] from the config directory preci installs into (see [`crate::config_dir`]). A broken
/// settings file is reported once on stderr.
pub fn load_default() -> Settings {
    let (settings, problem) = load_default_checked();
    if let Some(p) = problem {
        eprintln!("preci: {p}");
    }
    settings
}

/// [`load_checked`] from the config directory preci installs into.
pub fn load_default_checked() -> (Settings, Option<String>) {
    crate::config_dir().map_or_else(|| (Settings::default(), None), |d| load_checked(&d))
}

/// Set `<section>.enabled` in the settings file directly, for a switch that preci has no record
/// of (someone edited the file by hand). Comments and other keys stay. With `dry_run` nothing is
/// written.
pub fn set_switch(
    config_dir: &Path,
    section: &str,
    enabled: bool,
    dry_run: bool,
) -> Result<crate::FileDiff> {
    let path = settings_path(config_dir);
    let before = crate::read_opt(&path)?;
    let key = format!("{section}.enabled");
    let after = crate::toml_edit::insert(&path, before.as_deref(), &key, &value(enabled))?;
    if !dry_run {
        crate::write_user_file(&path, Some(&after))?;
    }
    Ok(crate::FileDiff::files(
        &path,
        before.as_deref(),
        Some(&after),
    ))
}

/// One `<section>.enabled = <enabled>` edit of the settings file.
pub(crate) fn flag_edit(ctx: &InstallCtx, section: &str, enabled: bool) -> Edit {
    Edit {
        file: settings_path(&ctx.config_dir),
        kind: EditKind::TomlInsert {
            table: format!("{section}.enabled"),
            value: value(enabled),
        },
        preci_id: format!("settings.{section}"),
    }
}

/// Turns the test guard or the flaky history **off**. They are on by default, so the manifest
/// part for them is the "off" switch: `preci remove guard` applies it and `preci add guard`
/// removes it again (restoring the settings file byte for byte).
#[derive(Debug, Clone, Copy)]
pub struct FlagOffPart {
    name: &'static str,
    section: &'static str,
    describe: &'static str,
}

impl FlagOffPart {
    /// The manifest part that holds "the guard is off".
    pub fn guard() -> FlagOffPart {
        FlagOffPart {
            name: "guard-off",
            section: "guard",
            describe: "Turns the test guard off.",
        }
    }

    /// The manifest part that holds "the flaky history is off".
    pub fn flaky() -> FlagOffPart {
        FlagOffPart {
            name: "flaky-off",
            section: "flaky",
            describe: "Turns the flaky-test history off.",
        }
    }

    /// The name this part has in the install manifest.
    pub fn name_str(&self) -> &'static str {
        self.name
    }
}

impl Part for FlagOffPart {
    fn name(&self) -> &'static str {
        self.name
    }

    fn describe(&self) -> &'static str {
        self.describe
    }

    fn detect(&self) -> bool {
        true
    }

    fn plan(&self, ctx: &InstallCtx) -> Result<Vec<Edit>> {
        Ok(vec![flag_edit(ctx, self.section, false)])
    }
}

/// A part that is only a switch in preci's settings and is off until added: `ci` and `stats`.
#[derive(Debug, Clone, Copy)]
pub struct FlagOnPart(pub &'static str);

impl Part for FlagOnPart {
    fn name(&self) -> &'static str {
        self.0
    }

    fn describe(&self) -> &'static str {
        "Turns a part of preci on."
    }

    fn detect(&self) -> bool {
        true
    }

    fn plan(&self, ctx: &InstallCtx) -> Result<Vec<Edit>> {
        Ok(vec![flag_edit(ctx, self.0, true)])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_on_cores_is_written_read_and_taken_back() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()).cores, None);
        for cores in [Cores::Half, Cores::Most(3)] {
            set_cores(dir.path(), Some(cores)).unwrap();
            assert_eq!(load(dir.path()).cores, Some(cores));
        }
        assert_eq!(Cores::Half.of(22), 11);
        assert_eq!(Cores::Half.of(1), 1);
        assert_eq!(Cores::Most(3).of(22), 3);
        set_cores(dir.path(), None).unwrap();
        assert_eq!(load(dir.path()).cores, None);
    }
}
