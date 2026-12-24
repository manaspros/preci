//! Policy bundles: an org's policy files, signed by the release job of its policy repo.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::dsse::{self, Envelope, VerifyError};
use crate::keys::{PublicKey, SecretKey};

pub const BUNDLE_TYPE: &str = "application/vnd.preci.bundle+json";
/// The only value of [`BundlePayload::schema`] this version reads.
pub const BUNDLE_SCHEMA: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundlePayload {
    pub schema: u32,
    pub org: String,
    /// Address of the server it is for, without a slash at the end. `None` in bundles whose signer
    /// didn't know it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// Only ever goes up, also when old policy comes back.
    pub version: u64,
    /// Unix seconds.
    pub issued_at: i64,
    /// The first Unix second at which the bundle no longer counts.
    pub expires_at: i64,
    pub source_commit: String,
    /// Policy YAML as written, by its path in the policy repo.
    pub files: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BundleError {
    #[error("no trusted key signed this policy bundle, or it was changed after signing")]
    BadSignature,
    #[error("this policy bundle has expired")]
    Expired,
    #[error("this policy bundle is older than one already seen")]
    Older,
    #[error("this policy bundle cannot be read: {0}")]
    Format(String),
}

impl From<VerifyError> for BundleError {
    fn from(e: VerifyError) -> Self {
        match e {
            VerifyError::BadSignature => BundleError::BadSignature,
            VerifyError::Format(why) => BundleError::Format(why),
            wrong_type @ VerifyError::WrongType { .. } => {
                BundleError::Format(wrong_type.to_string())
            }
        }
    }
}

pub fn sign_bundle(p: &BundlePayload, key: &SecretKey) -> Envelope {
    let body = serde_json::to_vec(p).expect("a bundle has only string keys");
    dsse::sign(BUNDLE_TYPE, &body, key)
}

/// Check the signature, then that the bundle is no older than `min_version` and not expired at
/// `now` (Unix seconds).
///
/// A bundle that is both too old and expired is [`BundleError::Older`]. An expired bundle may
/// still have a use, labelled as stale; a replayed one has none.
pub fn open_bundle(
    env: &Envelope,
    keys: &[PublicKey],
    now: i64,
    min_version: u64,
) -> Result<BundlePayload, BundleError> {
    #[derive(Deserialize)]
    struct Head {
        schema: u32,
    }

    let body = dsse::verify(env, BUNDLE_TYPE, keys)?;
    let unreadable = |e: serde_json::Error| BundleError::Format(e.to_string());
    // The schema comes first: another one may have other fields.
    let Head { schema } = serde_json::from_slice(&body).map_err(unreadable)?;
    if schema != BUNDLE_SCHEMA {
        return Err(BundleError::Format(format!(
            "it uses format {schema} and this preci reads format {BUNDLE_SCHEMA}. Update preci"
        )));
    }
    let bundle: BundlePayload = serde_json::from_slice(&body).map_err(unreadable)?;
    if bundle.version < min_version {
        return Err(BundleError::Older);
    }
    if now >= bundle.expires_at {
        return Err(BundleError::Expired);
    }
    Ok(bundle)
}
