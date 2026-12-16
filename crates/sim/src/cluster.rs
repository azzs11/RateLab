//! A deterministic discrete-event simulation of N nodes sharing one store.
//!
//! Every node runs a [`CoordinationStrategy`]; they exchange messages with a
//! [`Store`] over a simulated network. Everything is driven by one event queue ordered
//! by `(time, sequence number)`, and the only randomness (network jitter) comes from a
//! seeded [`SplitMix64`], so a run is reproducible bit for bit.
//!
//! - **Delay:** each message takes `one_way_delay` plus uniform jitter in `0..jitter`.
//! - **Timeouts:** a node gives up on a message after `timeout`; if the reply would be
//!   later, the store has still applied the operation (as with a real Redis).
//! - **Outage:** messages that would reach the store during `outage` are lost.
//! - **Partition:** messages to or from the nodes of a [`Partition`] are lost while it
//!   lasts; the other nodes still reach the store.
//! - **Crash:** a crashed node loses all its state (leased tokens, unsent counts,
//!   requests waiting for the store, which fail). Its traffic fails over to the next
//!   live node, as a load balancer would; on restart it starts with a fresh strategy.
//!   Replies and timeouts meant for the dead incarnation are dropped, but operations
//!   it already sent are still applied by the store (a granted lease is simply lost).
//! - **Clock skew:** node `i` reads `store time + skew[i]`. The store keeps its own
//!   clock, like Redis `TIME`.
//!
//! ```
//! use ratelab::strategies::Strategy;
//! use ratelab::{Cost, FailurePolicy, Nanos, RateLimitConfig};
//! use sim::cluster::{ClusterArrival, ClusterConfig, run_cluster};
//! use sim::Arrival;
//!
//! let config = RateLimitConfig::per_second(2)?;
//! let arrivals: Vec<ClusterArrival> = (0..3)
//!     .map(|i| ClusterArrival {
//!         arrival: Arrival { at: Nanos(i), key: 0, cost: Cost::ONE },
//!         node: i as usize % 2,
//!     })
//!     .collect();
//! let run = run_cluster(
//!     Strategy::CentralExact { node_clock: false },
//!     config,
//!     FailurePolicy::FailClosed,
//!     &ClusterConfig::new(2),
//!     &arrivals,
//! );
//! let allowed: Vec<bool> = run.outcomes.iter().map(|o| o.decision.allowed).collect();
//! assert_eq!(allowed, [true, true, false]); // one shared limit of 2
//! assert_eq!(run.store_ops, 3);
//! # Ok::<(), ratelab::ConfigError>(())
//! ```

use crate::{Arrival, SplitMix64};
use ratelab::strategies::{
    CoordinationStrategy, Message, MessageId, Outbox, Store, StoreOp, StoreReply, Strategy,
};
use ratelab::{Decision, FailurePolicy, Nanos, RateLimitConfig};
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::time::Duration;

/// Some nodes cut off from the store for a while.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Partition {
    /// The nodes on the far side.
    pub nodes: Vec<usize>,
    /// Start (simulation time).
    pub from: Nanos,
    /// End (simulation time, exclusive).
    pub to: Nanos,
}

/// A node that crashes and possibly restarts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crash {
    /// The node.
    pub node: usize,
    /// When it crashes (simulation time).
    pub at: Nanos,
    /// When it comes back with empty state, if it does.
    pub restart: Option<Nanos>,
}

/// Network and failure settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterConfig {
    /// Nodes.
    pub nodes: usize,
    /// Fixed one-way delay between a node and the store.
    pub one_way_delay: Duration,
    /// Extra one-way delay, uniform in `0..jitter`.
    pub jitter: Duration,
    /// How long a node waits for a reply.
    pub timeout: Duration,
    /// Clock offset of each node in nanoseconds (missing entries are 0).
    pub skew_ns: Vec<i64>,
    /// While the store is unreachable, as `(start, end)` in simulation time.
    pub outage: Option<(Nanos, Nanos)>,
    /// Network partitions between some nodes and the store.
    pub partitions: Vec<Partition>,
    /// Node crashes.
    pub crashes: Vec<Crash>,
    /// Seed for the jitter.
    pub seed: u64,
    /// Keep a log of every message to the store (for visualisation).
    pub record_messages: bool,
    /// Sample every node's locally held tokens this often (for visualisation).
    pub sample_every: Option<Duration>,
}

