//! Tenants sharing one backend: who is served when there is not enough for everybody.
//!
//! [`Workload`] describes what each tenant sends, [`Policy`] is what stands in front of
//! the backend, [`run_with`] plays one against the other, and
//! [`measure`] compares what each tenant got with its **fair share**: per second, the
//! capacity is divided equally, and what a tenant does not need is divided again among
//! the others (max-min fairness), counted in worker time.
//!
//! ```
//! use sim::tenants::{Policy, TenantLoad, Workload, measure};
//! use ratelab::concurrency::Concurrency;
//! use std::time::Duration;
//!
//! // 400 requests/s of capacity. Tenant 0 sends 1,000/s, tenants 1 to 4 send 50/s each.
//! let mut tenants = vec![TenantLoad::steady(50, Duration::from_millis(10)); 5];
//! tenants[0].load = vec![(Duration::ZERO, 1_000)];
//! let work = Workload {
//!     duration: Duration::from_secs(5),
//!     deadline: Duration::from_millis(100),
//!     workers: vec![(Duration::ZERO, 4)],
//!     tenants,
//! };
//! let score = |policy: Policy| {
//!     let requests = work.requests(1);
//!     let served = policy.run(&work, &requests);
//!     measure(&work, &requests, &served, |tenant| tenant > 0)
//! };
//! let limit = Concurrency::Fixed(4);
//! let shed = score(Policy::Limit(limit));
//! let fair = score(Policy::Queue(limit, Default::default()));
//! assert!(shed.watched_ok_pct < 60.0); // the noisy tenant takes most free slots
//! assert!(fair.watched_ok_pct > 95.0);
//! ```

use crate::overload::{
    Decision, Door, OverloadConfig, Request, Served, Status, percentile_ms, requests, run, run_with,
};
use ratelab::admission::{AdmissionController, QueueConfig, Slot, Verdict};
use ratelab::concurrency::{Completion, Concurrency, ConcurrencyLimiter};
use ratelab::{
    Clock, ConfigError, Cost, ManualClock, Nanos, RateLimitConfig, RateLimiter, TokenBucket,
};
use std::sync::Arc;
use std::time::Duration;

/// Fair shares are worked out per window of this length.
const SHARE_WINDOW: Duration = Duration::from_secs(1);

/// What one tenant sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantLoad {
    /// Requests per second as `(time, rate)` points, like [`OverloadConfig::load`].
    pub load: Vec<(Duration, u64)>,
    /// Mean worker time of one of its requests.
    pub service_mean: Duration,
}

impl TenantLoad {
    /// A constant rate.
    pub fn steady(rate: u64, service_mean: Duration) -> Self {
        Self {
            load: vec![(Duration::ZERO, rate)],
            service_mean,
        }
    }
}

/// A backend and the tenants that share it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workload {
    /// Length of the run.
    pub duration: Duration,
    /// An answer later than this is useless.
    pub deadline: Duration,
    /// Backend workers as `(from time, workers)` steps. Must start at time zero.
    pub workers: Vec<(Duration, usize)>,
    /// The tenants; [`Request::tenant`] is the index.
    pub tenants: Vec<TenantLoad>,
}

impl Workload {
    /// The backend as an [`OverloadConfig`], with the load and service time of `t`.
    fn config(&self, t: &TenantLoad) -> OverloadConfig {
        OverloadConfig {
            duration: self.duration,
            deadline: self.deadline,
            service_mean: t.service_mean,
            load: t.load.clone(),
            workers: self.workers.clone(),
        }
    }

    /// The backend alone.
    pub fn backend(&self) -> OverloadConfig {
        self.config(&TenantLoad::steady(0, Duration::ZERO))
    }

