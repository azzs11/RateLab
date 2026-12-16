//! The coordination strategies driven by a minimal synchronous loop inside the crate
//! (no simulator): every message is handled by the store at once, which is a cluster
//! with zero network delay. The simulator (`crates/sim`) adds delay, jitter, outages,
//! partitions and crashes on top of the same state machines.

use ratelab::strategies::{CoordinationStrategy, Message, Outbox, Store, Strategy};
use ratelab::{Algorithm, Cost, FailurePolicy, ManualClock, Nanos, RateLimitConfig, RateLimiter};
use std::sync::Arc;
use std::time::Duration;

/// Delivers `out`'s messages to the store and the replies back, until quiet.
fn settle(node: &mut dyn CoordinationStrategy, store: &mut Store, now: Nanos, out: &mut Outbox) {
    let mut queue: Vec<Message> = std::mem::take(&mut out.messages);
    while let Some(m) = queue.pop() {
        let reply = store.handle(now, &m.key, &m.op);
        let mut more = Outbox::default();
        node.on_reply(now, m.id, reply, &mut more);
        out.decisions.append(&mut more.decisions);
        queue.append(&mut more.messages);
    }
}

fn config() -> RateLimitConfig {
    RateLimitConfig::per_second(50).unwrap()
}

#[test]
fn names_and_builders_agree() {
    for s in Strategy::defaults(config(), 3) {
        let node = s.build(config(), 3, FailurePolicy::FailClosed);
        assert_eq!(node.name(), s.name());
    }
    let skewed = Strategy::CentralExact { node_clock: true };
    assert_eq!(skewed.name(), "central_exact_node_clock");
    assert_eq!(
        skewed.build(config(), 1, FailurePolicy::FailOpen).name(),
        skewed.name()
    );
    // Defaults never produce a zero-sized lease, even for huge clusters.
    let tiny = RateLimitConfig::per_second(1).unwrap();
    match Strategy::defaults(tiny, 1_000)[3] {
        Strategy::FixedLeasing { chunk, .. } => assert_eq!(chunk, 1),
        other => panic!("unexpected {other:?}"),
    }
    assert!(matches!(
        Strategy::defaults(config(), 0)[1],
        Strategy::LocalSplit
    ));
}

/// On one node with no delay, every strategy that takes tokens from the store makes
/// the decisions of one exact token bucket, and none admits more than it.
#[test]
fn one_node_without_delay_never_beats_the_bucket() {
    let clock = Arc::new(ManualClock::new());
    let bucket = Algorithm::TokenBucket.build(config(), Arc::clone(&clock));
    let mut store_admitted = Vec::new();
    for s in Strategy::defaults(config(), 1) {
        let mut node = s.build(config(), 1, FailurePolicy::FailClosed);
        let mut store = Store::new(config());
        let mut admitted = 0u64;
        let mut next_tick = Nanos::ZERO;
        for i in 0..3_000u64 {
            let now = Nanos(i * 5_000_000); // 200 requests/s against 50/s
            if let Some(every) = node.tick_every() {
                while next_tick <= now {
                    let mut out = Outbox::default();
                    node.on_tick(next_tick, &mut out);
                    settle(node.as_mut(), &mut store, next_tick, &mut out);
                    next_tick = next_tick.saturating_add(every);
                }
            }
            let mut out = Outbox::default();
            node.on_request(now, i, "k", Cost::ONE, &mut out);
            settle(node.as_mut(), &mut store, now, &mut out);
            assert_eq!(
                out.decisions.len(),
                1,
                "{}: one decision per request",
                s.name()
            );
            admitted += u64::from(out.decisions[0].1.allowed);
            let _ = node.local_tokens(now);
        }
        store_admitted.push((s.name(), admitted));
    }
    let mut ideal = 0u64;
    for i in 0..3_000u64 {
        clock.set(Nanos(i * 5_000_000));
        ideal += u64::from(bucket.check("k", Cost::ONE).allowed);
    }
    for (name, admitted) in store_admitted {
        // Async sync may overshoot between syncs; the others never do.
        if name == "async_sync" {
            assert!(admitted <= ideal + 50, "{name}: {admitted} vs {ideal}");
        } else {
            assert!(admitted <= ideal, "{name}: {admitted} vs ideal {ideal}");
            assert!(
                admitted * 10 >= ideal * 9,
                "{name}: {admitted} vs ideal {ideal}"
            );
        }
    }
}

#[test]
fn local_split_holds_its_share_and_ignores_the_store() {
    let mut node = Strategy::LocalSplit.build(config(), 5, FailurePolicy::FailOpen);
    let mut out = Outbox::default();
    assert_eq!(node.tick_every(), None);
    for i in 0..20 {
        node.on_request(Nanos::ZERO, i, "k", Cost::ONE, &mut out);
    }
    assert_eq!(out.decisions.iter().filter(|(_, d)| d.allowed).count(), 10);
    assert!(out.messages.is_empty());
    assert_eq!(node.local_tokens(Nanos::ZERO), 0);
    // After a full window the share is back.
    assert_eq!(node.local_tokens(Nanos(1_000_000_000)), 10);
    // Replies and failures are no-ops for a node that never asks.
    let mut quiet = Outbox::default();
    node.on_failure(Nanos::ZERO, 7, &mut quiet);
    node.on_tick(Nanos::ZERO, &mut quiet);
    assert!(quiet.decisions.is_empty() && quiet.messages.is_empty());
}

#[test]
fn failure_policy_decides_when_the_store_is_unreachable() {
    for (policy, want) in [
        (FailurePolicy::FailOpen, true),
        (FailurePolicy::FailClosed, false),
    ] {
        let mut node = Strategy::CentralExact { node_clock: false }.build(config(), 2, policy);
        let mut out = Outbox::default();
        node.on_request(Nanos::ZERO, 1, "k", Cost::ONE, &mut out);
        assert!(out.decisions.is_empty(), "central waits for the store");
        let id = out.messages[0].id;
        let mut after = Outbox::default();
        node.on_failure(Nanos(1), id, &mut after);
        assert_eq!(after.decisions.len(), 1);
        assert_eq!(after.decisions[0].1.allowed, want);
    }
}

#[test]
fn async_sync_ticks_at_its_interval() {
    let s = Strategy::AsyncSync {
        interval: Duration::from_millis(10),
    };
    let node = s.build(config(), 2, FailurePolicy::FailOpen);
    assert_eq!(node.tick_every(), Some(Duration::from_millis(10)));
}
