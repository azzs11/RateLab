//! Output-token budgets shared by N gateway nodes, when the true cost of a request is
//! known only after its answer has streamed back.
//!
//! The single-node problem is in [`crate::tokens`]; here the same per-tenant output
//! budget is enforced by several nodes at once, which is the counter-synchronisation
//! problem multi-replica LLM fairness work leaves open (Sheng et al., *Fairness in
//! Serving Large Language Models*, OSDI 2024, future work). Every node estimates
//! answers with its own [`Estimator`] (learned from the answers it served) and charges
//! what the [`Accounting`] says; the strategies differ in where the budget lives:
//!
//! - [`TokenStrategy::Central`]: every admission is a round trip to the store, which
//!   holds the bucket; the reconciliation at the end is a one-way adjustment.
//! - [`TokenStrategy::LocalSplit`]: each node owns `1/N` of every tenant's budget and
//!   never talks to the store.
//! - [`TokenStrategy::Leasing`]: a node borrows chunks of a tenant's budget and spends
//!   them locally. Reconciliation is applied to the local pool, which may go negative
//!   (local debt): the next lease must first cover it. An idle pool is returned.
//! - [`TokenStrategy::AsyncSync`]: nodes decide against the last remainder the store
//!   reported, and report what they spent (reconciliations included) every interval.
//!
//! Only the output budget is modelled: input tokens are known on arrival, which makes
//! them an ordinary distributed limit, already measured in [`crate::cluster`].
//! Messages take a fixed one-way delay plus seeded jitter and are never lost.
//!
//! ```
//! use ratelab::tokens::{Accounting, ModelPolicy, TokenPolicy};
//! use ratelab::RateLimitConfig;
//! use sim::token_cluster::{run, TokenClusterConfig, TokenStrategy};
//! use sim::tokens::{synthetic, Streaming, SynthModel};
//! use std::time::Duration;
//!
//! let models = [SynthModel { share_pct: 100, input_mean: 300, output_mean: 150, max_output: 1_000 }];
//! let reqs = synthetic(1, Duration::from_secs(60), 3, 3, &models);
//! let policy = TokenPolicy::new(
//!     RateLimitConfig::per_minute(u64::MAX / 4)?,
//!     RateLimitConfig::per_minute(6_000)?,
//!     Accounting::AdmitThenReconcile,
//! )
//! .model("m", ModelPolicy::new(1, 1, 1_000, 150));
//! let stream = Streaming { first_token: Duration::from_millis(200), per_token: Duration::from_millis(20) };
//! let nodes: Vec<usize> = (0..reqs.len()).map(|i| i % 3).collect();
//! let c = TokenClusterConfig::new(3);
//! let r = run(TokenStrategy::Central, &policy, &["m"], &reqs, &nodes, stream, &c);
//! assert_eq!(r.run.outcomes.len(), reqs.len());
//! assert!(r.store_ops >= r.run.outcomes.iter().filter(|o| o.admitted).count() as u64);
//! # Ok::<(), ratelab::ConfigError>(())
//! ```

use crate::SplitMix64;
use crate::tokens::{LlmRequest, Outcome, Streaming, TokenRun};
use ratelab::Nanos;
use ratelab::tokens::{Accounting, Estimator, TokenPolicy};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::time::Duration;

/// How the nodes share each tenant's output budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenStrategy {
    /// The store decides every admission.
    Central,
    /// Each node owns `1/N` of the budget.
    LocalSplit,
    /// Nodes borrow chunks of `chunk_per_mille`/1000 of the window's limit.
    Leasing {
        /// Chunk size in thousandths of the limit.
        chunk_per_mille: u64,
    },
    /// Nodes decide locally and report spending every `interval`.
    AsyncSync {
        /// How often each node reports.
        interval: Duration,
    },
}

