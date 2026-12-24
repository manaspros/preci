//! The install manifest: what preci changed, so it can be undone exactly.
//!
//! The manifest lives at `<config_dir>/preci/installed.json`. Original bytes of every file preci
//! edits are stored under `<config_dir>/preci/backups/<sha256>`.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{Error, Result};

/// One change preci makes. `preci_id` (for example `claude.pretooluse`) names it so a later
/// apply replaces it instead of adding a second copy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Edit {
    pub file: PathBuf,
    pub kind: EditKind,
    pub preci_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum EditKind {
    /// Insert `value` at the RFC 6901 JSON `pointer`. A final `-` token appends to an array.
    JsonInsert {
        pointer: String,
        value: serde_json::Value,
    },
    /// Set the dotted key path `table` (for example `mcp_servers.preci`) to `value`.
    TomlInsert {
        table: String,
        #[serde(with = "item_serde")]
        value: toml_edit::Item,
    },
    /// Replace the whole file with `contents`.
    WriteFile { contents: String },
    /// Run `argv` on apply and `undo` on remove. `Edit::file` is informational only.
    Command {
        argv: Vec<String>,
        undo: Vec<String>,
    },
}

/// A recorded edit plus what is needed to reverse it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestEntry {
    /// Name of the [`crate::Part`] that planned the edit.
    pub part: String,
    pub edit: Edit,
    /// SHA-256 of the file before preci first touched it; `None` when the file did not exist.
    pub before_sha256: Option<String>,
    /// Where the original bytes are stored; `None` when the file did not exist.
    pub original_bytes_path: Option<PathBuf>,
    /// SHA-256 of the file right after preci's last edit; `None` when the file was absent.
    /// When the file still has this hash on remove, the original bytes are restored verbatim.
    #[serde(default)]
    pub after_sha256: Option<String>,
    /// The folders preci made for the file. `None` in a record of an older preci, and for files
    /// whose folders stay in any case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub made_folders: Option<Vec<PathBuf>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Manifest {
    pub entries: Vec<ManifestEntry>,
}

impl Manifest {
    pub fn path(config_dir: &Path) -> PathBuf {
        config_dir.join("preci").join("installed.json")
    }

    pub fn backups_dir(config_dir: &Path) -> PathBuf {
        config_dir.join("preci").join("backups")
    }

    /// Read the manifest; a missing file is an empty manifest.
    pub fn load(config_dir: &Path) -> Result<Manifest> {
        let path = Self::path(config_dir);
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| Error::Manifest {
                path,
                detail: e.to_string(),
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Manifest::default()),
            Err(source) => Err(Error::Io { path, source }),
        }
    }

    pub fn save(&self, config_dir: &Path) -> Result<()> {
        let path = Self::path(config_dir);
        let mut text = serde_json::to_string_pretty(self).map_err(|e| Error::Manifest {
            path: path.clone(),
            detail: e.to_string(),
        })?;
        text.push('\n');
        crate::write_atomic(&path, text.as_bytes())
    }
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// TOML items are stored in the manifest as text, under a throwaway key.
mod item_serde {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(item: &toml_edit::Item, s: S) -> Result<S::Ok, S::Error> {
        let mut doc = toml_edit::DocumentMut::new();
        doc.as_table_mut().insert("v", item.clone());
        s.serialize_str(&doc.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<toml_edit::Item, D::Error> {
        let text = String::deserialize(d)?;
        let mut doc: toml_edit::DocumentMut = text.parse().map_err(serde::de::Error::custom)?;
        doc.as_table_mut()
            .remove("v")
            .ok_or_else(|| serde::de::Error::custom("missing value"))
    }
}
