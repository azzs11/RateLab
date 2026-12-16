//! Property-based tests of the coordination strategies: random cluster sizes, network
//! delays, jitter, clock skew, outages, partitions, crashes and traffic skew, with shrinking. The global
//! budget must hold whatever the network does.

use proptest::prelude::*;
use proptest::strategy::Strategy as _;
use ratelab::strategies::Strategy;
use ratelab::{FailurePolicy, Nanos, RateLimitConfig};
use sim::cluster::{ClusterConfig, Crash, Partition, place, run_cluster};
use std::time::Duration;

const SECS: u64 = 3;
const KEYS: u32 = 3;
const LIMIT: u64 = 100;

#[derive(Debug, Clone)]
struct Net {
    nodes: usize,
    delay_us: u64,
    jitter_us: u64,
    timeout_ms: u64,
    skew_ms: Vec<i64>,
    outage: Option<(u64, u64)>,
    hot: Option<u64>,
    /// (node, from ms, length ms)
    partition: Option<(usize, u64, u64)>,
    /// (node, at ms, down for ms)
    crash: Option<(usize, u64, Option<u64>)>,
    seed: u64,
}

fn net() -> impl proptest::strategy::Strategy<Value = Net> {
    (
        1usize..=8,
        0u64..3_000,
        0u64..3_000,
        1u64..200,
        prop::collection::vec(-50i64..50, 0..8),
        prop::option::of((0u64..SECS * 1_000, 1u64..1_500)),
        prop::option::of(50u64..100),
        prop::option::of((0usize..8, 0u64..SECS * 1_000, 1u64..1_500)),
        prop::option::of((0usize..8, 0u64..SECS * 1_000, prop::option::of(1u64..1_500))),
        any::<u64>(),
    )
        .prop_map(
            |(
                nodes,
                delay_us,
                jitter_us,
                timeout_ms,
                skew_ms,
                outage,
                hot,
                partition,
                crash,
                seed,
            )| {
                Net {
                    nodes,
                    delay_us,
                    jitter_us,
                    timeout_ms,
                    skew_ms,
                    outage,
                    hot,
                    partition,
                    crash,
                    seed,
                }
            },
        )
}

fn config(n: &Net) -> ClusterConfig {
    let mut c = ClusterConfig::new(n.nodes);
    c.one_way_delay = Duration::from_micros(n.delay_us);
    c.jitter = Duration::from_micros(n.jitter_us);
    c.timeout = Duration::from_millis(n.timeout_ms);
    c.skew_ns = n.skew_ms.iter().map(|ms| ms * 1_000_000).collect();
    c.outage = n.outage.map(|(start, len)| {
        let ms = 1_000_000;
        (Nanos(start * ms), Nanos((start + len) * ms))
    });
    let ms = 1_000_000;
    if let Some((node, from, len)) = n.partition {
        c.partitions = vec![Partition {
            nodes: vec![node % n.nodes],
            from: Nanos(from * ms),
            to: Nanos((from + len) * ms),
        }];
    }
    if let Some((node, at, down)) = n.crash {
        c.crashes = vec![Crash {
            node: node % n.nodes,
            at: Nanos(at * ms),
            restart: down.map(|d| Nanos((at + d) * ms)),
        }];
    }
    c.seed = n.seed;
    c
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

    /// Every request is decided exactly once, and strategies that take tokens from the
    /// store (central exact, fixed and adaptive leasing) never admit more than the
    /// store's bucket can hand out: per key, a full bucket plus the refill over the run
    /// and the trailing timeout.
    #[test]
    fn the_global_budget_holds_on_any_network(n in net()) {
        let limit = RateLimitConfig::per_second(LIMIT).unwrap();
        let arrivals = sim::poisson(
            n.seed,
            Duration::from_secs(SECS),
            Duration::from_micros(1_500),
            KEYS,
        );
        let a = place(&arrivals, n.nodes, n.hot, n.seed);
        let c = config(&n);
        // Refill continues while late replies drain: bound the run by its last
        // decision time, rounded up to whole seconds, plus one.
        for s in Strategy::defaults(limit, n.nodes as u64) {
            let r = run_cluster(s, limit, FailurePolicy::FailClosed, &c, &a);
            prop_assert_eq!(r.outcomes.len(), a.len(), "{}: decided count", s.name());
            let end_ns = r.outcomes.iter().map(|o| o.decided_at.0).max().unwrap_or(0);
            let secs = end_ns.div_ceil(1_000_000_000) + 1;
            let budget = KEYS as u64 * (LIMIT + LIMIT * secs);
            let admitted: u64 = r
                .outcomes
                .iter()
                .filter(|o| o.decision.allowed)
                .map(|o| o.arrival.cost.0)
                .sum();
            if matches!(
                s,
                Strategy::CentralExact { .. }
                    | Strategy::FixedLeasing { .. }
                    | Strategy::AdaptiveLeasing(_)
            ) {
                prop_assert!(
                    admitted <= budget,
                    "{} admitted {admitted} > budget {budget}",
                    s.name()
                );
            }
        }
    }
}