impl TokenStrategy {
    /// The strategies and settings the benchmark uses: leases of 5% and 25% of the
    /// limit, reports every 100 ms and every second.
    pub const DEFAULTS: [TokenStrategy; 6] = [
        Self::Central,
        Self::LocalSplit,
        Self::Leasing {
            chunk_per_mille: 50,
        },
        Self::Leasing {
            chunk_per_mille: 250,
        },
        Self::AsyncSync {
            interval: Duration::from_millis(100),
        },
        Self::AsyncSync {
            interval: Duration::from_secs(1),
        },
    ];

    /// `central`, `local_split`, `leasing` or `async_sync`.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Central => "central",
            Self::LocalSplit => "local_split",
            Self::Leasing { .. } => "leasing",
            Self::AsyncSync { .. } => "async_sync",
        }
    }

    /// The name with its setting: `leasing_5pct`, `async_sync_100ms`.
    ///
    /// ```
    /// use sim::token_cluster::TokenStrategy;
    /// assert_eq!(TokenStrategy::DEFAULTS[3].label(), "leasing_25pct");
    /// assert_eq!(TokenStrategy::DEFAULTS[5].label(), "async_sync_1000ms");
    /// ```
    pub fn label(&self) -> String {
        match self {
            Self::Leasing { chunk_per_mille } => {
                format!("leasing_{}pct", chunk_per_mille / 10)
            }
            Self::AsyncSync { interval } => format!("async_sync_{}ms", interval.as_millis()),
            other => other.name().to_owned(),
        }
    }
}

/// The network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenClusterConfig {
    /// Nodes.
    pub nodes: usize,
    /// Fixed one-way delay node ↔ store.
    pub one_way_delay: Duration,
    /// Extra uniform one-way delay in `0..jitter`.
    pub jitter: Duration,
    /// A leasing node returns a tenant's pool after this long without a request.
    pub idle_return: Duration,
    /// Seed for the jitter.
    pub seed: u64,
}

impl TokenClusterConfig {
    /// `nodes` nodes, 250 µs + up to 250 µs one way, idle pools returned after 1 s.
    pub fn new(nodes: usize) -> Self {
        Self {
            nodes: nodes.max(1),
            one_way_delay: Duration::from_micros(250),
            jitter: Duration::from_micros(250),
            idle_return: Duration::from_secs(1),
            seed: 0,
        }
    }
}

/// What a cluster run produced.
#[derive(Debug, Clone, PartialEq)]
pub struct TokenClusterRun {
    /// Per-request outcomes, in the shape [`crate::tokens::measure`] takes.
    pub run: TokenRun,
    /// Operations the store handled.
    pub store_ops: u64,
    /// Time each admitted or refused request waited for its decision, ns (same order
    /// as the requests).
    pub wait_ns: Vec<u64>,
}

/// A bucket whose level may go below zero; levels are units × window ns.
#[derive(Debug, Clone, Copy)]
struct Bucket {
    level: i128,
    last: u64,
}

#[derive(Debug, Clone, Copy)]
struct Scale {
    limit: i128,
    window: i128,
}

impl Scale {
    fn full(&self, now: u64) -> Bucket {
        Bucket {
            level: self.limit * self.window,
            last: now,
        }
    }

    fn refill(&self, b: &mut Bucket, now: u64) {
        if now > b.last {
            b.level =
                (b.level + i128::from(now - b.last) * self.limit).min(self.limit * self.window);
            b.last = now;
        }
    }

    fn units(&self, u: i64) -> i128 {
        i128::from(u) * self.window
    }