impl ClusterConfig {
    /// `nodes` nodes with no delay, no skew and no outage, and a 100 ms timeout.
    pub fn new(nodes: usize) -> Self {
        Self {
            nodes: nodes.max(1),
            one_way_delay: Duration::ZERO,
            jitter: Duration::ZERO,
            timeout: Duration::from_millis(100),
            skew_ns: Vec::new(),
            outage: None,
            partitions: Vec::new(),
            crashes: Vec::new(),
            seed: 0,
            record_messages: false,
            sample_every: None,
        }
    }
}

/// A request and the node it is sent to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClusterArrival {
    /// The request (its time is simulation time).
    pub arrival: Arrival,
    /// Index of the node that receives it.
    pub node: usize,
}

/// What happened to one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    /// The request.
    pub arrival: Arrival,
    /// The node that decided it.
    pub node: usize,
    /// When it was decided (simulation time).
    pub decided_at: Nanos,
    /// The decision.
    pub decision: Decision,
}

impl Outcome {
    /// Time the request waited for its decision.
    pub fn latency(&self) -> Duration {
        self.decided_at.saturating_since(self.arrival.at)
    }
}

/// One message from a node to the store, when [`ClusterConfig::record_messages`] is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageRecord {
    /// When the node sent it (simulation time).
    pub sent_at: Nanos,
    /// The node that sent it.
    pub node: usize,
    /// What it asked for.
    pub op: StoreOp,
    /// When the store applied it and what it answered; `None` if it was lost.
    pub handled: Option<(Nanos, StoreReply)>,
}

/// Every node's locally held tokens at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeSample {
    /// Simulation time.
    pub at: Nanos,
    /// [`CoordinationStrategy::local_tokens`] of each node.
    pub tokens: Vec<u64>,
}

/// Everything one run produced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClusterRun {
    /// One entry per decided request, in arrival order.
    pub outcomes: Vec<Outcome>,
    /// Requests that never got a decision (a strategy bug; always 0 for the built-in ones).
    pub undecided: usize,
    /// Messages nodes sent towards the store.
    pub messages_sent: u64,
    /// Operations the store applied.
    pub store_ops: u64,
    /// Messages that timed out.
    pub timeouts: u64,
    /// Every message, if recorded.
    pub messages: Vec<MessageRecord>,
    /// Held tokens over time, if sampled.
    pub samples: Vec<NodeSample>,
    /// Tokens held locally by nodes at the moment they crashed (lost with them).
    pub tokens_lost_in_crashes: u64,
    /// Requests that were waiting at a node when it crashed (they fail: denied, with
    /// no `retry_after`).
    pub failed_in_crashes: u64,
    /// Requests sent to a dead node and decided by another one instead.
    pub failed_over: u64,
}

#[derive(Debug)]
enum Event {
    Arrive(usize),
    AtStore {
        node: usize,
        life: u32,
        msg: Message,
        sent: u64,
        record: Option<usize>,
    },
    AtNode {
        node: usize,
        life: u32,
        id: MessageId,
        reply: StoreReply,
    },
    Timeout {
        node: usize,
        life: u32,
        id: MessageId,
    },
    Tick {
        node: usize,
        life: u32,
    },
    Sample,
    Crash(usize),
    Restart(usize),
}

#[derive(Debug)]
struct Queued {
    at: u64,
    seq: u64,
    event: Event,
}

impl PartialEq for Queued {
    fn eq(&self, other: &Self) -> bool {
        (self.at, self.seq) == (other.at, other.seq)
    }
}
impl Eq for Queued {}
impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Queued {
    // Reversed: BinaryHeap is a max-heap and we want the earliest event first.
    fn cmp(&self, other: &Self) -> Ordering {
        (other.at, other.seq).cmp(&(self.at, self.seq))
    }
}

