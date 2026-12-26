//! Files in `<config dir>/preci/`: state that belongs to a person, not to a repo.

use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};

use preci_core::lock::LockFile;
use preci_core::retry::again;
use serde::de::DeserializeOwned;

/// `<config dir>/preci`. `None` when this account has no config folder.
pub fn state_dir() -> Option<PathBuf> {
    preci_agents::config_dir().map(|dir| dir.join("preci"))
}

/// What [`read_json`] found.
#[derive(Debug)]
pub enum Saved<T> {
    Missing,
    /// There is a file, but it can't be read as `T`.
    Damaged,
    Found(T),
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Saved<T> {
    match again(|| match std::fs::read(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        read => read.map(Some),
    }) {
        Ok(None) => Saved::Missing,
        Ok(Some(bytes)) => serde_json::from_slice(&bytes).map_or(Saved::Damaged, Saved::Found),
        Err(_) => Saved::Damaged,
    }
}

/// Wait until no other preci is changing `path`. Hold the result while reading it, changing it
/// and writing it back, or one of two processes loses what it wrote.
pub fn lock(path: &Path) -> io::Result<LockFile> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    let file = LockFile::new(file);
    file.lock()?;
    Ok(file)
}
