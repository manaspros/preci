//! The policies of Windows, as far as Claude Code takes them over in WSL.
//!
//! It does so only when an administrator of Windows sets `wslInheritsWindowsSettings`, in the registry
//! of the computer or in a file below `C:\\Program Files\\ClaudeCode`. The registry of the user counts
//! only when that one sets it as well. Source: <https://code.claude.com/docs/en/managed-settings>.
//! Never tried in a real WSL.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::rules::files_of_an_organization;

const SWITCH: &str = "wslInheritsWindowsSettings";

/// One place: its name, and its text when there is one. `Err` when nobody can say.
type Place = (String, Result<Option<String>, ()>);

/// The settings that count, each with the name of its place. Empty outside of WSL.
pub(super) fn policies() -> Result<Vec<(String, Value)>, String> {
    let Some(drive) = windows_drive() else {
        return Ok(Vec::new());
    };
    let folder = drive.join("Program Files/ClaudeCode");
    let files = match files_of_an_organization(&folder) {
        Some(files) => files
            .into_iter()
            .map(|file| (file.display().to_string(), read(&file)))
            .collect(),
        None => vec![(folder.display().to_string(), Err(()))],
    };
    let registry = |root: &str| {
        let key = format!(r"{root}\SOFTWARE\Policies\ClaudeCode");
        let mut cmd = preci_core::proc::command(drive.join("Windows/System32/reg.exe"));
        cmd.args(["query", &key, "/v", "Settings"]);
        let said = preci_core::proc::answer_of(&mut cmd);
        (key, value_of(said))
    };
    decide(files, registry("HKLM"), || registry("HKCU"))
}

fn read(file: &Path) -> Result<Option<String>, ()> {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    match std::fs::read_to_string(file) {
        Ok(text) => Ok(Some(text.trim_start_matches('\u{feff}').to_string())),
        Err(e) if [NotFound, NotADirectory].contains(&e.kind()) => Ok(None),
        Err(_) => Err(()),
    }
}

/// What `reg.exe query` says. It ends with 1 when there is no such value.
fn value_of(said: Option<(Option<i32>, String)>) -> Result<Option<String>, ()> {
    match said {
        Some((Some(0), text)) => {
            let kinds = ["REG_EXPAND_SZ", "REG_SZ"];
            let value = kinds.iter().find_map(|kind| text.split_once(kind));
            Ok(Some(value.ok_or(())?.1.trim().to_string()))
        }
        Some((Some(1), _)) => Ok(None),
        _ => Err(()),
    }
}

/// Which of these places count. Without a positive sign for the switch none does. With one, a place
/// that can't be read is an error.
fn decide(
    files: Vec<Place>,
    computer: Place,
    user: impl FnOnce() -> Place,
) -> Result<Vec<(String, Value)>, String> {
    let is_on = |place: &Place| match &place.1 {
        Ok(Some(text)) => match serde_json::from_str::<Value>(text) {
            Ok(settings) => settings.get(SWITCH) == Some(&Value::Bool(true)),
            // Broken, and it was meant to count.
            Err(_) => text.contains(SWITCH),
        },
        _ => false,
    };
    let mut places = files;
    places.push(computer);
    if !places.iter().any(is_on) {
        return Ok(Vec::new());
    }
    let user = user();
    if is_on(&user) || user.1.is_err() {
        places.push(user);
    }
    let mut found = Vec::new();
    for (name, text) in places {
        let broken =
            || format!("the policies of Windows count in this WSL, and {name} can't be read");
        if let Some(text) = text.map_err(|()| broken())? {
            found.push((
                name.clone(),
                serde_json::from_str(&text).map_err(|_| broken())?,
            ));
        }
    }
    Ok(found)
}

/// Where WSL has the drive C of Windows. `None` outside of WSL.
fn windows_drive() -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    if let Some(drive) = std::env::var_os("PRECI_TEST_WSL") {
        return (drive != "0").then(|| drive.into());
    }
    let is_wsl = cfg!(target_os = "linux")
        && std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .is_ok_and(|kernel| kernel.to_lowercase().contains("microsoft"));
    is_wsl.then(|| "/mnt/c".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ON: &str =
        r#"{"wslInheritsWindowsSettings": true, "permissions": {"deny": ["Bash(a)"]}}"#;
    const OFF: &str = r#"{"permissions": {"deny": ["Bash(b)"]}}"#;

    fn place(name: &str, text: Result<Option<&str>, ()>) -> Place {
        (name.into(), text.map(|t| t.map(String::from)))
    }

    /// The names of the places that count, for a file, the computer's registry and the user's.
    fn names(
        file: Result<Option<&str>, ()>,
        computer: Result<Option<&str>, ()>,
        user: Result<Option<&str>, ()>,
    ) -> Result<Vec<String>, String> {
        let found = decide(vec![place("file", file)], place("HKLM", computer), || {
            place("HKCU", user)
        });
        found.map(|all| all.into_iter().map(|(name, _)| name).collect())
    }

    #[test]
    fn windows_counts_only_when_an_administrator_says_so() {
        let none = Vec::<String>::new();
        assert_eq!(names(Ok(None), Ok(None), Ok(Some(ON))), Ok(none.clone()));
        assert_eq!(
            names(Ok(Some(OFF)), Ok(Some(OFF)), Ok(Some(ON))),
            Ok(none.clone())
        );
        let off = r#"{"wslInheritsWindowsSettings": false}"#;
        assert_eq!(
            names(Ok(Some(off)), Ok(None), Ok(Some(ON))),
            Ok(none.clone())
        );
        // Nobody can say, or something is broken: no sign that it counts.
        assert_eq!(names(Err(()), Err(()), Err(())), Ok(none.clone()));
        assert_eq!(names(Ok(Some("{ x")), Ok(None), Ok(None)), Ok(none));
        assert_eq!(
            names(Ok(Some(ON)), Ok(None), Ok(None)),
            Ok(vec!["file".into()])
        );
        assert_eq!(
            names(Ok(Some(OFF)), Ok(Some(ON)), Ok(Some(OFF))),
            Ok(vec!["file".into(), "HKLM".into()])
        );
        assert_eq!(
            names(Ok(None), Ok(Some(ON)), Ok(Some(ON))),
            Ok(vec!["HKLM".into(), "HKCU".into()])
        );
    }

    #[test]
    fn a_place_that_counts_and_cannot_be_read_is_an_error() {
        let broken = r#"{"wslInheritsWindowsSettings": true, "#;
        for (file, computer, user) in [
            (Ok(Some(broken)), Ok(None), Ok(None)),
            (Ok(Some(ON)), Err(()), Ok(None)),
            (Err(()), Ok(Some(ON)), Ok(None)),
            (Ok(Some(ON)), Ok(None), Err(())),
            (Ok(Some(ON)), Ok(Some("{ x")), Ok(None)),
        ] {
            assert!(
                names(file, computer, user).is_err(),
                "{file:?} {computer:?} {user:?}"
            );
        }
    }

    #[test]
    fn reads_what_reg_says() {
        let text = "\r\nHKEY_LOCAL_MACHINE\\SOFTWARE\\Policies\\ClaudeCode\r\n    Settings    REG_SZ    {\"a\": 1}\r\n\r\n";
        assert_eq!(
            value_of(Some((Some(0), text.into()))),
            Ok(Some(r#"{"a": 1}"#.into()))
        );
        assert_eq!(value_of(Some((Some(1), String::new()))), Ok(None));
        assert_eq!(value_of(Some((Some(0), "?".into()))), Err(()));
        assert_eq!(value_of(None), Err(()));
    }
}