/// Simulation time is offset so that negative clock skew never reads before zero.
const EPOCH: u64 = 1_000_000_000_000;

struct Sim<'a> {
    cfg: &'a ClusterConfig,
    queue: BinaryHeap<Queued>,
    seq: u64,
    rng: SplitMix64,
    store: Store,
    nodes: Vec<Box<dyn CoordinationStrategy>>,
    /// Incarnation of each node; bumped on crash so stale events are dropped.
    life: Vec<u32>,
    up: Vec<bool>,
    /// Node each request was handed to.
    routed: Vec<usize>,
    strategy: Strategy,
    config: RateLimitConfig,
    policy: FailurePolicy,
    tokens_lost: u64,
    failed_in_crashes: u64,
    failed_over: u64,
    arrivals: &'a [ClusterArrival],
    outcomes: Vec<Option<Outcome>>,
    messages_sent: u64,
    timeouts: u64,
    out: Outbox,
    log: Vec<MessageRecord>,
    samples: Vec<NodeSample>,
}

impl Sim<'_> {
    fn push(&mut self, at: u64, event: Event) {
        self.seq += 1;
        self.queue.push(Queued {
            at,
            seq: self.seq,
            event,
        });
    }

    fn node_time(&self, node: usize, t: u64) -> Nanos {
        let skew = self.cfg.skew_ns.get(node).copied().unwrap_or(0);
        Nanos(EPOCH.saturating_add_signed(skew).saturating_add(t))
    }

    fn delay(&mut self) -> u64 {
        let base = Nanos::from_duration(self.cfg.one_way_delay).0;
        let jitter = Nanos::from_duration(self.cfg.jitter).0;
        base + self.rng.below(jitter)
    }

    fn in_outage(&self, t: u64) -> bool {
        self.cfg
            .outage
            .is_some_and(|(start, end)| (start.0..end.0).contains(&t))
    }

    fn partitioned(&self, node: usize, t: u64) -> bool {
        self.cfg
            .partitions
            .iter()
            .any(|p| p.nodes.contains(&node) && (p.from.0..p.to.0).contains(&t))
    }

    /// `node` if it is up, else the next live node; `None` if all are down.
    fn live(&self, node: usize) -> Option<usize> {
        let n = self.nodes.len();
        (0..n).map(|i| (node + i) % n).find(|&i| self.up[i])
    }

    fn schedule_tick(&mut self, node: usize, from: u64, tick_until: u64) {
        if let Some(every) = self.nodes[node].tick_every() {
            let next = from + Nanos::from_duration(every).0.max(1);
            if next <= tick_until {
                let life = self.life[node];
                self.push(next, Event::Tick { node, life });
            }
        }
    }

    fn decide(&mut self, index: usize, node: usize, now: u64, decision: Decision) {
        if let Some(slot) = self.outcomes.get_mut(index)
            && slot.is_none()
            && let Some(a) = self.arrivals.get(index)
        {
            *slot = Some(Outcome {
                arrival: a.arrival,
                node,
                decided_at: Nanos(now),
                decision,
            });
        }
    }

    /// Records decisions and sends messages from the outbox.
    fn flush(&mut self, node: usize, now: u64) {
        let mut out = std::mem::take(&mut self.out);
        for (id, decision) in out.decisions.drain(..) {
            self.decide(id as usize, node, now, decision);
        }
        let life = self.life[node];
        for msg in out.messages.drain(..) {
            self.messages_sent += 1;
            let record = self.cfg.record_messages.then(|| {
                self.log.push(MessageRecord {
                    sent_at: Nanos(now),
                    node,
                    op: msg.op,
                    handled: None,
                });
                self.log.len() - 1
            });
            let arrive = now + self.delay();
            self.push(
                arrive,
                Event::AtStore {
                    node,
                    life,
                    msg,
                    sent: now,
                    record,
                },
            );
        }
        self.out = out;
    }

    fn step(&mut self, q: Queued, tick_until: u64) {
        let now = q.at;
        match q.event {
            Event::Arrive(i) => {
                let Some(a) = self.arrivals.get(i).copied() else {
                    return;
                };
                let wanted = a.node.min(self.nodes.len() - 1);
                let Some(node) = self.live(wanted) else {
                    // Every node is down: the request fails.
                    self.failed_in_crashes += 1;
                    self.decide(
                        i,
                        wanted,
                        now,
                        Decision::deny(ratelab::Tokens(0), Duration::ZERO, None),
                    );
                    return;
                };
                if node != wanted {
                    self.failed_over += 1;
                }
                self.routed[i] = node;
                let t = self.node_time(node, now);
                let key = format!("k{}", a.arrival.key);
                self.nodes[node].on_request(t, i as u64, &key, a.arrival.cost, &mut self.out);
                self.flush(node, now);
            }
            Event::AtStore {
                node,
                life,
                msg,
                sent,
                record,
            } => {
                let timeout_at = sent + Nanos::from_duration(self.cfg.timeout).0;
                if self.in_outage(now) || self.partitioned(node, now) {
                    let id = msg.id;
                    self.push(timeout_at, Event::Timeout { node, life, id });
                    return;
                }
                let reply = self.store.handle(Nanos(EPOCH + now), &msg.key, &msg.op);
                if let Some(entry) = record.and_then(|i| self.log.get_mut(i)) {
                    entry.handled = Some((Nanos(now), reply));
                }
                let back = now + self.delay();
                if back > timeout_at || self.partitioned(node, back) {
                    let id = msg.id;
                    self.push(timeout_at, Event::Timeout { node, life, id });
                } else {
                    self.push(
                        back,
                        Event::AtNode {
                            node,
                            life,
                            id: msg.id,
                            reply,
                        },
                    );
                }
            }
            Event::AtNode {
                node,
                life,
                id,
                reply,
            } => {
                if life != self.life[node] {
                    return;
                }
                let t = self.node_time(node, now);
                self.nodes[node].on_reply(t, id, reply, &mut self.out);
                self.flush(node, now);
            }
            Event::Timeout { node, life, id } => {
                self.timeouts += 1;
                if life != self.life[node] {
                    return;
                }
                let t = self.node_time(node, now);
                self.nodes[node].on_failure(t, id, &mut self.out);
                self.flush(node, now);
            }
            Event::Sample => {
                let tokens = (0..self.nodes.len())
                    .map(|n| self.nodes[n].local_tokens(self.node_time(n, now)))
                    .collect();
                self.samples.push(NodeSample {
                    at: Nanos(now),
                    tokens,
                });
                if let Some(every) = self.cfg.sample_every {
                    let next = now + Nanos::from_duration(every).0.max(1);
                    if next <= tick_until {
                        self.push(next, Event::Sample);
                    }
                }
            }
            Event::Tick { node, life } => {
                if life != self.life[node] {
                    return;
                }
                let t = self.node_time(node, now);
                self.nodes[node].on_tick(t, &mut self.out);
                self.flush(node, now);
                self.schedule_tick(node, now, tick_until);
            }
            Event::Crash(node) => {
                if !self.up[node] {
                    return;
                }
                let t = self.node_time(node, now);
                self.tokens_lost += self.nodes[node].local_tokens(t);
                self.up[node] = false;
                self.life[node] += 1;
                // Requests waiting at this node fail.
                for i in 0..self.outcomes.len() {
                    if self.routed[i] == node
                        && self.outcomes[i].is_none()
                        && self.arrivals[i].arrival.at.0 <= now
                    {
                        self.failed_in_crashes += 1;
                        let deny = Decision::deny(ratelab::Tokens(0), Duration::ZERO, None);
                        self.decide(i, node, now, deny);
                    }
                }
            }
            Event::Restart(node) => {
                if self.up[node] {
                    return;
                }
                self.nodes[node] =
                    self.strategy
                        .build(self.config, self.nodes.len() as u64, self.policy);
                self.up[node] = true;
                self.schedule_tick(node, now, tick_until);
            }
        }
    }
}

