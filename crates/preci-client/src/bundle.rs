//! The org's current policy bundle, from the server or the copy saved on this computer.
//!
//! A bundle counts only when one of the keys in the repo's `org` block signed it, whether it
//! comes from the server or from disk. The highest version ever accepted is kept, so an old
//! bundle can't be served again.

use std::path::{Path, PathBuf};

use preci_attest::bundle::{BundleError, BundlePayload, open_bundle};
use preci_attest::dsse::Envelope;
use preci_attest::keys::PublicKey;
use preci_core::config::OrgRef;
use serde::{Deserialize, Serialize};

use crate::http::{
    Client, ClientError, clock_note, file_stem, now, plain, same_server, server_url,
};
use crate::state::{Saved, lock, read_json, state_dir};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BundleState {
    /// From the server just now.
    Fresh(BundlePayload),
    /// The saved copy: the server wasn't asked, or had nothing usable.
    Cached(BundlePayload),
    /// The newest one there is, but its time is over.
    Expired(BundlePayload),
    /// No usable bundle, and why.
    None(String),
}

impl BundleState {
    pub fn payload(&self) -> Option<&BundlePayload> {
        match self {
            BundleState::Fresh(b) | BundleState::Cached(b) | BundleState::Expired(b) => Some(b),
            BundleState::None(_) => None,
        }
    }
}

/// The bundle to use, with what a person should know about it.
#[derive(Debug, Clone)]
pub struct Current {
    pub state: BundleState,
    /// What went wrong on the way, one sentence or two each, ending with a command.
    pub notes: Vec<String>,
    /// The version the server says is its newest. Not signed: use it only to call a bundle old.
    pub server_version: Option<u64>,
    /// The server answered.
    pub reached: bool,
    /// With [`BundleState::None`]: nothing on this computer is wrong. It never had a policy, and
    /// there is no login, no answer from the server, or no policy there.
    pub never_had: bool,
    /// With [`BundleState::None`]: a policy is saved on this computer, but its file can't be read, and
    /// there is no other one.
    pub unreadable: bool,
}

/// The bundle for `org`. With `refresh`, the server is asked first.
pub fn current_bundle(org: &OrgRef, refresh: bool) -> BundleState {
    bundle_with_notes(org, refresh).state
}

/// [`current_bundle`], with notes.
pub fn bundle_with_notes(org: &OrgRef, refresh: bool) -> Current {
    match state_dir() {
        Some(state) => bundle_in(&state, org, refresh),
        None => Current {
            never_had: true,
            ..none(
                "this account has no config folder, so no login can be saved. Set HOME (APPDATA on Windows), then run `preci login`.",
            )
        },
    }
}

fn none(why: impl Into<String>) -> Current {
    Current {
        state: BundleState::None(why.into()),
        notes: vec![],
        server_version: None,
        reached: false,
        never_had: false,
        unreadable: false,
    }
}

/// `<state>/bundles/<host>.json`.
#[derive(Default, Serialize, Deserialize)]
struct Cache {
    /// The highest version accepted so far.
    highest: u64,
    envelope: Option<Envelope>,
}

fn cache_file(state: &Path, server: &str) -> PathBuf {
    state
        .join("bundles")
        .join(format!("{}.json", file_stem(server)))
}

/// Also whether there is a file that can't be read.
fn read_cache(path: &Path) -> (Cache, bool) {
    match read_json(path) {
        Saved::Found(cache) => (cache, false),
        Saved::Missing => (Cache::default(), false),
        Saved::Damaged => (Cache::default(), true),
    }
}

/// A bundle with a good signature that isn't older than the highest version seen.
struct Opened {
    payload: BundlePayload,
    expired: bool,
}

/// Why a bundle isn't used.
enum Unusable {
    Bundle(BundleError),
    /// A trusted key signed it, but for this server.
    OtherServer(String),
}

fn open(
    env: &Envelope,
    keys: &[PublicKey],
    highest: u64,
    server: &str,
) -> Result<Opened, Unusable> {
    let (payload, expired) = match open_bundle(env, keys, now(), highest) {
        Ok(payload) => (payload, false),
        Err(BundleError::Expired) => {
            let payload = open_bundle(env, keys, i64::MIN, highest).map_err(Unusable::Bundle)?;
            (payload, true)
        }
        Err(e) => return Err(Unusable::Bundle(e)),
    };
    // Bundles from before the field existed name no server.
    match &payload.server {
        Some(other) if !same_server(other, server) => Err(Unusable::OtherServer(plain(other))),
        _ => Ok(Opened { payload, expired }),
    }
}

