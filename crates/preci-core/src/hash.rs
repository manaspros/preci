//! Canonical hashing: SHA-256 over RFC 8785 (JCS) JSON, so equal data hashes equally
//! no matter how its maps were ordered.

use serde::Serialize;
use sha2::{Digest, Sha256};

/// SHA-256, lowercase hex, of the RFC 8785 canonical JSON form of `v`.
///
/// # Panics
/// Panics if `v` cannot be represented as JSON (for example a map with non-string keys).
/// Every type preci hashes is plain data, so that would be a programming error.
pub fn canonical_hash<T: Serialize>(v: &T) -> String {
    let bytes = serde_jcs::to_vec(v).expect("value is representable as canonical JSON");
    hex::encode(Sha256::digest(&bytes))
}
