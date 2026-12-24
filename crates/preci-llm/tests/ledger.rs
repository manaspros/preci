//! The budget: what is let through, and what a call is counted as.

use std::collections::BTreeMap;

use preci_core::config::{Budget, Price};
use preci_llm::{CallFacts, Ledger, Provider, Refused, Usage};
use proptest::prelude::*;

const MODEL: &str = "claude-test";

fn tokens(cap: u64) -> Budget {
    Budget {
        tokens: Some(cap),
        micro_usd: None,
    }
}

fn dollars(cap: u64) -> Budget {
    Budget {
        tokens: None,
        micro_usd: Some(cap),
    }
}

/// 3 dollars per million input tokens and 15 per million output tokens.
fn prices() -> BTreeMap<String, Price> {
    let price = Price {
        input: 3_000_000,
        output: 15_000_000,
        cache_write: None,
    };
    BTreeMap::from([(MODEL.to_string(), price)])
}

fn usage(input: u64, output: u64) -> Usage {
    Usage {
        input,
        output,
        cache_write: 0,
    }
}

fn call(input: u64, output: u64) -> CallFacts {
    CallFacts {
        model: MODEL.into(),
        estimate: usage(input, output),
        stream: false,
        provider: Provider::Anthropic,
        extra_cost: None,
    }
}

/// How a call in the simulation ends.
#[derive(Debug, Clone, Copy)]
enum End {
    /// Percent of the estimate that was really used.
    Measured(u64),
    Unknown,
    Failed,
    /// The code handling the call went away without settling it.
    Forgotten,
}