    /// Every tenant's Poisson arrivals, sorted by time. A tenant's requests depend only
    /// on the seed and its own load, not on the other tenants.
    pub fn requests(&self, seed: u64) -> Vec<Request> {
        let mut all: Vec<Request> = Vec::new();
        for (tenant, load) in (0u32..).zip(&self.tenants) {
            let seed = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ u64::from(tenant);
            let mine = requests(seed, &self.config(load));
            all.extend(mine.into_iter().map(|r| Request { tenant, ..r }));
        }
        all.sort_by_key(|r| (r.at, r.tenant));
        all
    }
}

/// What stands in front of the backend.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Policy {
    /// Nothing.
    Open,
    /// One token bucket for everybody.
    SharedRate(RateLimitConfig),
    /// A token bucket for each tenant.
    TenantRate(RateLimitConfig),
    /// A concurrency limit that sheds what is above it at once.
    Limit(Concurrency),
    /// A concurrency limit with an [`AdmissionController`]'s queues in front.
    Queue(Concurrency, QueueConfig),
}

impl Policy {
    /// Plays `requests` through a fresh copy of this policy.
    pub fn run(&self, work: &Workload, requests: &[Request]) -> Vec<Served> {
        let backend = work.backend();
        match *self {
            Self::Open => run(&backend, requests, None),
            Self::Limit(c) => run(&backend, requests, Some(&ConcurrencyLimiter::new(c))),
            Self::SharedRate(c) => run_with(&backend, requests, &mut RateDoor::new(c, false)),
            Self::TenantRate(c) => run_with(&backend, requests, &mut RateDoor::new(c, true)),
            Self::Queue(c, q) => {
                let mut door = QueueDoor {
                    room: AdmissionController::new(c, q),
                    max_wait: q.max_wait,
                    slots: requests.iter().map(|_| None).collect(),
                };
                run_with(&backend, requests, &mut door)
            }
        }
    }
}

/// `per_second` requests, with bursts of up to 100 ms' worth.
///
/// ```
/// assert_eq!(sim::tenants::smooth_rate(800)?.limit(), 80);
/// # Ok::<(), ratelab::ConfigError>(())
/// ```
pub fn smooth_rate(per_second: u64) -> Result<RateLimitConfig, ConfigError> {
    RateLimitConfig::new(per_second / 10, Duration::from_millis(100))
}

struct RateDoor {
    clock: Arc<ManualClock>,
    limiter: TokenBucket<Arc<ManualClock>>,
    per_tenant: bool,
}

impl RateDoor {
    fn new(config: RateLimitConfig, per_tenant: bool) -> Self {
        let clock = Arc::new(ManualClock::new());
        Self {
            limiter: TokenBucket::with_clock(config, Arc::clone(&clock)),
            clock,
            per_tenant,
        }
    }
}

impl Door for RateDoor {
    fn arrive(&mut self, now: Nanos, i: usize, request: &Request) -> Vec<Decision> {
        self.clock.set(now);
        debug_assert_eq!(self.clock.now(), now);
        let allowed = if self.per_tenant {
            self.limiter.check(&request.tenant.to_string(), Cost::ONE)
        } else {
            self.limiter.check("everybody", Cost::ONE)
        }
        .allowed;
        vec![if allowed {
            Decision::Admit(i)
        } else {
            Decision::Shed(i)
        }]
    }

    fn finish(&mut self, _: Nanos, _: usize, _: Duration, _: Completion) -> Vec<Decision> {
        Vec::new()
    }

    fn limit(&self) -> Option<usize> {
        None
    }
}

struct QueueDoor {
    room: AdmissionController<usize>,
    max_wait: Duration,
    slots: Vec<Option<Slot>>,
}

impl QueueDoor {
    fn note(&mut self, verdicts: Vec<Verdict<usize>>) -> Vec<Decision> {
        verdicts
            .into_iter()
            .map(|v| match v {
                Verdict::Admit { item, slot } => {
                    self.slots[item] = Some(slot);
                    Decision::Admit(item)
                }
                Verdict::Shed { item, .. } => Decision::Shed(item),
            })
            .collect()
    }
}

