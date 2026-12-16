//! Property-based tests: random request timings, costs, limits and windows, with
//! shrinking, so a failure is reported as the smallest input that breaks the contract.
//! Complements the hand-seeded conformance suite in `conformance.rs`.
//!
//! Run more cases with `PROPTEST_CASES=10000 cargo test -p ratelab --test properties`.

use proptest::prelude::*;
use ratelab::tokens::{Accounting, ModelPolicy, TokenLimiter, TokenPolicy, TokenRequest};
use ratelab::{Algorithm, Cost, ManualClock, RateLimitConfig, RateLimiter};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

fn build(a: Algorithm, limit: u64, window_ns: u64) -> (Box<dyn RateLimiter>, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new());
    let config = RateLimitConfig::new(limit, Duration::from_nanos(window_ns)).unwrap();
    (a.build(config, Arc::clone(&clock)), clock)
}

fn algorithm() -> impl Strategy<Value = Algorithm> {
    prop::sample::select(Algorithm::ALL.to_vec())
}

/// (gap before the request in ns, cost) pairs.
fn requests(window_ns: u64, limit: u64) -> impl Strategy<Value = Vec<(u64, u64)>> {
    prop::collection::vec((0..window_ns / 4 + 1, 0..=limit + 1), 1..300)
}

fn bound(a: Algorithm, limit: u64) -> u64 {
    match a {
        Algorithm::SlidingWindow => limit,
        Algorithm::TokenBucket
        | Algorithm::LeakyBucket
        | Algorithm::FixedWindow
        | Algorithm::Gcra => 2 * limit,
    }
}

/// The exact rule written independently of the library: admit iff the units admitted
/// in `(t - window, t]` plus this cost stay within the limit.
struct Oracle {
    limit: u64,
    window: u64,
    log: VecDeque<(u64, u64)>,
}

impl Oracle {
    fn admit(&mut self, t: u64, cost: u64) -> bool {
        while self
            .log
            .front()
            .is_some_and(|&(at, _)| t - at >= self.window)
        {
            self.log.pop_front();
        }
        let used: u64 = self.log.iter().map(|&(_, c)| c).sum();
        if used + cost <= self.limit {
            if cost > 0 {
                self.log.push_back((t, cost));
            }
            true
        } else {
            false
        }
    }
}

proptest! {

    /// No algorithm admits more than its documented bound in any span of one window.
    #[test]
    fn never_exceeds_its_bound_in_any_window(
        a in algorithm(),
        limit in 1u64..50,
        window_ns in 1_000u64..10_000_000,
        reqs in requests(10_000_000, 50),
    ) {
        let (l, clock) = build(a, limit, window_ns);
        let mut t = 0u64;
        let mut admitted: VecDeque<(u64, u64)> = VecDeque::new();
        for (gap, cost) in reqs {
            let gap = gap % (window_ns / 4 + 1);
            clock.advance(Duration::from_nanos(gap));
            t += gap;
            let d = l.check("k", Cost(cost));
            prop_assert!(d.remaining.0 <= limit, "{a}: remaining {} > limit", d.remaining.0);
            if cost > limit {
                prop_assert!(!d.allowed, "{a}: admitted cost {cost} above limit {limit}");
                prop_assert_eq!(d.retry_after, None);
            }
            if d.allowed {
                prop_assert_eq!(d.retry_after, None);
                if cost > 0 {
                    admitted.push_back((t, cost));
                }
            }
            while admitted.front().is_some_and(|&(at, _)| t - at >= window_ns) {
                admitted.pop_front();
            }
            let in_window: u64 = admitted.iter().map(|&(_, c)| c).sum();
            prop_assert!(
                in_window <= bound(a, limit),
                "{a}: {in_window} units in one window, bound {}",
                bound(a, limit)
            );
        }
    }

    /// A denial's retry_after is exact: 1 ns earlier is still denied, at retry_after the
    /// same request is admitted (no other traffic in between).
    #[test]
    fn retry_after_is_exact(
        a in algorithm(),
        limit in 1u64..40,
        window_ns in 1_000u64..5_000_000,
        reqs in requests(5_000_000, 40),
    ) {
        let (l, clock) = build(a, limit, window_ns);
        for (gap, cost) in reqs {
            clock.advance(Duration::from_nanos(gap % (window_ns / 4 + 1)));
            let cost = cost.clamp(1, limit);
            let d = l.check("k", Cost(cost));
            if d.allowed {
                continue;
            }
            let wait = d.retry_after.expect("cost <= limit always has a retry");
            prop_assert!(wait > Duration::ZERO);
            clock.advance(wait - Duration::from_nanos(1));
            prop_assert!(!l.check("k", Cost(cost)).allowed, "{a}: allowed 1 ns early");
            clock.advance(Duration::from_nanos(1));
            prop_assert!(l.check("k", Cost(cost)).allowed, "{a}: denied at retry_after");
        }
    }

    /// Model-based: the sliding window makes exactly the oracle's decisions.
    #[test]
    fn sliding_window_matches_the_exact_oracle(
        limit in 1u64..30,
        window_ns in 1_000u64..5_000_000,
        reqs in requests(5_000_000, 30),
    ) {
        let (l, clock) = build(Algorithm::SlidingWindow, limit, window_ns);
        let mut oracle = Oracle { limit, window: window_ns, log: VecDeque::new() };
        let mut t = 0u64;
        for (i, (gap, cost)) in reqs.into_iter().enumerate() {
            let gap = gap % (window_ns / 4 + 1);
            clock.advance(Duration::from_nanos(gap));
            t += gap;
            let got = l.check("k", Cost(cost)).allowed;
            let want = oracle.admit(t, cost);
            prop_assert_eq!(got, want, "request {} at t={} cost {}", i, t, cost);
        }
    }

    /// Same inputs, same decisions: no hidden state, randomness or wall clock.
    #[test]
    fn decisions_are_deterministic(
        a in algorithm(),
        limit in 1u64..40,
        reqs in requests(1_000_000, 40),
    ) {
        let run = || {
            let (l, clock) = build(a, limit, 1_000_000);
            reqs.iter()
                .map(|&(gap, cost)| {
                    clock.advance(Duration::from_nanos(gap));
                    l.check("k", Cost(cost))
                })
                .collect::<Vec<_>>()
        };
        prop_assert_eq!(run(), run());
    }
}