    /// Whole units in the bucket (negative: owed).
    fn whole(&self, b: &Bucket) -> i64 {
        i64::try_from(b.level.div_euclid(self.window)).unwrap_or(i64::MAX)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Op {
    /// Admit request `req` if `units` fit.
    Charge { req: usize, units: i64 },
    /// Charge (or refund, if negative) `delta` units; no reply.
    Adjust { delta: i64 },
    /// Take up to `want` units for request `req`'s node.
    Lease { want: i64 },
    /// Give back `amount` units; no reply.
    Return { amount: i64 },
    /// Apply `used` units spent locally; reply with the remainder.
    Sync { used: i64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reply {
    Charged { req: usize, ok: bool, units: i64 },
    Leased { granted: i64 },
    Synced { remaining: i64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Event {
    Arrive(usize),
    Done(usize),
    AtStore {
        node: usize,
        tenant: u32,
        op: Op,
    },
    AtNode {
        node: usize,
        tenant: u32,
        reply: Reply,
    },
    Tick(usize),
}

/// One node's view of one tenant.
#[derive(Debug, Clone, Default)]
struct Local {
    /// LocalSplit: the node's share. Unused otherwise.
    bucket: Option<Bucket>,
    /// Leasing: units held (negative: owed). AsyncSync: units spent since the last report.
    pool: i64,
    /// Leasing: a lease is in flight. AsyncSync: a report is in flight.
    inflight: bool,
    /// Leasing: requests waiting for the lease.
    waiting: Vec<usize>,
    /// AsyncSync: the remainder the store last reported.
    known: i64,
    /// Last request seen, ns.
    last_seen: u64,
}

struct Sim<'a> {
    strategy: TokenStrategy,
    policy: &'a TokenPolicy,
    models: &'a [&'a str],
    requests: &'a [LlmRequest],
    nodes_of: &'a [usize],
    streaming: Streaming,
    cfg: &'a TokenClusterConfig,
    scale: Scale,
    share: Scale,
    rng: SplitMix64,
    queue: BinaryHeap<Reverse<(u64, u64, Event)>>,
    seq: u64,
    store: HashMap<u32, Bucket>,
    store_ops: u64,
    local: Vec<BTreeMap<u32, Local>>,
    estimators: Vec<BTreeMap<usize, Estimator>>,
    charged: Vec<i64>,
    outcomes: Vec<Outcome>,
    wait: Vec<u64>,
}

impl Sim<'_> {
    fn push(&mut self, at: u64, e: Event) {
        self.seq += 1;
        self.queue.push(Reverse((at, self.seq, e)));
    }

    fn delay(&mut self) -> u64 {
        let base = u64::try_from(self.cfg.one_way_delay.as_nanos()).unwrap_or(u64::MAX);
        let jitter = u64::try_from(self.cfg.jitter.as_nanos()).unwrap_or(0);
        base + self.rng.below(jitter)
    }

    fn send(&mut self, now: u64, node: usize, tenant: u32, op: Op) {
        let at = now + self.delay();
        self.push(at, Event::AtStore { node, tenant, op });
    }

    fn reply(&mut self, now: u64, node: usize, tenant: u32, reply: Reply) {
        let at = now + self.delay();
        self.push(
            at,
            Event::AtNode {
                node,
                tenant,
                reply,
            },
        );
    }

    /// (weighted units charged at admission, max output tokens) for request `i`.
    fn charge_of(&self, i: usize) -> (i64, u64) {
        let r = &self.requests[i];
        let node = self.nodes_of[i];
        let Some(m) = self
            .models
            .get(r.model)
            .and_then(|n| self.policy.model_policy(n))
        else {
            return (0, 0);
        };
        let max = r.max_output.unwrap_or(m.max_output).min(m.max_output);
        let tokens = self.estimators[node]
            .get(&r.model)
            .map_or(max, |e| e.charge(self.policy.accounting(), max));
        (
            i64::try_from(tokens.saturating_mul(m.output_weight)).unwrap_or(i64::MAX),
            max,
        )
    }

    /// Units to add at the end: actual minus charged, as the accounting says.
    fn reconcile(&self, i: usize) -> i64 {
        let r = &self.requests[i];
        let Some(m) = self
            .models
            .get(r.model)
            .and_then(|n| self.policy.model_policy(n))
        else {
            return 0;
        };
        let max = r.max_output.unwrap_or(m.max_output).min(m.max_output);
        let actual =
            i64::try_from(r.output.min(max).saturating_mul(m.output_weight)).unwrap_or(i64::MAX);
        let delta = actual - self.charged[i];
        match self.policy.accounting() {
            Accounting::EstimateOnly => 0,
            Accounting::ReserveMax => delta.min(0),
            Accounting::AdmitThenReconcile | Accounting::ReserveQuantile { .. } => delta,
        }
    }

    fn admit(&mut self, i: usize, now: u64, units: i64) {
        self.charged[i] = units;
        let r = &self.requests[i];
        let done = self
            .streaming
            .done(Nanos(now), r.output.min(self.charge_of(i).1));
        self.outcomes[i] = Outcome {
            admitted: true,
            done_at: Some(done),
        };
        self.wait[i] = now - r.at.0;
        self.push(done.0, Event::Done(i));
    }

    fn refuse(&mut self, i: usize, now: u64) {
        self.wait[i] = now - self.requests[i].at.0;
    }

    fn store_bucket(&mut self, tenant: u32, now: u64) -> &mut Bucket {
        let scale = self.scale;
        let b = self.store.entry(tenant).or_insert_with(|| scale.full(now));
        scale.refill(b, now);
        b
    }

    fn local(&mut self, node: usize, tenant: u32) -> &mut Local {
        let known = i64::try_from(self.scale.limit).unwrap_or(i64::MAX);
        self.local[node].entry(tenant).or_insert_with(|| Local {
            known,
            ..Local::default()
        })
    }

    fn lease_size(&self) -> i64 {
        let TokenStrategy::Leasing { chunk_per_mille } = self.strategy else {
            return 0;
        };
        i64::try_from((self.scale.limit * i128::from(chunk_per_mille) / 1000).max(1))
            .unwrap_or(i64::MAX)
    }

    fn step(&mut self, now: u64, e: Event, until: u64) {
        match e {
            Event::Arrive(i) => self.arrive(i, now),
            Event::Done(i) => self.done(i, now),
            Event::AtStore { node, tenant, op } => self.at_store(now, node, tenant, op),
            Event::AtNode {
                node,
                tenant,
                reply,
            } => self.at_node(now, node, tenant, reply),
            Event::Tick(node) => {
                self.tick(node, now);
                let every = match self.strategy {
                    TokenStrategy::AsyncSync { interval } => interval,
                    _ => self.cfg.idle_return / 4,
                };
                let next = now + u64::try_from(every.as_nanos()).unwrap_or(u64::MAX).max(1);
                if next <= until {
                    self.push(next, Event::Tick(node));
                }
            }
        }
    }

    fn arrive(&mut self, i: usize, now: u64) {
        let r = self.requests[i];
        let node = self.nodes_of[i];
        let (units, _) = self.charge_of(i);
        match self.strategy {
            TokenStrategy::Central => {
                self.send(now, node, r.tenant, Op::Charge { req: i, units });
            }
            TokenStrategy::LocalSplit => {
                let share = self.share;
                let l = self.local(node, r.tenant);
                let b = l.bucket.get_or_insert_with(|| share.full(now));
                share.refill(b, now);
                let need = share.units(units);
                if b.level >= need && b.level >= 0 {
                    b.level -= need;
                    self.admit(i, now, units);
                } else {
                    self.refuse(i, now);
                }
            }
            TokenStrategy::Leasing { .. } => {
                let chunk = self.lease_size();
                let l = self.local(node, r.tenant);
                l.last_seen = now;
                if l.waiting.is_empty() && l.pool >= units && l.pool >= 0 {
                    l.pool -= units;
                    self.admit(i, now, units);
                } else {
                    l.waiting.push(i);
                    if !l.inflight {
                        l.inflight = true;
                        let want = chunk + (units - l.pool).max(0);
                        self.send(now, node, r.tenant, Op::Lease { want });
                    }
                }
            }
            TokenStrategy::AsyncSync { .. } => {
                let l = self.local(node, r.tenant);
                l.last_seen = now;
                if l.known - l.pool >= units && l.known - l.pool >= 0 {
                    l.pool += units;
                    self.admit(i, now, units);
                } else {
                    self.refuse(i, now);
                }
            }
        }
    }

    fn done(&mut self, i: usize, now: u64) {
        let r = self.requests[i];
        let node = self.nodes_of[i];
        let delta = self.reconcile(i);
        if let Some(e) = self.estimators[node].get_mut(&r.model) {
            let max = self
                .models
                .get(r.model)
                .and_then(|n| self.policy.model_policy(n));
            let cap = max.map_or(r.output, |m| {
                r.max_output.unwrap_or(m.max_output).min(m.max_output)
            });
            e.observe(r.output.min(cap));
        }
        if delta == 0 {
            return;
        }
        match self.strategy {
            TokenStrategy::Central => self.send(now, node, r.tenant, Op::Adjust { delta }),
            TokenStrategy::LocalSplit => {
                let share = self.share;
                let l = self.local(node, r.tenant);
                if let Some(b) = l.bucket.as_mut() {
                    share.refill(b, now);
                    b.level = (b.level - share.units(delta)).min(share.limit * share.window);
                }
            }
            TokenStrategy::Leasing { .. } => {
                self.local(node, r.tenant).pool -= delta;
            }
            TokenStrategy::AsyncSync { .. } => {
                self.local(node, r.tenant).pool += delta;
            }
        }
    }

    fn at_store(&mut self, now: u64, node: usize, tenant: u32, op: Op) {
        self.store_ops += 1;
        let scale = self.scale;
        let b = self.store_bucket(tenant, now);
        match op {
            Op::Charge { req, units } => {
                let need = scale.units(units);
                let ok = b.level >= need && b.level >= 0;
                if ok {
                    b.level -= need;
                }
                self.reply(now, node, tenant, Reply::Charged { req, ok, units });
            }
            Op::Adjust { delta } => {
                b.level = (b.level - scale.units(delta)).min(scale.limit * scale.window);
            }
            Op::Lease { want } => {
                let have = scale.whole(b).max(0);
                let granted = want.min(have);
                b.level -= scale.units(granted);
                self.reply(now, node, tenant, Reply::Leased { granted });
            }
            Op::Return { amount } => {
                b.level = (b.level + scale.units(amount)).min(scale.limit * scale.window);
            }
            Op::Sync { used } => {
                b.level = (b.level - scale.units(used)).min(scale.limit * scale.window);
                let remaining = scale.whole(b);
                self.reply(now, node, tenant, Reply::Synced { remaining });
            }
        }
    }

    fn at_node(&mut self, now: u64, node: usize, tenant: u32, reply: Reply) {
        match reply {
            Reply::Charged { req, ok, units } => {
                if ok {
                    // What the store charged, computed at arrival.
                    self.admit(req, now, units);
                } else {
                    self.refuse(req, now);
                }
            }
            Reply::Leased { granted } => {
                let waiting = {
                    let l = self.local(node, tenant);
                    l.pool += granted;
                    l.inflight = false;
                    std::mem::take(&mut l.waiting)
                };
                for i in waiting {
                    let units = self.charge_of(i).0;
                    let l = self.local(node, tenant);
                    if l.pool >= units && l.pool >= 0 {
                        l.pool -= units;
                        self.admit(i, now, units);
                    } else {
                        self.refuse(i, now);
                    }
                }
            }
            Reply::Synced { remaining } => {
                // Spending since the report was sent is still in `pool`.
                let l = self.local(node, tenant);
                l.known = remaining;
                l.inflight = false;
            }
        }
    }

    fn tick(&mut self, node: usize, now: u64) {
        let tenants: Vec<u32> = self.local[node].keys().copied().collect();
        match self.strategy {
            TokenStrategy::AsyncSync { .. } => {
                let idle = u64::try_from(self.cfg.idle_return.as_nanos()).unwrap_or(u64::MAX);
                for t in tenants {
                    let l = self.local(node, t);
                    // Report spending, and keep the remainder fresh for tenants seen
                    // lately; stay quiet for idle ones.
                    if l.inflight || (l.pool == 0 && now - l.last_seen >= idle) {
                        continue;
                    }
                    let used = l.pool;
                    l.pool = 0;
                    l.known -= used;
                    l.inflight = true;
                    self.send(now, node, t, Op::Sync { used });
                }
            }
            TokenStrategy::Leasing { .. } => {
                let idle = u64::try_from(self.cfg.idle_return.as_nanos()).unwrap_or(u64::MAX);
                for t in tenants {
                    let l = self.local(node, t);
                    if !l.inflight
                        && l.waiting.is_empty()
                        && l.pool > 0
                        && now - l.last_seen >= idle
                    {
                        let amount = l.pool;
                        l.pool = 0;
                        self.send(now, node, t, Op::Return { amount });
                    }
                }
            }
            TokenStrategy::Central | TokenStrategy::LocalSplit => {}
        }
    }
}

/// Runs `requests` (sorted by time), request `i` arriving at node `nodes_of[i]`.
/// Only `policy`'s output budget is enforced (see the module docs).
pub fn run(
    strategy: TokenStrategy,
    policy: &TokenPolicy,
    models: &[&str],
    requests: &[LlmRequest],
    nodes_of: &[usize],
    streaming: Streaming,
    cfg: &TokenClusterConfig,
) -> TokenClusterRun {
    let n = cfg.nodes.max(1);
    let out = policy.output();
    let scale = Scale {
        limit: i128::from(out.limit()),
        window: i128::from(out.window_nanos()),
    };
    let share = Scale {
        limit: (scale.limit / n as i128).max(1),
        window: scale.window,
    };
    let estimators: Vec<BTreeMap<usize, Estimator>> = (0..n)
        .map(|_| {
            models
                .iter()
                .enumerate()
                .filter_map(|(i, name)| {
                    policy
                        .model_policy(name)
                        .map(|m| (i, Estimator::new(m.expected_output)))
                })
                .collect()
        })
        .collect();
    let mut sim = Sim {
        strategy,
        policy,
        models,
        requests,
        nodes_of,
        streaming,
        cfg,
        scale,
        share,
        rng: SplitMix64::new(cfg.seed),
        queue: BinaryHeap::new(),
        seq: 0,
        store: HashMap::new(),
        store_ops: 0,
        local: vec![BTreeMap::new(); n],
        estimators,
        charged: vec![0; requests.len()],
        outcomes: vec![
            Outcome {
                admitted: false,
                done_at: None
            };
            requests.len()
        ],
        wait: vec![0; requests.len()],
    };
    for (i, r) in requests.iter().enumerate() {
        sim.push(r.at.0, Event::Arrive(i));
    }
    let last = requests.last().map_or(0, |r| r.at.0);
    let until = last.saturating_add(out.window_nanos());
    if matches!(
        strategy,
        TokenStrategy::Leasing { .. } | TokenStrategy::AsyncSync { .. }
    ) {
        for node in 0..n {
            sim.push(1, Event::Tick(node));
        }
    }
    while let Some(Reverse((now, _, e))) = sim.queue.pop() {
        sim.step(now, e, until);
    }
    TokenClusterRun {
        run: TokenRun {
            outcomes: sim.outcomes,
            debts: Vec::new(),
            balance: Vec::new(),
        },
        store_ops: sim.store_ops,
        wait_ns: sim.wait,
    }
}

/// Assigns requests to `nodes`: uniformly, or `hot_pct` % to node 0 and the rest
/// evenly over the others. Deterministic for a seed.
///
/// ```
/// let n = sim::token_cluster::place(10_000, 4, Some(80), 1);
/// let on_0 = n.iter().filter(|&&x| x == 0).count();
/// assert!((7_500..8_500).contains(&on_0));
/// ```
pub fn place(len: usize, nodes: usize, hot_pct: Option<u64>, seed: u64) -> Vec<usize> {
    let nodes = nodes.max(1);
    let mut rng = SplitMix64::new(seed ^ 0x51ED_2701);
    (0..len)
        .map(|_| match hot_pct {
            Some(p) if nodes > 1 => {
                if rng.below(100) < p {
                    0
                } else {
                    1 + rng.below(nodes as u64 - 1) as usize
                }
            }
            _ => rng.below(nodes as u64) as usize,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokens::{SynthModel, measure, synthetic};
    use ratelab::RateLimitConfig;
    use ratelab::tokens::ModelPolicy;

    fn policy(acc: Accounting) -> TokenPolicy {
        TokenPolicy::new(
            RateLimitConfig::per_minute(u64::MAX / 4).unwrap(),
            RateLimitConfig::per_minute(20_000).unwrap(),
            acc,
        )
        .model("m", ModelPolicy::new(1, 1, 2_000, 150))
    }

    fn requests() -> Vec<LlmRequest> {
        let models = [SynthModel {
            share_pct: 100,
            input_mean: 300,
            output_mean: 200,
            max_output: 2_000,
        }];
        synthetic(3, Duration::from_secs(600), 6, 4, &models)
    }

    const STREAM: Streaming = Streaming {
        first_token: Duration::from_millis(200),
        per_token: Duration::from_millis(10),
    };

    fn admitted(r: &TokenClusterRun) -> usize {
        r.run.outcomes.iter().filter(|o| o.admitted).count()
    }

    #[test]
    fn one_node_without_delay_matches_the_single_limiter() {
        let reqs = requests();
        let nodes = vec![0; reqs.len()];
        let mut c = TokenClusterConfig::new(1);
        c.one_way_delay = Duration::ZERO;
        c.jitter = Duration::ZERO;
        for acc in [
            Accounting::AdmitThenReconcile,
            Accounting::ReserveMax,
            Accounting::ReserveQuantile { per_mille: 900 },
        ] {
            let p = policy(acc);
            let single = crate::tokens::run(&p, &["m"], &reqs, STREAM, None);
            let want: Vec<bool> = single.outcomes.iter().map(|o| o.admitted).collect();
            for s in [TokenStrategy::Central, TokenStrategy::LocalSplit] {
                let r = run(s, &p, &["m"], &reqs, &nodes, STREAM, &c);
                let got: Vec<bool> = r.run.outcomes.iter().map(|o| o.admitted).collect();
                assert_eq!(got, want, "{} with {}", s.name(), acc.label());
            }
        }
    }

    #[test]
    fn central_reserve_max_never_overspends_and_every_request_is_decided() {
        let reqs = requests();
        let p = policy(Accounting::ReserveMax);
        let nodes = place(reqs.len(), 4, None, 1);
        let duration = Duration::from_nanos(reqs.last().unwrap().at.0);
        for s in TokenStrategy::DEFAULTS {
            let r = run(
                s,
                &p,
                &["m"],
                &reqs,
                &nodes,
                STREAM,
                &TokenClusterConfig::new(4),
            );
            assert_eq!(r.run.outcomes.len(), reqs.len());
            let m = measure(&p, &["m"], &reqs, &r.run, duration);
            if matches!(s, TokenStrategy::Central | TokenStrategy::Leasing { .. }) {
                assert_eq!(m.overspend_pct, 0.0, "{}", s.name());
            }
        }
    }

    #[test]
    fn local_split_wastes_budget_when_traffic_is_skewed_and_leasing_does_not() {
        let reqs = requests();
        let p = policy(Accounting::ReserveQuantile { per_mille: 900 });
        let nodes = place(reqs.len(), 4, Some(85), 2);
        let c = TokenClusterConfig::new(4);
        let central = run(
            TokenStrategy::Central,
            &p,
            &["m"],
            &reqs,
            &nodes,
            STREAM,
            &c,
        );
        let split = run(
            TokenStrategy::LocalSplit,
            &p,
            &["m"],
            &reqs,
            &nodes,
            STREAM,
            &c,
        );
        let lease = run(
            TokenStrategy::DEFAULTS[2],
            &p,
            &["m"],
            &reqs,
            &nodes,
            STREAM,
            &c,
        );
        assert!(admitted(&split) < admitted(&central));
        assert!(admitted(&lease) > admitted(&split));
        assert!(lease.store_ops < central.store_ops);
        assert_eq!(split.store_ops, 0);
        // Deterministic.
        let again = run(
            TokenStrategy::DEFAULTS[2],
            &p,
            &["m"],
            &reqs,
            &nodes,
            STREAM,
            &c,
        );
        assert_eq!(again, lease);
    }
}
