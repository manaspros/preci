//! What was spent, and whether the next call still fits.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use preci_core::config::{Budget, Price};

use crate::usage::{CallFacts, Usage};

/// Why a call wasn't sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    TokensSpent,
    DollarsSpent,
    /// Dollars are capped and this model has no price in the config.
    UnknownPrice(String),
    /// Dollars are capped and this tool or setting costs more than its tokens.
    ExtraCost(String),
    /// What can't be metered, and what can.
    NotSupported(String),
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TokensSpent => {
                write!(
                    f,
                    "this eval's budget is spent: the call could pass the token cap"
                )
            }
            Self::DollarsSpent => {
                write!(
                    f,
                    "this eval's budget is spent: the call could pass the dollar cap"
                )
            }
            Self::UnknownPrice(model) => write!(
                f,
                "the budget is in dollars and `{}` has no price. Add it under `prices:` in the check's `eval:` block.",
                plain(model)
            ),
            Self::ExtraCost(what) => write!(
                f,
                "the budget is in dollars and `{}` can cost more than its tokens, which preci can't count. Use a token cap instead (`budget: {{ tokens: … }}`), or remove it from the request.",
                plain(what)
            ),
            Self::NotSupported(what) => write!(f, "{}", plain(what)),
        }
    }
}

impl std::error::Error for Refused {}

/// Text from a request, without characters that could move a terminal's cursor.
fn plain(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(300).collect()
}

/// Finished calls plus the estimates of those still running, so it is never too low.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spent {
    pub tokens: u64,
    /// `None` when a call's cost isn't known: its model has no price, or it used a tool that costs
    /// more than its tokens. Also `None` without any prices.
    pub micro_usd: Option<u64>,
    /// Calls that used tokens. Listing models and counting tokens are free.
    pub calls: u64,
}

#[derive(Debug, Clone, Copy, Default)]
struct Sum {
    tokens: u64,
    micro_usd: u64,
    calls: u64,
    /// Calls whose cost isn't known.
    unpriced: u64,
}

impl Sum {
    fn of(call: &CallFacts, usage: &Usage, price: Option<&Price>) -> Sum {
        if *usage == Usage::default() {
            return Sum::default();
        }
        let cost = call.cost(price, usage);
        Sum {
            tokens: usage.total(),
            micro_usd: cost.unwrap_or(0),
            calls: 1,
            unpriced: u64::from(cost.is_none()),
        }
    }

    fn plus(self, other: Sum) -> Sum {
        Sum {
            tokens: self.tokens.saturating_add(other.tokens),
            micro_usd: self.micro_usd.saturating_add(other.micro_usd),
            calls: self.calls + other.calls,
            unpriced: self.unpriced + other.unpriced,
        }
    }
}

#[derive(Debug, Default)]
struct State {
    settled: Sum,
    /// The estimates of the calls that are running, by ticket.
    running: BTreeMap<u64, Sum>,
    next: u64,
    refused: Option<Refused>,
}

impl State {
    fn total(&self) -> Sum {
        self.running
            .values()
            .fold(self.settled, |sum, one| sum.plus(*one))
    }
}

/// One budget, shared by every call of an eval.
#[derive(Debug)]
pub struct Ledger {
    budget: Budget,
    prices: BTreeMap<String, Price>,
    state: Arc<Mutex<State>>,
}

/// A call that was let through. Dropping it counts its estimate.
#[must_use = "dropping a ticket counts the call's estimate"]
#[derive(Debug)]
pub struct Ticket {
    id: u64,
    call: CallFacts,
    price: Option<Price>,
    state: Arc<Mutex<State>>,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Ledger {
    pub fn new(budget: Budget, prices: BTreeMap<String, Price>) -> Self {
        Self {
            budget,
            prices,
            state: Arc::default(),
        }
    }

    /// Reserves the call's estimate. Refuses when it could pass a cap.
    pub fn admit(&self, call: &CallFacts) -> Result<Ticket, Refused> {
        let price = self.prices.get(&call.model);
        let mut state = lock(&self.state);
        let sum = Sum::of(call, &call.estimate, price);
        if sum.calls > 0
            && let Some(refused) = self.objection(&state, sum, call)
        {
            state.refused.get_or_insert_with(|| refused.clone());
            return Err(refused);
        }
        let id = state.next;
        state.next += 1;
        state.running.insert(id, sum);
        Ok(Ticket {
            id,
            call: call.clone(),
            price: price.copied(),
            state: self.state.clone(),
        })
    }

    fn objection(&self, state: &State, sum: Sum, call: &CallFacts) -> Option<Refused> {
        let after = state.total().plus(sum);
        if self.budget.tokens.is_some_and(|cap| after.tokens > cap) {
            return Some(Refused::TokensSpent);
        }
        let cap = self.budget.micro_usd?;
        if let Some(what) = &call.extra_cost {
            return Some(Refused::ExtraCost(what.clone()));
        }
        if sum.unpriced > 0 {
            return Some(Refused::UnknownPrice(call.model.clone()));
        }
        (after.micro_usd > cap).then_some(Refused::DollarsSpent)
    }

    /// Replaces the estimate with what was used. `None`: unknown, so the estimate stands.
    /// A call that failed used `Usage::default()`.
    pub fn settle(&self, ticket: Ticket, actual: Option<Usage>) {
        if let Some(actual) = actual {
            let sum = Sum::of(&ticket.call, &actual, ticket.price.as_ref());
            if let Some(reserved) = lock(&ticket.state).running.get_mut(&ticket.id) {
                *reserved = sum;
            }
        }
    }

    pub fn spent(&self) -> Spent {
        let total = lock(&self.state).total();
        Spent {
            tokens: total.tokens,
            micro_usd: (total.unpriced == 0 && !self.prices.is_empty()).then_some(total.micro_usd),
            calls: total.calls,
        }
    }

    /// The first call that didn't fit. After one, the eval's results are incomplete.
    pub fn refused(&self) -> Option<Refused> {
        lock(&self.state).refused.clone()
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut state = lock(&self.state);
        if let Some(sum) = state.running.remove(&self.id) {
            state.settled = state.settled.plus(sum);
        }
    }
}