/// (gap ns, input tokens, true output tokens, max_tokens)
fn llm_requests() -> impl Strategy<Value = Vec<(u64, u64, u64, u64)>> {
    prop::collection::vec((0u64..200_000_000, 1u64..400, 0u64..600, 1u64..600), 1..200)
}

fn token_limiter(acc: Accounting, clock: &ManualClock) -> TokenLimiter<&ManualClock> {
    let policy = TokenPolicy::new(
        RateLimitConfig::per_second(2_000).unwrap(),
        RateLimitConfig::per_second(1_000).unwrap(),
        acc,
    )
    .model("m", ModelPolicy::new(1, 2, 600, 100));
    TokenLimiter::new(policy, clock)
}

proptest! {

    /// Reserving the maximum never lets a tenant's output budget go below zero, and
    /// no balance ever exceeds a full bucket.
    #[test]
    fn reserve_max_never_overspends(reqs in llm_requests()) {
        let clock = ManualClock::new();
        let l = token_limiter(Accounting::ReserveMax, &clock);
        for (gap, input, output, max) in reqs {
            clock.advance(Duration::from_nanos(gap));
            let d = l.admit(&TokenRequest::new("t", "m", input).max_output(max)).unwrap();
            if let Some(ticket) = d.ticket {
                // A model never writes more than max_tokens.
                let out = output.min(ticket.max_output());
                l.complete(ticket, out);
            }
            let b = l.balance("t");
            prop_assert!(b.output >= 0, "output balance {} < 0", b.output);
            prop_assert!(b.output <= 1_000 && b.input <= 2_000);
        }
    }

    /// Admit-then-reconcile and quantile reservation charge exactly what was used: after every request
    /// completes, the output units charged equal the true output times the weight.
    #[test]
    fn reconcile_charges_the_true_count(
        reqs in llm_requests(),
        acc in prop::sample::select(vec![
            Accounting::AdmitThenReconcile,
            Accounting::ReserveQuantile { per_mille: 500 },
            Accounting::ReserveQuantile { per_mille: 900 },
            Accounting::ReserveQuantile { per_mille: 999 },
        ]),
    ) {
        let clock = ManualClock::new();
        let l = token_limiter(acc, &clock);
        for (gap, input, output, max) in reqs {
            clock.advance(Duration::from_nanos(gap % 1_000));
            let before = l.balance("t").output;
            let d = l.admit(&TokenRequest::new("t", "m", input).max_output(max)).unwrap();
            if let Some(ticket) = d.ticket {
                let out = output.min(ticket.max_output());
                l.complete(ticket, out);
                // No time passed between admit and complete, so refill is at most
                // the refill of the gap before admit (already in `before`).
                let after = l.balance("t").output;
                prop_assert_eq!(before - after, (2 * out) as i64);
            }
        }
    }
}

/// Many threads admitting and completing for one tenant: every unit charged is
/// accounted for. With the clock frozen there is no refill, so the final output
/// balance is exactly the full bucket minus the true output of every admitted request.
#[test]
fn concurrent_reconcile_conserves_units() {
    use std::sync::atomic::{AtomicU64, Ordering};
    let clock = Arc::new(ManualClock::new());
    let policy = TokenPolicy::new(
        RateLimitConfig::per_second(1_000_000).unwrap(),
        RateLimitConfig::per_second(200_000).unwrap(),
        Accounting::AdmitThenReconcile,
    )
    .model("m", ModelPolicy::new(1, 1, 600, 50));
    let limiter = Arc::new(TokenLimiter::new(policy, Arc::clone(&clock)));
    let used = Arc::new(AtomicU64::new(0));
    let threads: Vec<_> = (0..8u64)
        .map(|t| {
            let (limiter, used) = (Arc::clone(&limiter), Arc::clone(&used));
            std::thread::spawn(move || {
                for i in 0..2_000u64 {
                    let d = limiter
                        .admit(&TokenRequest::new("t", "m", 1).max_output(600))
                        .unwrap();
                    if let Some(ticket) = d.ticket {
                        let out = (t * 31 + i * 17) % 120;
                        limiter.complete(ticket, out);
                        used.fetch_add(out, Ordering::Relaxed);
                    }
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let b = limiter.balance("t");
    assert_eq!(b.output, 200_000 - used.load(Ordering::Relaxed) as i64);
}