/// Runs `arrivals` (sorted by time) through `nodes` instances of `strategy`.
///
/// Ticks continue for one window after the last arrival so that pending work
/// (syncs, returns) completes.
pub fn run_cluster(
    strategy: Strategy,
    config: RateLimitConfig,
    policy: FailurePolicy,
    cluster: &ClusterConfig,
    arrivals: &[ClusterArrival],
) -> ClusterRun {
    let n = cluster.nodes.max(1);
    let mut sim = Sim {
        cfg: cluster,
        queue: BinaryHeap::with_capacity(arrivals.len() * 2),
        seq: 0,
        rng: SplitMix64::new(cluster.seed),
        store: Store::new(config),
        nodes: (0..n)
            .map(|_| strategy.build(config, n as u64, policy))
            .collect(),
        life: vec![0; n],
        up: vec![true; n],
        routed: arrivals.iter().map(|a| a.node.min(n - 1)).collect(),
        strategy,
        config,
        policy,
        tokens_lost: 0,
        failed_in_crashes: 0,
        failed_over: 0,
        arrivals,
        outcomes: vec![None; arrivals.len()],
        messages_sent: 0,
        timeouts: 0,
        out: Outbox::default(),
        log: Vec::new(),
        samples: Vec::new(),
    };
    for (i, a) in arrivals.iter().enumerate() {
        sim.push(a.arrival.at.0, Event::Arrive(i));
    }
    let last = arrivals.last().map_or(0, |a| a.arrival.at.0);
    let tick_until = last.saturating_add(config.window_nanos());
    if cluster.sample_every.is_some() {
        sim.push(0, Event::Sample);
    }
    for node in 0..n {
        sim.schedule_tick(node, 0, tick_until);
    }
    for c in &cluster.crashes {
        if c.node < n {
            sim.push(c.at.0, Event::Crash(c.node));
            if let Some(r) = c.restart {
                sim.push(r.0.max(c.at.0), Event::Restart(c.node));
            }
        }
    }
    while let Some(q) = sim.queue.pop() {
        sim.step(q, tick_until);
    }
    let undecided = sim.outcomes.iter().filter(|o| o.is_none()).count();
    ClusterRun {
        outcomes: sim.outcomes.into_iter().flatten().collect(),
        undecided,
        messages_sent: sim.messages_sent,
        store_ops: sim.store.ops(),
        timeouts: sim.timeouts,
        messages: sim.log,
        samples: sim.samples,
        tokens_lost_in_crashes: sim.tokens_lost,
        failed_in_crashes: sim.failed_in_crashes,
        failed_over: sim.failed_over,
    }
}

/// Assigns each arrival a node: uniformly, or with `hot_pct` % going to node 0 and the
/// rest spread evenly over the others. Deterministic for a seed.
///
/// ```
/// use std::time::Duration;
///
/// let a = sim::poisson(1, Duration::from_secs(1), Duration::from_millis(1), 2);
/// let placed = sim::cluster::place(&a, 4, Some(80), 9);
/// let on_0 = placed.iter().filter(|p| p.node == 0).count() as f64 / placed.len() as f64;
/// assert!((0.75..0.85).contains(&on_0));
/// ```
pub fn place(
    arrivals: &[Arrival],
    nodes: usize,
    hot_pct: Option<u64>,
    seed: u64,
) -> Vec<ClusterArrival> {
    let nodes = nodes.max(1);
    let mut rng = SplitMix64::new(seed ^ 0x9E37_79B9);
    arrivals
        .iter()
        .map(|&arrival| {
            let node = match hot_pct {
                Some(p) if nodes > 1 => {
                    if rng.below(100) < p {
                        0
                    } else {
                        1 + rng.below(nodes as u64 - 1) as usize
                    }
                }
                _ => rng.below(nodes as u64) as usize,
            };
            ClusterArrival { arrival, node }
        })
        .collect()
}