impl Door for QueueDoor {
    fn arrive(&mut self, now: Nanos, i: usize, request: &Request) -> Vec<Decision> {
        let verdicts = self.room.arrive(now, &request.tenant.to_string(), 1, i);
        self.note(verdicts)
    }

    fn finish(
        &mut self,
        now: Nanos,
        i: usize,
        took: Duration,
        completion: Completion,
    ) -> Vec<Decision> {
        let Some(slot) = self.slots[i].take() else {
            return Vec::new();
        };
        let verdicts = self.room.finish(slot, now, took, completion);
        self.note(verdicts)
    }

    fn limit(&self) -> Option<usize> {
        Some(self.room.limit())
    }

    fn max_wait(&self) -> Option<Duration> {
        Some(self.max_wait)
    }
}

/// Splits `capacity` over `demands`: everybody gets the same, except that nobody gets
/// more than they asked for and what is left is split again (max-min fairness).
///
/// ```
/// use sim::tenants::fair_shares;
/// assert_eq!(fair_shares(&[1.0, 5.0, 9.0], 9.0), [1.0, 4.0, 4.0]);
/// assert_eq!(fair_shares(&[1.0, 2.0], 9.0), [1.0, 2.0]);
/// ```
pub fn fair_shares(demands: &[f64], capacity: f64) -> Vec<f64> {
    let mut order: Vec<usize> = (0..demands.len()).collect();
    order.sort_by(|&a, &b| demands[a].total_cmp(&demands[b]));
    let mut shares = vec![0.0; demands.len()];
    let mut left = capacity;
    for (done, &i) in order.iter().enumerate() {
        let equal = left / (demands.len() - done) as f64;
        shares[i] = demands[i].min(equal);
        left -= shares[i];
    }
    shares
}

/// How a run went for the tenants.
#[derive(Debug, Clone, PartialEq)]
pub struct TenantMetrics {
    /// Worker time of the `200`s, % of the most the backend could have done for the
    /// requests it was sent. Uses each request's own service time.
    pub goodput_pct: f64,
    /// The worst-off tenant's `200`s, % of its fair share (both in worker time).
    pub worst_share_pct: f64,
    /// `200`s, % of what the watched tenants sent.
    pub watched_ok_pct: f64,
    /// p99 latency of the watched tenants' `200`s, ms.
    pub watched_p99_ms: f64,
    /// p99.9 latency of the watched tenants' `200`s, ms.
    pub watched_p999_ms: f64,
    /// Requests not answered in time, % of all.
    pub timeout_pct: f64,
    /// Watched tenants' `200`s, % of what they sent, per second of the run.
    pub watched_series: Vec<f64>,
}

