//! ed25519 keys and their text forms.
//!
//! A public key is written `ed25519:<standard base64>`. A secret key is written
//! `ed25519-secret:<standard base64>`, so that neither can be pasted where the other belongs.

use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};

const PUBLIC_PREFIX: &str = "ed25519:";
const SECRET_PREFIX: &str = "ed25519-secret:";

/// Why a key cannot be used. The messages never contain key material.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KeyError {
    #[error("this is not a public key: expected `ed25519:` followed by 32 bytes in base64")]
    NotPublic,
    #[error("this is not a secret key: expected `ed25519-secret:` followed by 32 bytes in base64")]
    NotSecret,
    #[error("this public key is weak: anyone could make signatures that match it")]
    Weak,
    #[error("the key file {} could not be used: {reason}", path.display())]
    Io {
        path: PathBuf,
        kind: io::ErrorKind,
        reason: String,
    },
    #[error("the key file {} is damaged: {source}", path.display())]
    File {
        path: PathBuf,
        source: Box<KeyError>,
    },
}

type Result<T> = std::result::Result<T, KeyError>;

/// Signs. Wiped from memory when dropped.
pub struct SecretKey(SigningKey);

impl SecretKey {
    /// A new random key.
    ///
    /// # Panics
    /// When the operating system has no random numbers to give: no key made then would be safe.
    pub fn generate() -> Self {
        let mut seed = [0; 32];
        getrandom::fill(&mut seed).expect("the operating system gave no random numbers");
        SecretKey(SigningKey::from_bytes(&seed))
    }

    /// Read the text form, with or without spaces and newlines around it.
    pub fn parse(text: &str) -> Result<Self> {
        decode(text.trim(), SECRET_PREFIX)
            .map(|seed| SecretKey(SigningKey::from_bytes(&seed)))
            .ok_or(KeyError::NotSecret)
    }

    /// The text form. Whoever reads it can sign as this key: never print or log it.
    pub fn expose_text(&self) -> String {
        format!("{SECRET_PREFIX}{}", STANDARD.encode(self.0.as_bytes()))
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(io_error(path))?;
        Self::parse(&text).map_err(|e| KeyError::File {
            path: path.to_path_buf(),
            source: Box::new(e),
        })
    }

    /// Write the key to `path`, creating its folder and replacing what is there.
    ///
    /// On Unix only the owner can read the file, from the moment it exists. On Windows it gets
    /// the permissions of its folder, which in a user profile keep other users out.
    pub fn save(&self, path: &Path) -> Result<()> {
        self.write(path).map_err(io_error(path))
    }

    fn write(&self, path: &Path) -> io::Result<()> {
        let dir = path
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the path has no folder"))?;
        std::fs::create_dir_all(dir)?;
        // tempfile creates files with mode 0600, and renaming keeps the mode.
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        writeln!(tmp, "{}", self.expose_text())?;
        tmp.as_file().sync_all()?;
        tmp.persist(path)?;
        Ok(())
    }

    pub fn public(&self) -> PublicKey {
        PublicKey(self.0.verifying_key())
    }

    pub(crate) fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.0.sign(message).to_bytes()
    }
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecretKey(for {})", self.public().fingerprint())
    }
}

/// Checks signatures. `Display` gives the text form that [`PublicKey::parse`] reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicKey(VerifyingKey);

impl PublicKey {
    pub fn parse(text: &str) -> Result<Self> {
        let key = decode(text, PUBLIC_PREFIX)
            .and_then(|bytes| VerifyingKey::from_bytes(&bytes).ok())
            .ok_or(KeyError::NotPublic)?;
        if key.is_weak() {
            return Err(KeyError::Weak);
        }
        Ok(PublicKey(key))
    }

    /// `SHA256:` and the first 16 hex digits of the key's hash, for people to compare.
    pub fn fingerprint(&self) -> String {
        let hash = hex::encode(Sha256::digest(self.0.as_bytes()));
        format!("SHA256:{}", &hash[..16])
    }

    pub(crate) fn accepts(&self, message: &[u8], signature: &[u8; 64]) -> bool {
        self.0
            .verify_strict(message, &Signature::from_bytes(signature))
            .is_ok()
    }
}

impl fmt::Display for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{PUBLIC_PREFIX}{}", STANDARD.encode(self.0.as_bytes()))
    }
}

fn decode(text: &str, prefix: &str) -> Option<[u8; 32]> {
    let bytes = STANDARD.decode(text.strip_prefix(prefix)?).ok()?;
    bytes.try_into().ok()
}

fn io_error(path: &Path) -> impl Fn(io::Error) -> KeyError {
    move |e| KeyError::Io {
        path: path.to_path_buf(),
        kind: e.kind(),
        reason: e.to_string(),
    }
}
