//! Which calls got an answer. A tool may hide a provider's error and score the case with 0, so its
//! results alone don't show that something was never measured.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use sha2::{Digest, Sha256};

use crate::usage::Provider;

/// Calls that were sent and never answered, not even when the tool repeated them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Unanswered {
    pub calls: u64,
    /// The status of the latest one that the provider refused.
    pub status: Option<u16>,
}

#[derive(Debug, Clone, Copy)]
enum End {
    /// The call runs, or its client left before the answer was complete.
    Open,
    Answered,
    /// When the client was told, and with which status.
    Failed(u64, Option<u16>),
}

#[derive(Debug)]
struct Call {
    start: u64,
    end: End,
}

#[derive(Debug, Default)]
struct State {
    /// Counts starts and failures, so that a repeat can be told from a call beside it.
    clock: u64,
    running: usize,
    /// By a hash of the request. Prompts are never kept.
    calls: HashMap<[u8; 32], Vec<Call>>,
}

impl State {
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Answers(Arc<Mutex<State>>);

/// One call. Dropping it without a word means that nobody waited for the answer.
#[derive(Debug)]
pub(crate) struct Watch {
    key: [u8; 32],
    index: usize,
    answers: Answers,
}

impl Answers {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn start(&self, provider: Provider, path: &str, body: &[u8]) -> Watch {
        let mut hash = Sha256::new();
        hash.update(format!("{provider:?} {path}\n"));
        hash.update(body);
        let key = hash.finalize().into();
        let mut state = self.lock();
        let start = state.tick();
        state.running += 1;
        let same = state.calls.entry(key).or_default();
        same.push(Call {
            start,
            end: End::Open,
        });
        Watch {
            key,
            index: same.len() - 1,
            answers: self.clone(),
        }
    }

    pub fn running(&self) -> usize {
        self.lock().running
    }

    /// A call that failed is made good by one with the same request that started later. Each call
    /// makes good one other: two cases may ask the same, and both need an answer.
    pub fn unanswered(&self) -> Unanswered {
        let state = self.lock();
        let mut calls = 0;
        let mut latest: Option<(u64, u16)> = None;
        for same in state.calls.values() {
            // From when on a call can be the repeat of this one. A client that left may have
            // asked again before anybody noticed.
            let mut failed: Vec<(u64, Option<u16>)> = same
                .iter()
                .filter_map(|call| match call.end {
                    End::Answered => None,
                    End::Open => Some((call.start, None)),
                    End::Failed(at, status) => Some((at, status)),
                })
                .collect();
            failed.sort_unstable();
            // Already in the order of their starts.
            let mut later = same.iter().map(|call| call.start);
            for (at, status) in failed {
                if later.any(|start| start > at) {
                    continue;
                }
                calls += 1;
                if let Some(status) = status
                    && latest.is_none_or(|(before, _)| before < at)
                {
                    latest = Some((at, status));
                }
            }
        }
        Unanswered {
            calls,
            status: latest.map(|(_, status)| status),
        }
    }
}

impl Watch {
    /// To be called before the client can see the end, because it may ask again at once.
    pub fn answered(&self) {
        self.end(|_| End::Answered);
    }

    pub fn failed(&self, status: Option<u16>) {
        self.end(|state| End::Failed(state.tick(), status));
    }

    fn end(&self, end: impl FnOnce(&mut State) -> End) {
        let mut state = self.answers.lock();
        let end = end(&mut state);
        if let Some(call) = state
            .calls
            .get_mut(&self.key)
            .and_then(|same| same.get_mut(self.index))
        {
            call.end = end;
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.answers.lock().running -= 1;
    }
}
