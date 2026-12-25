//! Where an organization keeps settings for Claude Code on this computer: in files, in the registry
//! of Windows and in a configuration profile of macOS. By default Claude Code takes only the highest
//! of them; preci takes all, so it stops too much rather than too little. The registry of the user
//! counts only without the others, because the user can write there.
//! Source: <https://code.claude.com/docs/en/managed-settings>.

use std::path::{Path, PathBuf};

/// Its name, and its text when there is one. `Err` when nobody can say.
pub(super) type Place = (String, Result<Option<String>, ()>);

pub(super) fn places() -> Vec<Place> {
    #[allow(unused_mut)]
    let mut places = files_in(&managed_folder());
    #[cfg(windows)]
    {
        places.push(registry("HKLM"));
        if !places.iter().any(has_policy) {
            places.push(registry("HKCU"));
        }
    }
    #[cfg(target_os = "macos")]
    places.extend(profiles());
    places
}

/// The files with settings in `folder`.
pub(super) fn files_in(folder: &Path) -> Vec<Place> {
    let mut places = vec![file(&folder.join("managed-settings.json"))];
    let more = folder.join("managed-settings.d");
    let broken = || (more.display().to_string(), Err(()));
    match std::fs::read_dir(&more) {
        Ok(entries) => places.extend(entries.filter_map(|entry| match entry {
            Ok(entry) => {
                let path = entry.path();
                let is_json = path.extension().is_some_and(|e| e == "json");
                is_json.then(|| file(&path))
            }
            Err(_) => Some(broken()),
        })),
        Err(e) if is_absent(&e) => {}
        Err(_) => places.push(broken()),
    }
    places
}

/// An empty file is one without settings.
pub(super) fn file(file: &Path) -> Place {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => Ok(Some(text.trim_start_matches('\u{feff}').to_string())),
        Err(e) if is_absent(&e) => Ok(None),
        Err(_) => Err(()),
    };
    let text = text.map(|text| text.filter(|text| !text.trim().is_empty()));
    (file.display().to_string(), text)
}

fn is_absent(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    [NotFound, NotADirectory].contains(&e.kind())
}

/// What stands for all these places in a test.
fn folder_of_the_test() -> Option<PathBuf> {
    let folder = std::env::var_os("PRECI_TEST_MANAGED_DIR").map(PathBuf::from);
    folder.filter(|_| cfg!(debug_assertions))
}

fn managed_folder() -> PathBuf {
    if let Some(folder) = folder_of_the_test() {
        return folder;
    }
    if cfg!(windows) {
        let programs = std::env::var_os("ProgramFiles");
        let programs = programs.unwrap_or_else(|| r"C:\Program Files".into());
        PathBuf::from(programs).join("ClaudeCode")
    } else if cfg!(target_os = "macos") {
        "/Library/Application Support/ClaudeCode".into()
    } else {
        "/etc/claude-code".into()
    }
}

#[cfg(windows)]
fn registry(root: &str) -> Place {
    const KEY: &str = r"SOFTWARE\Policies\ClaudeCode";
    let text = match folder_of_the_test() {
        Some(folder) => match std::fs::read_to_string(folder.join(format!("{root}.json"))) {
            Err(e) if is_absent(&e) => Ok(None),
            text => text.map(Some),
        },
        None => preci_core::proc::windows::registry_text(root == "HKCU", KEY, "Settings"),
    };
    (format!(r"{root}\{KEY}"), text.map_err(|_| ()))
}

/// Whether it sets anything but how such places are put together.
#[cfg(windows)]
fn has_policy(place: &Place) -> bool {
    let Ok(Some(text)) = &place.1 else {
        return false;
    };
    let settings: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
    let about_places = ["managedSourcesBehavior", "wslInheritsWindowsSettings"];
    settings.as_object().is_some_and(|settings| {
        let mut all = settings.iter();
        all.any(|(name, value)| !value.is_null() && !about_places.contains(&name.as_str()))
    })
}

/// macOS writes a profile for the computer, and one for the user, as a property list each.
#[cfg(target_os = "macos")]
fn profiles() -> Vec<Place> {
    const NAME: &str = "com.anthropic.claudecode.plist";
    let folder = folder_of_the_test();
    let folder = folder.unwrap_or_else(|| "/Library/Managed Preferences".into());
    let of_user = match preci_agents::system_user_name() {
        Some(user) => profile(&folder.join(user).join(NAME)),
        None => (format!("{}/<user>/{NAME}", folder.display()), Err(())),
    };
    vec![profile(&folder.join(NAME)), of_user]
}

#[cfg(target_os = "macos")]
fn profile(file: &Path) -> Place {
    let text = match file.try_exists() {
        Ok(false) => Ok(None),
        Ok(true) => {
            let mut cmd = preci_core::proc::system("plutil");
            cmd.args(["-convert", "json", "-o", "-", "--"]).arg(file);
            match preci_core::proc::answer_of(&mut cmd) {
                Some((Some(0), text)) => Ok(Some(text)),
                _ => Err(()),
            }
        }
        Err(_) => Err(()),
    };
    (file.display().to_string(), text)
}
