//! How preci writes the files of the user: whole or not at all, and still the same file after it.

use std::fs;
use std::io::Read;

use preci_agents::settings::{set_switch, settings_path};

const OLD: &str = "# mine\n[guard]\nenabled = true\n";

/// Whoever has the old file open still reads all of it, so the new one never was half written.
#[test]
fn a_settings_file_is_replaced_in_one_step() {
    let dir = tempfile::tempdir().unwrap();
    let file = settings_path(dir.path());
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, OLD).unwrap();
    let mut before = fs::File::open(&file).unwrap();
    let diff = set_switch(dir.path(), "guard", false, false).unwrap();
    assert_eq!(diff.path, file);
    let mut text = String::new();
    before.read_to_string(&mut text).unwrap();
    assert_eq!(text, OLD);
    let now = fs::read_to_string(&file).unwrap();
    assert_eq!(now, OLD.replace("true", "false"));
    assert_eq!(fs::read_dir(file.parent().unwrap()).unwrap().count(), 1);
}

/// Dotfiles are often links to a repo of their own, and some hold secrets.
#[cfg(unix)]
#[test]
fn links_and_modes_stay() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    let dir = tempfile::tempdir().unwrap();
    let (real, second) = (dir.path().join("dotfiles"), dir.path().join("second"));
    fs::write(&real, OLD).unwrap();
    fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
    let file = settings_path(dir.path());
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    symlink("../dotfiles", &file).unwrap();
    set_switch(dir.path(), "guard", false, false).unwrap();
    assert_eq!(fs::read_link(&file).unwrap().to_str(), Some("../dotfiles"));
    let now = fs::read_to_string(&real).unwrap();
    assert_eq!(now, OLD.replace("true", "false"));
    assert_eq!(fs::metadata(&real).unwrap().mode() & 0o777, 0o600);

    // Two names of one file stay that.
    fs::hard_link(&real, &second).unwrap();
    set_switch(dir.path(), "guard", true, false).unwrap();
    assert_eq!(fs::read_to_string(&second).unwrap(), OLD);
}
