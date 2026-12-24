//! Signatures for preci: device keys, signed run statements and policy bundles.
//!
//! The CLI and the server both use this crate, so they cannot disagree about what is signed.
//! Everything signed travels in a DSSE [`dsse::Envelope`] whose payload type is part of the
//! signature: a signature made for one purpose is never valid for another.
//!
//! A good signature says which key signed which bytes. It does not say that the bytes are true:
//! the person who holds a device key controls the machine the checks ran on.

pub mod bundle;
pub mod dsse;
pub mod keys;
pub mod statement;

/// Payload type of the proof that a device holds its key, exchanged for a server session.
pub const SESSION_TYPE: &str = "application/vnd.preci.session+json";
