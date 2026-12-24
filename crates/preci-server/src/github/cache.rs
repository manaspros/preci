//! What one server keeps from the forges in memory: GitHub's installation tokens and API version, and
//! answers that can't change, which is what a full commit id names. Every evaluation reads the same
//! files of the same commits again, and a forge counts each request. All forges share the answers: an
//! address starts with the host.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::Value;

use super::app_auth::Tokens;

/// Both limits keep the memory small. The oldest answer goes first.
const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_ENTRIES: usize = 20_000;

#[derive(Default)]
pub struct Cache {
    pub(super) tokens: Tokens,
    /// The API version in use on this server's GitHub, and until when.
    api_version: Mutex<Option<(&'static str, i64)>>,
    kept: Mutex<Kept>,
}

#[derive(Default)]
struct Kept {
    /// By address. `None`: the commit has no such file.
    answers: HashMap<String, (Arc<Option<Value>>, usize)>,
    order: VecDeque<String>,
    bytes: usize,
}

impl Cache {
    pub(super) fn api_version(&self) -> MutexGuard<'_, Option<(&'static str, i64)>> {
        self.api_version
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub fn get(&self, url: &str) -> Option<Arc<Option<Value>>> {
        let kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.answers.get(url).map(|(answer, _)| answer.clone())
    }

    /// `size` is the answer's length in bytes.
    pub fn put(&self, url: &str, answer: Arc<Option<Value>>, size: usize) {
        let size = size + 2 * url.len();
        if size > MAX_BYTES / 8 {
            return;
        }
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        if kept.answers.contains_key(url) {
            return;
        }
        kept.answers.insert(url.into(), (answer, size));
        kept.order.push_back(url.into());
        kept.bytes += size;
        while kept.bytes > MAX_BYTES || kept.order.len() > MAX_ENTRIES {
            let Some(oldest) = kept.order.pop_front() else {
                break;
            };
            if let Some((_, size)) = kept.answers.remove(&oldest) {
                kept.bytes -= size;
            }
        }
    }
}

/// Whether `rev` is a whole commit id, SHA-1 or SHA-256. A branch may not have such a name: GitHub
/// and GitLab refuse it.
pub fn is_commit(rev: &str) -> bool {
    matches!(rev.len(), 40 | 64) && rev.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_oldest_answers_make_room() {
        let cache = Cache::default();
        let size = MAX_BYTES / 10;
        for i in 0..20 {
            cache.put(&i.to_string(), Arc::new(None), size);
        }
        assert!(cache.get("0").is_none());
        assert!(cache.get("19").is_some());
        let kept = cache.kept.lock().unwrap();
        assert!(kept.bytes <= MAX_BYTES);
        assert_eq!(kept.answers.len(), kept.order.len());
    }

    #[test]
    fn only_whole_ids_are_commits() {
        assert!(is_commit(&"a1".repeat(20)));
        for rev in ["main", "a1b2c3", &"A1".repeat(20), &"g1".repeat(20)] {
            assert!(!is_commit(rev), "{rev}");
        }
    }
}