/// Scores `served` against the fair shares. `watched` picks the tenants whose own
/// experience is reported, for example everybody but the noisy one.
pub fn measure(
    work: &Workload,
    requests: &[Request],
    served: &[Served],
    watched: impl Fn(u32) -> bool,
) -> TenantMetrics {
    let backend = work.backend();
    let window = Nanos::from_duration(SHARE_WINDOW).0;
    let span = Nanos::from_duration(work.duration).0;
    let windows = (span.div_ceil(window) as usize).max(1);
    let n = work.tenants.len();
    let mut demand = vec![vec![0.0; n]; windows];
    let mut got = vec![0.0; n];
    let mut latencies = Vec::new();
    let mut sent = vec![0u64; windows];
    let mut ok = vec![0u64; windows];
    for (r, s) in requests.iter().zip(served) {
        let w = ((r.at.0 / window) as usize).min(windows - 1);
        let service = r.service.as_secs_f64();
        demand[w][r.tenant as usize] += service;
        sent[w] += u64::from(watched(r.tenant));
        if s.status == Status::Ok {
            got[r.tenant as usize] += service;
            if watched(r.tenant) {
                ok[w] += 1;
                latencies.push(Nanos::from_duration(s.latency).0);
            }
        }
    }
    let mut share = vec![0.0; n];
    for (w, d) in demand.iter().enumerate() {
        let (from, to) = (w as u64 * window, ((w as u64 + 1) * window).min(span));
        let capacity = worker_seconds(&backend, from, to);
        for (total, s) in share.iter_mut().zip(fair_shares(d, capacity)) {
            *total += s;
        }
    }
    latencies.sort_unstable();
    let pct = |a: f64, b: f64| if b > 0.0 { a * 100.0 / b } else { 100.0 };
    let timeouts = served
        .iter()
        .filter(|s| s.status == Status::Timeout)
        .count();
    TenantMetrics {
        goodput_pct: pct(got.iter().sum(), share.iter().sum()),
        worst_share_pct: got
            .iter()
            .zip(&share)
            .map(|(&g, &s)| pct(g, s))
            .fold(f64::INFINITY, f64::min),
        watched_ok_pct: pct(
            ok.iter().sum::<u64>() as f64,
            sent.iter().sum::<u64>() as f64,
        ),
        watched_p99_ms: percentile_ms(&latencies, 99.0),
        watched_p999_ms: percentile_ms(&latencies, 99.9),
        timeout_pct: pct(timeouts as f64, served.len() as f64),
        watched_series: ok
            .iter()
            .zip(&sent)
            .map(|(&o, &s)| pct(o as f64, s as f64))
            .collect(),
    }
}