/// [`bundle_with_notes`] with the files in `state` instead of the user's own folder.
pub fn bundle_in(state: &Path, org: &OrgRef, refresh: bool) -> Current {
    let server = match server_url(&org.server) {
        Ok(server) => server,
        Err(e) => return none(e.to_string()),
    };
    let mut notes = Vec::new();
    let mut keys = Vec::new();
    for text in &org.bundle_keys {
        match PublicKey::parse(text) {
            Ok(key) => keys.push(key),
            Err(e) => notes.push(format!(
                "a key under `org.bundle_keys` is ignored: {e}. Fix it in .preci.yml, then run `preci doctor`."
            )),
        }
    }

    let path = cache_file(state, &server);
    let mut why_none = None;
    let mut server_version = None;
    let mut reached = false;
    let mut served = None;
    // Whether it is only the server, or the login to it, that gives no policy.
    let mut not_from_there = true;
    if refresh {
        let client = Client::for_server_in(state, &server);
        let answer = client
            .as_ref()
            .map_err(Clone::clone)
            .and_then(Client::latest_bundle);
        if let Ok(client) = &client {
            reached = client.skew().is_some();
            notes.extend(client.skew().and_then(clock_note));
        }
        match answer {
            Ok(Some((envelope, version))) => {
                server_version = version;
                served = Some(envelope);
            }
            Ok(None) => {
                why_none = Some(
                    "the org server has no policy yet. Ask an admin to release one, then run `preci run`."
                        .to_string(),
                );
            }
            Err(e) => {
                why_none = Some(e.to_string());
                not_from_there = !matches!(e, ClientError::BadUrl(_) | ClientError::Local(_));
                if e != ClientError::NotLoggedIn {
                    reached |= !matches!(e, ClientError::Unreachable | ClientError::Local(_));
                }
            }
        }
    }

    // Read, compare and write under one lock: another run may be saving a newer version.
    let locked = lock(&path);
    let (mut cache, damaged) = read_cache(&path);
    let saved_before = damaged || cache.envelope.is_some();
    let never_had = not_from_there && !damaged && served.is_none() && cache.envelope.is_none();
    let mut fresh = None;
    if let Some(envelope) = served {
        match open(&envelope, &keys, cache.highest, &server) {
            Ok(opened) => {
                cache = Cache {
                    highest: opened.payload.version,
                    envelope: Some(envelope),
                };
                let saved = serde_json::to_vec(&cache)
                    .map_err(std::io::Error::other)
                    .and_then(|bytes| preci_core::atomic::write(&path, &bytes));
                if let Err(e) = saved {
                    notes.push(format!(
                        "the policy could not be saved in {} ({e}), so it won't be there when you are offline. Check that the folder is writable, then run `preci doctor`.",
                        path.display()
                    ));
                }
                fresh = Some(opened);
            }
            Err(e) => {
                let note = refused(&e, &envelope, &keys, cache.highest, &server);
                why_none = Some(note.clone());
                notes.push(note);
            }
        }
    } else if let Some(why) = &why_none {
        notes.push(why.clone());
    }
    drop(locked);

    let is_fresh = fresh.is_some();
    let saved = || {
        let envelope = cache.envelope.as_ref()?;
        match open(envelope, &keys, cache.highest, &server) {
            Ok(opened) => Some(opened),
            Err(e) => {
                why_none.get_or_insert_with(|| {
                    let why = match e {
                        Unusable::Bundle(e) => e.to_string(),
                        Unusable::OtherServer(other) => {
                            format!("it was signed for the server {other}, and this repo uses {server}")
                        }
                    };
                    format!(
                        "the policy saved on this computer can't be used: {why}. Run `preci doctor`."
                    )
                });
                None
            }
        }
    };
    let state = match fresh.or_else(saved) {
        Some(Opened {
            payload,
            expired: true,
        }) => {
            notes.push(format!(
                "the org policy (version {}) has expired, so results don't count as compliant. Ask an admin to release it again, then run `preci run`.",
                payload.version
            ));
            BundleState::Expired(payload)
        }
        Some(Opened { payload, .. }) if is_fresh => BundleState::Fresh(payload),
        Some(Opened { payload, .. }) => BundleState::Cached(payload),
        None => {
            let why = why_none.unwrap_or_else(|| {
                "no org policy is saved on this computer yet. Run `preci login`.".to_string()
            });
            notes.retain(|n| *n != why);
            let why = match damaged {
                true => format!(
                    "the org policy saved in {} can't be read, and preci could not get it from the server again: {why}",
                    path.display()
                ),
                false => why,
            };
            BundleState::None(why)
        }
    };
    let unreadable = damaged && matches!(state, BundleState::None(_));
    Current {
        state,
        notes,
        server_version,
        reached,
        never_had,
        unreadable,
    }
}

/// Why a bundle from the server isn't used.
fn refused(
    e: &Unusable,
    envelope: &Envelope,
    keys: &[PublicKey],
    highest: u64,
    server: &str,
) -> String {
    let e = match e {
        Unusable::Bundle(e) => e,
        Unusable::OtherServer(other) => {
            return format!(
                "the policy on the org server was signed for the server {other}, but this repo uses {server}, so it was refused. If `org.server` in .preci.yml is right, tell an admin, then run `preci doctor`."
            );
        }
    };
    match e {
        BundleError::Older => {
            let version = open_bundle(envelope, keys, i64::MIN, 0).map_or(0, |b| b.version);
            format!(
                "the org server offered policy version {version}, but this computer has already used version {highest}, so the older one was refused. Tell an admin, then run `preci doctor`."
            )
        }
        BundleError::BadSignature => "the policy on the org server is not signed by a key that this repo's default branch lists, so it was refused. If the key was changed on purpose, run `git fetch`; if not, tell an admin.".to_string(),
        e => format!("the policy on the org server was refused: {e}. Run `preci doctor`."),
    }
}
