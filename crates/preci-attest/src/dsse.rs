//! DSSE v1 envelopes: <https://github.com/secure-systems-lab/dsse/blob/master/protocol.md>

use base64::Engine;
use base64::alphabet;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD};
use base64::engine::{DecodePaddingMode, general_purpose::NO_PAD};
use serde::{Deserialize, Serialize};

use crate::keys::{PublicKey, SecretKey};

/// More than any real envelope has. Every signature tried costs a hash of the whole payload, and
/// the server checks envelopes from strangers.
const MAX_SIGNATURES: usize = 16;

const READ: GeneralPurposeConfig = NO_PAD.with_decode_padding_mode(DecodePaddingMode::Indifferent);
const READ_STANDARD: GeneralPurpose = GeneralPurpose::new(&alphabet::STANDARD, READ);
const READ_URL_SAFE: GeneralPurpose = GeneralPurpose::new(&alphabet::URL_SAFE, READ);

/// Signed bytes in the DSSE JSON form. Nothing in it can be believed before [`verify`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    /// Base64 of the signed bytes.
    pub payload: String,
    #[serde(rename = "payloadType")]
    pub payload_type: String,
    pub signatures: Vec<Signature>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signature {
    /// A hint for people reading the envelope. It is not signed, so [`verify`] ignores it.
    #[serde(default)]
    pub keyid: String,
    /// Base64 of the ed25519 signature.
    pub sig: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VerifyError {
    #[error("the signature does not match: the content was changed, or another key signed it")]
    BadSignature,
    #[error("this is signed as `{found}`, not as `{expected}`")]
    WrongType { expected: String, found: String },
    #[error("the signed content cannot be read: {0}")]
    Format(String),
}

/// The bytes that get signed: type and body, each with its length in front.
pub fn pae(payload_type: &str, body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "DSSEv1 {} {payload_type} {} ",
        payload_type.len(),
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

pub fn sign(payload_type: &str, body: &[u8], key: &SecretKey) -> Envelope {
    Envelope {
        payload: STANDARD.encode(body),
        payload_type: payload_type.to_string(),
        signatures: vec![Signature {
            keyid: key.public().fingerprint(),
            sig: STANDARD.encode(key.sign(&pae(payload_type, body))),
        }],
    }
}

/// The signed bytes, when at least one of `keys` signed them as `payload_type`.
///
/// Parse only what this returns, never `env.payload` again.
pub fn verify(
    env: &Envelope,
    payload_type: &str,
    keys: &[PublicKey],
) -> Result<Vec<u8>, VerifyError> {
    if env.payload_type != payload_type {
        return Err(VerifyError::WrongType {
            expected: payload_type.to_string(),
            found: env.payload_type.clone(),
        });
    }
    if env.signatures.len() > MAX_SIGNATURES {
        return Err(VerifyError::Format(format!(
            "it has more than {MAX_SIGNATURES} signatures"
        )));
    }
    let body = decode(&env.payload)
        .ok_or_else(|| VerifyError::Format("the payload is not base64".into()))?;
    let message = pae(payload_type, &body);
    let signed = env
        .signatures
        .iter()
        .filter_map(|s| <[u8; 64]>::try_from(decode(&s.sig)?).ok())
        .any(|sig| keys.iter().any(|key| key.accepts(&message, &sig)));
    if signed {
        Ok(body)
    } else {
        Err(VerifyError::BadSignature)
    }
}

/// DSSE lets a signer use either base64 alphabet and makes a verifier read both.
fn decode(text: &str) -> Option<Vec<u8>> {
    READ_STANDARD
        .decode(text)
        .or_else(|_| READ_URL_SAFE.decode(text))
        .ok()
}