/// Worker time available in `[from, to)`, seconds.
fn worker_seconds(backend: &OverloadConfig, from: u64, to: u64) -> f64 {
    let mut edges = vec![from, to];
    edges.extend(
        backend
            .workers
            .iter()
            .map(|w| Nanos::from_duration(w.0).0)
            .filter(|&t| from < t && t < to),
    );
    edges.sort_unstable();
    edges
        .windows(2)
        .map(|e| backend.workers_at(Nanos(e[0])) as f64 * (e[1] - e[0]) as f64 / 1e9)
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratelab::admission::Order;

    const MS: Duration = Duration::from_millis(1);

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    /// 16 workers and ten tenants at 40 requests/s of 20 ms (half the capacity).
    fn calm() -> Workload {
        Workload {
            duration: secs(6),
            deadline: 200 * MS,
            workers: vec![(Duration::ZERO, 16)],
            tenants: vec![TenantLoad::steady(40, 20 * MS); 10],
        }
    }

    fn policies() -> Vec<Policy> {
        let limit = Concurrency::Fixed(16);
        let queue = |order| {
            Policy::Queue(
                limit,
                QueueConfig {
                    order,
                    ..QueueConfig::default()
                },
            )
        };
        vec![
            Policy::Open,
            Policy::SharedRate(smooth_rate(800).unwrap()),
            Policy::TenantRate(smooth_rate(80).unwrap()),
            Policy::Limit(limit),
            queue(Order::Fifo),
            queue(Order::FairRequests),
            queue(Order::FairWork),
        ]
    }

    fn score(work: &Workload, policy: Policy) -> TenantMetrics {
        let requests = work.requests(1);
        let served = policy.run(work, &requests);
        assert_eq!(served, policy.run(work, &requests), "not deterministic");
        measure(work, &requests, &served, |t| t > 0)
    }

    #[test]
    fn a_tenants_requests_do_not_depend_on_the_others() {
        let mut work = calm();
        let of = |w: &Workload, t| -> Vec<Request> {
            w.requests(3)
                .into_iter()
                .filter(|r| r.tenant == t)
                .collect()
        };
        let before = of(&work, 4);
        work.tenants[0] = TenantLoad::steady(2_000, 5 * MS);
        assert_eq!(before, of(&work, 4));
        assert_ne!(
            before.iter().map(|r| r.at).collect::<Vec<_>>(),
            of(&work, 5).iter().map(|r| r.at).collect::<Vec<_>>()
        );
    }

    #[test]
    fn every_policy_serves_a_calm_backend() {
        for p in policies() {
            let m = score(&calm(), p);
            assert!(m.watched_ok_pct > 97.0, "{p:?}: {m:?}");
            assert_eq!(m.timeout_pct, 0.0, "{p:?}");
            assert_eq!(m.watched_series.len(), 6);
        }
    }

    #[test]
    fn only_a_fair_queue_protects_the_others_and_uses_the_capacity() {
        let mut work = calm();
        work.tenants[0] = TenantLoad::steady(2_000, 20 * MS);
        for p in policies() {
            let m = score(&work, p);
            let fair = matches!(p, Policy::Queue(_, q) if q.order != Order::Fifo);
            let both = m.watched_ok_pct > 97.0 && m.goodput_pct > 97.0;
            assert_eq!(both, fair, "{p:?}: {m:?}");
        }
    }

    #[test]
    fn a_wait_at_the_door_counts_towards_the_deadline() {
        // One worker, 60 ms per request, 100 ms deadline: the second request starts at
        // 60 ms and is done at 120 ms, within the server's deadline but not the client's.
        let work = Workload {
            duration: secs(1),
            deadline: 100 * MS,
            workers: vec![(Duration::ZERO, 1)],
            tenants: vec![TenantLoad::steady(1, 60 * MS)],
        };
        let request = Request {
            at: Nanos(0),
            service: 60 * MS,
            tenant: 0,
        };
        let policy = Policy::Queue(Concurrency::Fixed(1), QueueConfig::default());
        let served = policy.run(&work, &[request, request]);
        assert_eq!(served[0].status, Status::Ok);
        assert_eq!(served[1].status, Status::Timeout);
        assert_eq!(served[1].latency, 120 * MS);
    }

    #[test]
    fn a_stuck_backend_still_gets_the_waiting_an_answer() {
        let mut work = calm();
        work.workers = vec![(Duration::ZERO, 0)];
        work.duration = 50 * MS;
        let requests = work.requests(1);
        let policy = Policy::Queue(Concurrency::Fixed(1), QueueConfig::default());
        let served = policy.run(&work, &requests);
        assert_eq!(served[0].status, Status::Timeout);
        for s in &served[1..] {
            assert_eq!((s.status, s.latency), (Status::Shed, 100 * MS));
        }
    }

    #[test]
    fn capacity_follows_the_workers_within_a_window() {
        let mut work = calm();
        work.workers = vec![(Duration::ZERO, 10), (500 * MS, 20)];
        let s = worker_seconds(&work.backend(), 0, 1_000_000_000);
        assert!((s - 15.0).abs() < 1e-9, "{s}");
    }

    #[test]
    fn scores_use_worker_time() {
        let work = Workload {
            duration: secs(1),
            deadline: secs(1),
            workers: vec![(Duration::ZERO, 1)],
            tenants: vec![TenantLoad::steady(1, secs(1)); 2],
        };
        // Tenant 0 sent 1.2 s of work and tenant 1 sent 0.2 s; one worker has 1 s.
        let r = |tenant, ms| Request {
            at: Nanos(0),
            service: ms * MS,
            tenant,
        };
        let requests = [r(0, 600), r(0, 600), r(1, 200)];
        let served = [Status::Ok, Status::Shed, Status::Ok].map(|status| Served {
            at: Nanos(0),
            latency: 700 * MS,
            status,
            limit: None,
        });
        let m = measure(&work, &requests, &served, |t| t == 1);
        assert!((m.goodput_pct - 80.0).abs() < 1e-9); // 0.8 of 1 s
        assert!((m.worst_share_pct - 75.0).abs() < 1e-9); // 0.6 of 0.8 s
        assert_eq!((m.watched_ok_pct, m.watched_p99_ms), (100.0, 700.0));
    }
}