fn end() -> impl Strategy<Value = End> {
    prop_oneof![
        4 => (0..=100u64).prop_map(End::Measured),
        1 => Just(End::Unknown),
        1 => Just(End::Failed),
        1 => Just(End::Forgotten),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn spend_never_passes_the_cap(
        cap in 0..20_000u64,
        in_dollars in any::<bool>(),
        calls in prop::collection::vec((1..400u64, 0..400u64, end()), 1..160),
    ) {
        let budget = if in_dollars { dollars(cap) } else { tokens(cap) };
        let ledger = Ledger::new(budget, prices());
        std::thread::scope(|scope| {
            for part in calls.chunks(calls.len().div_ceil(8)) {
                let ledger = &ledger;
                scope.spawn(move || {
                    for &(input, output, end) in part {
                        let Ok(ticket) = ledger.admit(&call(input, output)) else { continue };
                        std::thread::yield_now();
                        match end {
                            End::Measured(p) => ledger.settle(ticket, Some(usage(input * p / 100, output * p / 100))),
                            End::Unknown => ledger.settle(ticket, None),
                            End::Failed => ledger.settle(ticket, Some(Usage::default())),
                            End::Forgotten => drop(ticket),
                        }
                    }
                });
            }
        });
        let spent = ledger.spent();
        let used = if in_dollars { spent.micro_usd.expect("every model has a price") } else { spent.tokens };
        prop_assert!(used <= cap, "spent {used} of {cap}");
    }
}

#[test]
fn in_flight_calls_are_reserved() {
    let ledger = Ledger::new(tokens(100), BTreeMap::new());
    let first = ledger.admit(&call(40, 20)).unwrap();
    // Counted while it runs: a run that is stopped now must not look cheaper than it may have been.
    assert_eq!(ledger.spent().tokens, 60);
    assert_eq!(
        ledger.admit(&call(40, 20)).unwrap_err(),
        Refused::TokensSpent
    );
    ledger.settle(first, Some(usage(10, 10)));
    assert_eq!(ledger.spent().tokens, 20);
    let fits = ledger.admit(&call(40, 40));
    assert!(fits.is_ok(), "80 tokens are free now");
}

#[test]
fn failed_call_releases_its_reservation() {
    let ledger = Ledger::new(tokens(100), BTreeMap::new());
    let ticket = ledger.admit(&call(50, 50)).unwrap();
    ledger.settle(ticket, Some(Usage::default()));
    let spent = ledger.spent();
    assert_eq!((spent.tokens, spent.calls), (0, 0));
    let fits = ledger.admit(&call(50, 50));
    assert!(fits.is_ok(), "nothing was spent");
}

#[test]
fn missing_usage_counts_the_estimate() {
    let ledger = Ledger::new(tokens(1000), prices());
    let ticket = ledger.admit(&call(50, 50)).unwrap();
    ledger.settle(ticket, None);
    let spent = ledger.spent();
    assert_eq!((spent.tokens, spent.calls), (100, 1));
    assert_eq!(spent.micro_usd, Some(50 * 3 + 50 * 15));
}

#[test]
fn forgotten_ticket_counts_the_estimate() {
    let ledger = Ledger::new(tokens(1000), BTreeMap::new());
    drop(ledger.admit(&call(50, 50)).unwrap());
    let spent = ledger.spent();
    assert_eq!((spent.tokens, spent.calls), (100, 1));
}

#[test]
fn more_than_the_estimate_is_counted_in_full() {
    let ledger = Ledger::new(tokens(100), BTreeMap::new());
    let ticket = ledger.admit(&call(10, 10)).unwrap();
    ledger.settle(ticket, Some(usage(200, 10)));
    assert_eq!(ledger.spent().tokens, 210);
    assert_eq!(ledger.admit(&call(1, 0)).unwrap_err(), Refused::TokensSpent);
}

#[test]
fn both_caps_hold_and_the_first_refusal_is_kept() {
    let budget = Budget {
        tokens: Some(1000),
        micro_usd: Some(100),
    };
    let ledger = Ledger::new(budget, prices());
    assert_eq!(ledger.refused(), None);
    assert_eq!(
        ledger.admit(&call(10, 10)).unwrap_err(),
        Refused::DollarsSpent
    );
    assert_eq!(
        ledger.admit(&call(2000, 0)).unwrap_err(),
        Refused::TokensSpent
    );
    assert_eq!(ledger.refused(), Some(Refused::DollarsSpent));
}

#[test]
fn unknown_price_is_refused_when_dollars_are_capped() {
    let ledger = Ledger::new(dollars(1_000_000), prices());
    let mut other = call(1, 1);
    other.model = "other-model".into();
    let refused = ledger.admit(&other).unwrap_err();
    assert_eq!(refused, Refused::UnknownPrice("other-model".into()));
    assert!(refused.to_string().contains("prices"), "{refused}");
    assert_eq!(ledger.refused(), Some(refused));
}

#[test]
fn token_cap_needs_no_price() {
    let ledger = Ledger::new(tokens(100), BTreeMap::new());
    let ticket = ledger.admit(&call(10, 10)).unwrap();
    ledger.settle(ticket, Some(usage(10, 10)));
    let spent = ledger.spent();
    // Not Some(0): the cost isn't known.
    assert_eq!((spent.tokens, spent.micro_usd), (20, None));
}

#[test]
fn free_calls_are_let_through_and_not_counted() {
    let ledger = Ledger::new(dollars(0), prices());
    let free = CallFacts {
        model: String::new(),
        estimate: Usage::default(),
        stream: false,
        provider: Provider::Anthropic,
        extra_cost: None,
    };
    let ticket = ledger.admit(&free).unwrap();
    ledger.settle(ticket, None);
    assert_eq!(ledger.spent().calls, 0);
}

#[test]
fn absurd_numbers_do_not_wrap_around() {
    let ledger = Ledger::new(dollars(u64::MAX - 1), prices());
    assert_eq!(
        ledger.admit(&call(u64::MAX, u64::MAX)).unwrap_err(),
        Refused::DollarsSpent
    );
    let ticket = ledger.admit(&call(1, 1)).unwrap();
    ledger.settle(ticket, Some(usage(u64::MAX, u64::MAX)));
    assert_eq!(ledger.spent().tokens, u64::MAX);
}

/// 1 micro-dollar per token, in and out.
fn flat(cache_write: Option<u64>) -> Price {
    Price {
        input: 1_000_000,
        output: 1_000_000,
        cache_write,
    }
}

#[test]
fn a_part_of_a_micro_dollar_is_rounded_up() {
    let price = Price {
        input: 1,
        output: 1,
        cache_write: None,
    };
    let cost = |usage| call(1, 1).cost(Some(&price), &usage);
    assert_eq!(cost(usage(1, 0)), Some(1));
    assert_eq!(cost(usage(500_000, 500_000)), Some(1));
    assert_eq!(cost(Usage::default()), Some(0));
}

#[test]
fn cache_writes_cost_the_providers_highest_rate() {
    let used = Usage {
        input: 1000,
        output: 10,
        cache_write: 400,
    };
    let mut call = call(1, 1);
    let cost = |call: &CallFacts, price: Price| call.cost(Some(&price), &used);
    // 600 plain, 400 at twice the price, 10 out.
    assert_eq!(cost(&call, flat(None)), Some(600 + 800 + 10));
    call.provider = Provider::Openai;
    assert_eq!(cost(&call, flat(None)), Some(600 + 1000 + 10));
    // The config knows better.
    assert_eq!(cost(&call, flat(Some(1_250_000))), Some(600 + 500 + 10));
}

#[test]
fn cache_writes_do_not_change_the_token_count() {
    let ledger = Ledger::new(tokens(1000), prices());
    let ticket = ledger.admit(&call(10, 10)).unwrap();
    let used = Usage {
        input: 100,
        output: 10,
        cache_write: 90,
    };
    ledger.settle(ticket, Some(used));
    let spent = ledger.spent();
    assert_eq!(spent.tokens, 110);
    assert_eq!(spent.micro_usd, Some(10 * 3 + 90 * 6 + 10 * 15));
}

#[test]
fn a_possible_cache_write_is_reserved() {
    let mut call = call(100, 0);
    call.estimate.cache_write = 100;
    let ledger = Ledger::new(dollars(599), prices());
    assert_eq!(ledger.admit(&call).unwrap_err(), Refused::DollarsSpent);
    let ledger = Ledger::new(dollars(600), prices());
    assert!(ledger.admit(&call).is_ok());
}

#[test]
fn tool_with_its_own_cost_is_refused_when_dollars_are_capped() {
    let mut call = call(1, 1);
    call.extra_cost = Some("web_search_20260318".into());
    let budget = Budget {
        tokens: Some(1000),
        micro_usd: Some(1_000_000),
    };
    for budget in [dollars(1_000_000), budget] {
        let ledger = Ledger::new(budget, prices());
        let refused = ledger.admit(&call).unwrap_err();
        assert_eq!(refused, Refused::ExtraCost("web_search_20260318".into()));
        let text = refused.to_string();
        for part in ["`web_search_20260318`", "token cap", "remove"] {
            assert!(text.contains(part), "{text}");
        }
        assert_eq!(ledger.refused(), Some(refused));
        assert_eq!(ledger.spent().tokens, 0);
    }
}

#[test]
fn tool_with_its_own_cost_has_no_dollar_total() {
    let ledger = Ledger::new(tokens(1000), prices());
    let mut search = call(1, 1);
    search.extra_cost = Some("web_search".into());
    let ticket = ledger.admit(&search).unwrap();
    assert_eq!(ledger.spent().micro_usd, None);
    ledger.settle(ticket, Some(usage(10, 10)));
    let ticket = ledger.admit(&call(1, 1)).unwrap();
    ledger.settle(ticket, Some(usage(10, 10)));
    let spent = ledger.spent();
    assert_eq!((spent.tokens, spent.micro_usd), (40, None));
}
