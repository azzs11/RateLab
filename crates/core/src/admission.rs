//! Overload control with a waiting room: who goes next, and who has waited too long.
//!
//! A [`ConcurrencyLimiter`] on its own sheds
//! whatever arrives while the backend is full. That protects the backend, but not the
//! callers from each other: a caller sending ten times more requests also takes ten
//! times more of the free slots. [`AdmissionController`] puts a short queue per tenant
//! in front of the same limiter and makes two decisions there.
//!
//! **Who goes next** ([`Order`]). [`Order::Fifo`] keeps one queue for everybody. The two
//! fair orders are start-time fair queueing (Goyal, Vin and Cheng, 1996): every tenant
//! has a virtual time that moves on by what its requests cost, divided by its weight,
//! and the tenant furthest behind goes first. A tenant that asks for less than its share
//! is served at once; what it leaves is split between the others.
//! [`Order::FairRequests`] counts requests. [`Order::FairWork`] counts the time they
//! occupied the backend. That is known only afterwards, so a request is charged the
//! tenant's average at first and corrected when it finishes, as in the *retroactive
//! charging* of 2DFQ (Mace et al., SIGCOMM 2016).
//!
//! **Who has waited too long.** CoDel watches the *shortest* wait in each interval. A
//! burst drains, so its shortest wait is low; a standing queue never does. This is the
//! variant for servers used by Facebook's folly library: while the last interval's
//! shortest wait was above the target, requests that waited more than twice the target
//! are shed. Each tenant's queue is judged on its own, so one tenant's standing queue
//! does not cause another tenant's requests to be shed.
//!
//! There is no I/O and no timer in here. Callers pass the time, act on every
//! [`Verdict`], and give up by themselves on an item that waited for
//! [`QueueConfig::max_wait`] while nothing arrived or finished.
//!
//! ```
//! use ratelab::admission::{AdmissionController, QueueConfig, Verdict};
//! use ratelab::concurrency::{Completion, Concurrency};
//! use ratelab::Nanos;
//! use std::time::Duration;
//!
//! // One slot. "loud" takes it and queues two more requests, then "quiet" sends one.
//! let room = AdmissionController::new(Concurrency::Fixed(1), QueueConfig::default());
//! let mut first = room.arrive(Nanos(0), "loud", 1, "loud 1");
//! assert!(room.arrive(Nanos(1), "loud", 1, "loud 2").is_empty()); // waiting
//! assert!(room.arrive(Nanos(2), "loud", 1, "loud 3").is_empty());
//! assert!(room.arrive(Nanos(3), "quiet", 1, "quiet 1").is_empty());
//!
//! // When the slot is free again, "quiet" does not wait behind both of them.
//! let Some(Verdict::Admit { slot, .. }) = first.pop() else { panic!() };
//! let took = Duration::from_millis(5);
//! let next = room.finish(slot, Nanos(5_000_000), took, Completion::Success);
//! assert!(matches!(next[..], [Verdict::Admit { item: "quiet 1", .. }]));
//! ```

use crate::Nanos;
use crate::concurrency::{Completion, Concurrency, ConcurrencyLimiter, Ticket};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// Virtual time one request costs at weight 1 under [`Order::FairRequests`].
const REQUEST: u64 = 1 << 20;
/// How much of a tenant's average cost comes from its latest request.
const LEARNING_RATE: f64 = 0.1;
/// Idle tenants are looked for once this many are tracked.
const MIN_SWEEP: usize = 64;
/// Most idle tenants remembered for what they owe.
const MAX_IDLE: usize = 65_536;

/// Which waiting request goes next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    /// The oldest, whoever sent it. All tenants share one queue and its limits.
    Fifo,
    /// The tenant that has had the fewest requests admitted for its weight.
    FairRequests,
    /// The tenant that has used the least backend time for its weight.
    FairWork,
}

/// Settings for the waiting room of an [`AdmissionController`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueConfig {
    /// Which waiting request goes next.
    pub order: Order,
    /// A queue whose shortest wait stays above this is a standing queue, not a burst.
    pub target: Duration,
    /// How long the shortest wait is watched before deciding that.
    pub interval: Duration,
    /// Nothing waits longer than this, overloaded or not.
    pub max_wait: Duration,
    /// Most requests waiting per tenant (in total for [`Order::Fifo`]). At least 1.
    pub max_queued: usize,
}

impl Default for QueueConfig {
    /// Fair by work, a 5 ms target over 100 ms (folly's defaults), waits of up to 100 ms
    /// and 1,000 requests per queue.
    fn default() -> Self {
        Self {
            order: Order::FairWork,
            target: Duration::from_millis(5),
            interval: Duration::from_millis(100),
            max_wait: Duration::from_millis(100),
            max_queued: 1_000,
        }
    }
}

/// Why a request was shed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShedReason {
    /// Its queue was full when it arrived.
    QueueFull,
    /// It waited more than twice the target in a standing queue.
    StandingQueue,
    /// It waited longer than [`QueueConfig::max_wait`].
    MaxWait,
}

/// What to do with a request. One call can decide about several, in this order.
#[derive(Debug, PartialEq, Eq)]
#[must_use = "an admitted request holds a slot until it is finished"]
pub enum Verdict<T> {
    /// Start it now, and give the slot back with [`AdmissionController::finish`].
    Admit {
        /// What was passed to [`AdmissionController::arrive`].
        item: T,
        /// Its place in the backend.
        slot: Slot,
    },
    /// Turn it away.
    Shed {
        /// What was passed to [`AdmissionController::arrive`].
        item: T,
        /// Why.
        reason: ShedReason,
    },
}

/// Proof that a request was admitted. Give it back with [`AdmissionController::finish`].
#[derive(Debug, PartialEq, Eq)]
#[must_use = "a slot is held until it is finished"]
pub struct Slot {
    ticket: Ticket,
    tenant: Arc<str>,
    weight: u32,
    charged: u64,
}

/// CoDel's view of one queue, as in folly's `Codel`.
#[derive(Debug, Default)]
struct CoDel {
    interval_end: Option<u64>,
    shortest: u64,
    standing: bool,
}

impl CoDel {
    /// Records that the next request waited for `delay`; true if it should be shed.
    fn sheds(&mut self, now: u64, delay: u64, config: &Limits) -> bool {
        match self.interval_end {
            Some(end) if now < end => self.shortest = self.shortest.min(delay),
            seen => {
                self.standing = seen.is_some() && self.shortest > config.target;
                self.interval_end = Some(now.saturating_add(config.interval));
                self.shortest = delay;
            }
        }
        self.standing && delay > config.target.saturating_mul(2)
    }
}

/// [`QueueConfig`] with its times in nanoseconds.
#[derive(Debug)]
struct Limits {
    order: Order,
    target: u64,
    interval: u64,
    max_wait: u64,
    max_queued: usize,
}

#[derive(Debug)]
struct Waiting<T> {
    since: u64,
    weight: u32,
    item: T,
}

#[derive(Debug)]
struct Tenant<T> {
    queue: VecDeque<Waiting<T>>,
    /// Virtual time: where its next request starts.
    start: u64,
    inflight: usize,
    /// Average backend time of one request, nanoseconds (`None` until one finished).
    mean_work: Option<f64>,
    codel: CoDel,
}

#[derive(Debug)]
struct Room<T> {
    tenants: HashMap<Arc<str>, Tenant<T>>,
    /// Tenants with something waiting, the one furthest behind first.
    ready: BTreeSet<(u64, Arc<str>)>,
    /// Virtual time: the start of the latest admitted request.
    now: u64,
    /// The furthest any tenant's virtual time has been.
    latest: u64,
    queued: usize,
    /// Average backend time over all tenants, the first guess for a new one.
    mean_work: f64,
    sweep_at: usize,
}

fn learn(mean: f64, sample: f64) -> f64 {
    mean + LEARNING_RATE * (sample - mean)
}

impl<T> Room<T> {
    fn new() -> Self {
        Self {
            tenants: HashMap::new(),
            ready: BTreeSet::new(),
            now: 0,
            latest: 0,
            queued: 0,
            mean_work: Duration::from_millis(1).as_nanos() as f64,
            sweep_at: MIN_SWEEP,
        }
    }

    /// Forgets tenants with nothing waiting or running that owe nothing.
    fn sweep(&mut self) {
        if self.tenants.len() < self.sweep_at {
            return;
        }
        self.forget_idle();
        if self.tenants.len() > MAX_IDLE {
            self.forgive(); // a flood of one-off tenants: memory matters more than debts
            self.forget_idle();
        }
        self.sweep_at = (self.tenants.len() * 2).max(MIN_SWEEP);
    }

    fn forget_idle(&mut self) {
        let now = self.now;
        self.tenants
            .retain(|_, t| !t.queue.is_empty() || t.inflight > 0 || t.start > now);
    }

    /// Puts everybody level: whoever sends next starts from the same virtual time.
    fn forgive(&mut self) {
        self.now = self.latest;
    }

    /// Moves a tenant's virtual time, keeping `ready` sorted.
    fn restart(&mut self, name: &Arc<str>, start: u64) {
        if let Some(t) = self.tenants.get_mut(name) {
            if !t.queue.is_empty() {
                self.ready.remove(&(t.start, Arc::clone(name)));
                self.ready.insert((start, Arc::clone(name)));
            }
            t.start = start;
            self.latest = self.latest.max(start);
        }
    }

    /// Takes the request that goes next off its queue, shedding those before it that
    /// waited too long. The slot's ticket comes from the caller.
    fn next(
        &mut self,
        now: u64,
        config: &Limits,
        out: &mut Vec<Verdict<T>>,
    ) -> Option<(Arc<str>, u32, u64, T)> {
        while let Some((start, name)) = self.ready.first().cloned() {
            let Some(tenant) = self.tenants.get_mut(&name) else {
                self.ready.remove(&(start, name)); // cannot happen: only idle ones are swept
                continue;
            };
            let Some(w) = tenant.queue.pop_front() else {
                self.ready.remove(&(start, name));
                continue;
            };
            self.queued -= 1;
            if tenant.queue.is_empty() {
                self.ready.remove(&(start, Arc::clone(&name)));
            }
            let delay = now.saturating_sub(w.since);
            let standing = tenant.codel.sheds(now, delay, config);
            if standing || delay > config.max_wait {
                out.push(Verdict::Shed {
                    item: w.item,
                    reason: if standing {
                        ShedReason::StandingQueue
                    } else {
                        ShedReason::MaxWait
                    },
                });
                continue;
            }
            let cost = match config.order {
                Order::FairWork => tenant.mean_work.unwrap_or(self.mean_work) as u64,
                Order::Fifo | Order::FairRequests => REQUEST,
            };
            let charged = cost / u64::from(w.weight);
            tenant.inflight += 1;
            self.now = self.now.max(start);
            self.restart(&name, start.saturating_add(charged));
            return Some((name, w.weight, charged, w.item));
        }
        None
    }
}

/// A [`ConcurrencyLimiter`] with a queue per tenant in front of it. Thread-safe: share it
/// in an `Arc`. `T` is whatever the caller needs to start or refuse a request.
#[derive(Debug)]
pub struct AdmissionController<T> {
    limiter: ConcurrencyLimiter,
    config: Limits,
    room: Mutex<Room<T>>,
}

impl<T> AdmissionController<T> {
    /// A controller that lets `limit` requests run and keeps the rest waiting.
    ///
    /// ```
    /// use ratelab::admission::{AdmissionController, QueueConfig};
    /// use ratelab::concurrency::Concurrency;
    /// let room = AdmissionController::<u32>::new(Concurrency::Fixed(8), QueueConfig::default());
    /// assert_eq!((room.limit(), room.inflight(), room.queued()), (8, 0, 0));
    /// ```
    pub fn new(limit: Concurrency, config: QueueConfig) -> Self {
        let ns = |d: Duration| Nanos::from_duration(d).0;
        Self {
            limiter: ConcurrencyLimiter::new(limit),
            config: Limits {
                order: config.order,
                target: ns(config.target),
                interval: ns(config.interval),
                max_wait: ns(config.max_wait),
                max_queued: config.max_queued.max(1),
            },
            room: Mutex::new(Room::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Room<T>> {
        self.room.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts waiting requests while there are free slots.
    fn dispatch(&self, room: &mut Room<T>, now: Nanos, out: &mut Vec<Verdict<T>>) {
        while !room.ready.is_empty() {
            let Some(ticket) = self.limiter.try_acquire() else {
                return;
            };
            let Some((tenant, weight, charged, item)) = room.next(now.0, &self.config, out) else {
                self.limiter
                    .release(ticket, now, Duration::ZERO, Completion::Ignored);
                return;
            };
            out.push(Verdict::Admit {
                item,
                slot: Slot {
                    ticket,
                    tenant,
                    weight,
                    charged,
                },
            });
        }
        // Nobody waits and there is room: what was used so far was nobody else's share.
        if self.limiter.inflight() < self.limiter.limit() {
            room.forgive();
        }
    }

    /// A request from `tenant` arrives. The verdicts can include it and requests that
    /// were already waiting; if it is in none of them, it waits.
    ///
    /// A tenant of weight 2 gets twice the share of one of weight 1 (0 counts as 1).
    ///
    /// ```
    /// use ratelab::admission::{AdmissionController, QueueConfig, ShedReason, Verdict};
    /// use ratelab::concurrency::Concurrency;
    /// use ratelab::Nanos;
    ///
    /// let config = QueueConfig { max_queued: 1, ..QueueConfig::default() };
    /// let room = AdmissionController::new(Concurrency::Fixed(1), config);
    /// assert!(matches!(room.arrive(Nanos(0), "a", 1, 'x')[..], [Verdict::Admit { item: 'x', .. }]));
    /// assert!(room.arrive(Nanos(0), "a", 1, 'y').is_empty());
    /// assert_eq!(
    ///     room.arrive(Nanos(0), "a", 1, 'z'),
    ///     [Verdict::Shed { item: 'z', reason: ShedReason::QueueFull }]
    /// );
    /// ```
    pub fn arrive(&self, now: Nanos, tenant: &str, weight: u32, item: T) -> Vec<Verdict<T>> {
        let mut out = Vec::new();
        let mut guard = self.lock();
        let room = &mut *guard;
        let name = match self.config.order {
            Order::Fifo => "",
            Order::FairRequests | Order::FairWork => tenant,
        };
        let key = match room.tenants.get_key_value(name) {
            Some((k, _)) => Arc::clone(k),
            None => {
                room.sweep();
                Arc::from(name)
            }
        };
        let virtual_now = room.now;
        let t = room
            .tenants
            .entry(Arc::clone(&key))
            .or_insert_with(|| Tenant {
                queue: VecDeque::new(),
                start: virtual_now,
                inflight: 0,
                mean_work: None,
                codel: CoDel::default(),
            });
        // Requests nobody waits for any more must not keep new ones out.
        while t
            .queue
            .front()
            .is_some_and(|w| now.0.saturating_sub(w.since) > self.config.max_wait)
        {
            if let Some(w) = t.queue.pop_front() {
                room.queued -= 1;
                out.push(Verdict::Shed {
                    item: w.item,
                    reason: ShedReason::MaxWait,
                });
            }
        }
        if t.queue.len() >= self.config.max_queued {
            out.push(Verdict::Shed {
                item,
                reason: ShedReason::QueueFull,
            });
        } else {
            if t.queue.is_empty() {
                room.ready.remove(&(t.start, Arc::clone(&key))); // left by the loop above
                // Time spent idle earns no credit; a debt stays.
                t.start = t.start.max(virtual_now);
                room.ready.insert((t.start, key));
            }
            t.queue.push_back(Waiting {
                since: now.0,
                weight: weight.max(1),
                item,
            });
            room.queued += 1;
        }
        self.dispatch(room, now, &mut out);
        out
    }

    /// An admitted request ended after `took` in the backend. Frees its slot, corrects
    /// what the tenant was charged, and starts waiting requests.
    ///
    /// Use [`Completion::Ignored`] for a request that never ran or was cancelled, with
    /// the time it did take.
    ///
    /// ```
    /// use ratelab::admission::{AdmissionController, QueueConfig, Verdict};
    /// use ratelab::concurrency::{Completion, Concurrency};
    /// use ratelab::Nanos;
    /// use std::time::Duration;
    ///
    /// let room = AdmissionController::new(Concurrency::Fixed(1), QueueConfig::default());
    /// let Some(Verdict::Admit { slot, .. }) = room.arrive(Nanos(0), "a", 1, 1).pop() else { panic!() };
    /// assert!(room.arrive(Nanos(0), "a", 1, 2).is_empty());
    /// let took = Duration::from_millis(3);
    /// let next = room.finish(slot, Nanos(3_000_000), took, Completion::Success);
    /// assert!(matches!(next[..], [Verdict::Admit { item: 2, .. }]));
    /// ```
    pub fn finish(
        &self,
        slot: Slot,
        now: Nanos,
        took: Duration,
        completion: Completion,
    ) -> Vec<Verdict<T>> {
        let mut out = Vec::new();
        let mut guard = self.lock();
        let room = &mut *guard;
        self.limiter.release(slot.ticket, now, took, completion);
        let work = Nanos::from_duration(took).0;
        if let Some(t) = room.tenants.get_mut(&slot.tenant) {
            t.inflight = t.inflight.saturating_sub(1);
            if completion != Completion::Ignored {
                let sample = work as f64;
                room.mean_work = learn(room.mean_work, sample);
                t.mean_work = Some(t.mean_work.map_or(sample, |m| learn(m, sample)));
            }
            if self.config.order == Order::FairWork {
                let actual = work / u64::from(slot.weight);
                let start = t.start.saturating_add(actual).saturating_sub(slot.charged);
                room.restart(&slot.tenant, start);
            }
        }
        self.dispatch(room, now, &mut out);
        out
    }

    /// The current concurrency limit.
    ///
    /// ```
    /// use ratelab::admission::{AdmissionController, QueueConfig};
    /// use ratelab::concurrency::Concurrency;
    /// let room = AdmissionController::<()>::new(Concurrency::Fixed(3), QueueConfig::default());
    /// assert_eq!(room.limit(), 3);
    /// ```
    pub fn limit(&self) -> usize {
        self.limiter.limit()
    }

    /// Requests admitted and not finished.
    ///
    /// ```
    /// use ratelab::admission::{AdmissionController, QueueConfig};
    /// use ratelab::concurrency::Concurrency;
    /// use ratelab::Nanos;
    /// let room = AdmissionController::new(Concurrency::Fixed(3), QueueConfig::default());
    /// let _running = room.arrive(Nanos(0), "a", 1, ());
    /// assert_eq!(room.inflight(), 1);
    /// ```
    pub fn inflight(&self) -> usize {
        self.limiter.inflight()
    }

    /// Requests waiting.
    ///
    /// ```
    /// use ratelab::admission::{AdmissionController, QueueConfig};
    /// use ratelab::concurrency::Concurrency;
    /// use ratelab::Nanos;
    /// let room = AdmissionController::new(Concurrency::Fixed(1), QueueConfig::default());
    /// let _running = room.arrive(Nanos(0), "a", 1, ());
    /// assert!(room.arrive(Nanos(0), "a", 1, ()).is_empty());
    /// assert_eq!(room.queued(), 1);
    /// ```
    pub fn queued(&self) -> usize {
        self.lock().queued
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const MS: u64 = 1_000_000;

    fn config(order: Order) -> QueueConfig {
        QueueConfig {
            order,
            ..QueueConfig::default()
        }
    }

    /// A config whose waits are never too long, for tests about order alone.
    fn patient(order: Order) -> QueueConfig {
        QueueConfig {
            order,
            target: Duration::from_secs(3_600),
            interval: Duration::from_secs(3_600),
            max_wait: Duration::from_secs(3_600),
            max_queued: usize::MAX,
        }
    }

    /// Splits verdicts into admitted `(item, slot)` and shed `(item, reason)`.
    #[allow(clippy::type_complexity)]
    fn split<T>(v: Vec<Verdict<T>>) -> (Vec<(T, Slot)>, Vec<(T, ShedReason)>) {
        let (mut admitted, mut shed) = (Vec::new(), Vec::new());
        for x in v {
            match x {
                Verdict::Admit { item, slot } => admitted.push((item, slot)),
                Verdict::Shed { item, reason } => shed.push((item, reason)),
            }
        }
        (admitted, shed)
    }

    /// Keeps every tenant's queue full on one slot and returns how many requests each
    /// got through. Tenants are `(name, weight, milliseconds per request)`.
    fn shares(order: Order, tenants: &[(&'static str, u32, u64)], served: usize) -> Vec<usize> {
        let room = AdmissionController::new(Concurrency::Fixed(1), patient(order));
        let mut running = Vec::new();
        for _ in 0..served {
            for (i, &(name, weight, _)) in tenants.iter().enumerate() {
                running.extend(split(room.arrive(Nanos(0), name, weight, i)).0);
            }
        }
        let (mut now, mut done) = (0, vec![0; tenants.len()]);
        for _ in 0..served {
            let (i, slot) = running.pop().expect("the queues are never empty");
            now += tenants[i].2 * MS;
            done[i] += 1;
            let took = Duration::from_millis(tenants[i].2);
            running.extend(split(room.finish(slot, Nanos(now), took, Completion::Success)).0);
        }
        done
    }

    #[test]
    fn equal_tenants_share_equally() {
        for order in [Order::FairRequests, Order::FairWork] {
            let done = shares(order, &[("a", 1, 5), ("b", 1, 5), ("c", 1, 5)], 300);
            assert!(done.iter().all(|&n| n.abs_diff(100) <= 2), "{done:?}");
        }
    }

    #[test]
    fn weights_scale_the_share() {
        for order in [Order::FairRequests, Order::FairWork] {
            let done = shares(order, &[("a", 3, 5), ("b", 1, 5)], 400);
            assert!(done[0].abs_diff(300) <= 4, "{order:?}: {done:?}");
        }
    }

    #[test]
    fn fair_work_counts_time_and_fair_requests_counts_requests() {
        // "heavy" needs four times the backend time per request.
        let tenants = [("heavy", 1, 20), ("light", 1, 5)];
        let by_request = shares(Order::FairRequests, &tenants, 500);
        assert!(by_request[0].abs_diff(by_request[1]) <= 2, "{by_request:?}");
        let by_work = shares(Order::FairWork, &tenants, 500);
        assert!(by_work[1].abs_diff(4 * by_work[0]) <= 12, "{by_work:?}");
    }

    #[test]
    fn fifo_ignores_tenants() {
        let room = AdmissionController::new(Concurrency::Fixed(1), patient(Order::Fifo));
        let (mut running, _) = split(room.arrive(Nanos(0), "a", 1, 0));
        for (i, t) in ["a", "a", "b", "a"].iter().enumerate() {
            assert!(room.arrive(Nanos(1), t, 1, i + 1).is_empty());
        }
        for expected in 0..5 {
            let (item, slot) = running.pop().unwrap();
            assert_eq!(item, expected);
            running = split(room.finish(slot, Nanos(2), Duration::ZERO, Completion::Success)).0;
        }
        assert_eq!((room.inflight(), room.queued()), (0, 0));
    }

    #[test]
    fn time_spent_idle_earns_no_credit() {
        let room = AdmissionController::new(Concurrency::Fixed(1), patient(Order::FairRequests));
        let mut running = Vec::new();
        for _ in 0..100 {
            running.extend(split(room.arrive(Nanos(0), "busy", 1, "busy")).0);
        }
        let finish = |running: &mut Vec<(&'static str, Slot)>| {
            let (item, slot) = running.pop().unwrap();
            running
                .extend(split(room.finish(slot, Nanos(0), Duration::ZERO, Completion::Success)).0);
            item
        };
        for _ in 0..50 {
            finish(&mut running);
        }
        // A newcomer with a long queue takes turns; it does not catch up on 50 requests.
        for _ in 0..50 {
            assert!(room.arrive(Nanos(0), "new", 1, "new").is_empty());
        }
        let next: Vec<_> = (0..20).map(|_| finish(&mut running)).collect();
        let new = next.iter().filter(|&&t| t == "new").count();
        assert!((9..=11).contains(&new), "{next:?}");
    }

    #[test]
    fn a_burst_is_served_and_a_standing_queue_is_shed() {
        // One slot, 4 ms per request: a queue of n waits about 4n ms.
        let run = |per_tick: &dyn Fn(u64) -> usize| {
            let room = AdmissionController::new(Concurrency::Fixed(1), config(Order::Fifo));
            let (mut running, mut shed) = (Vec::new(), 0);
            for tick in 0..250u64 {
                let now = Nanos(tick * 4 * MS);
                if let Some((_, slot)) = running.pop() {
                    let took = Duration::from_millis(4);
                    let (a, s) = split(room.finish(slot, now, took, Completion::Success));
                    running.extend(a);
                    shed += s.len();
                }
                for _ in 0..per_tick(tick) {
                    let (a, s) = split(room.arrive(now, "t", 1, ()));
                    running.extend(a);
                    shed += s.len();
                }
            }
            shed
        };
        assert_eq!(
            run(&|t| if t == 10 { 15 } else { 0 }),
            0,
            "a burst of 60 ms"
        );
        let shed = run(&|_| 2);
        assert!(
            (200..=250).contains(&shed),
            "half of 500 is too much: {shed}"
        );
    }

    #[test]
    fn one_tenants_standing_queue_does_not_shed_another() {
        let room = AdmissionController::new(Concurrency::Fixed(1), config(Order::FairWork));
        let mut running: Vec<(&str, Slot)> = Vec::new();
        let mut shed = BTreeMap::new();
        for tick in 0..2_000u64 {
            let now = Nanos(tick * MS);
            let mut verdicts = Vec::new();
            if tick % 4 == 0
                && let Some((_, slot)) = running.pop()
            {
                let took = Duration::from_millis(4);
                verdicts.extend(room.finish(slot, now, took, Completion::Success));
            }
            // 250 requests/s of capacity: "loud" sends 1,000/s and "quiet" 50/s.
            verdicts.extend(room.arrive(now, "loud", 1, "loud"));
            if tick % 20 == 0 {
                verdicts.extend(room.arrive(now, "quiet", 1, "quiet"));
            }
            let (a, s) = split(verdicts);
            running.extend(a);
            for (t, _) in s {
                *shed.entry(t).or_insert(0) += 1;
            }
        }
        assert_eq!(shed.get("quiet"), None, "{shed:?}");
        assert!(shed["loud"] > 1_000, "{shed:?}");
    }

    #[test]
    fn nothing_waits_longer_than_max_wait() {
        let room = AdmissionController::new(Concurrency::Fixed(1), config(Order::FairWork));
        let (mut running, _) = split(room.arrive(Nanos(0), "a", 1, 0));
        assert!(room.arrive(Nanos(0), "a", 1, 1).is_empty());
        assert!(room.arrive(Nanos(0), "b", 1, 2).is_empty());
        // "a" sends again after its first waiting request ran out of time...
        let late = Nanos(101 * MS);
        assert_eq!(
            room.arrive(late, "a", 1, 3),
            [Verdict::Shed {
                item: 1,
                reason: ShedReason::MaxWait
            }]
        );
        // ...and "b" is found out when the slot is free.
        let (_, slot) = running.pop().unwrap();
        let took = Duration::from_millis(101);
        let (admitted, shed) = split(room.finish(slot, late, took, Completion::Success));
        assert_eq!(shed, [(2, ShedReason::MaxWait)]);
        assert_eq!(admitted[0].0, 3);
        assert_eq!((room.inflight(), room.queued()), (1, 0));
    }

    #[test]
    fn a_cancelled_request_is_refunded() {
        let room = AdmissionController::new(Concurrency::Fixed(1), patient(Order::FairWork));
        let (mut running, _) = split(room.arrive(Nanos(0), "a", 1, "a"));
        for t in ["a", "b"] {
            assert!(room.arrive(Nanos(0), t, 1, t).is_empty());
        }
        // "a" never ran, so it is still level with "b" and first by name.
        let (_, slot) = running.pop().unwrap();
        let (next, _) = split(room.finish(slot, Nanos(0), Duration::ZERO, Completion::Ignored));
        assert_eq!(next[0].0, "a");
    }

    #[test]
    fn idle_tenants_are_forgotten() {
        let room = AdmissionController::new(Concurrency::Fixed(1), config(Order::FairWork));
        for i in 0..10_000u64 {
            let now = Nanos(i * MS);
            let (mut a, _) = split(room.arrive(now, &format!("t{i}"), 1, ()));
            let (_, slot) = a.pop().unwrap();
            let done = room.finish(slot, now, Duration::from_micros(500), Completion::Success);
            assert!(done.is_empty());
        }
        let tracked = room.lock().tenants.len();
        assert!(tracked <= 2 * MIN_SWEEP, "{tracked} tenants tracked");
    }

    #[test]
    fn a_flood_of_one_off_tenants_is_bounded() {
        // One long request keeps the only slot, so nothing is ever forgiven for being idle.
        let mut c = config(Order::FairWork);
        c.max_wait = Duration::ZERO;
        let room = AdmissionController::new(Concurrency::Fixed(1), c);
        let (mut running, _) = split(room.arrive(Nanos(0), "t", 1, ()));
        for i in 1..200_000u64 {
            let (a, _) = split(room.arrive(Nanos(i), &format!("t{i}"), 1, ()));
            assert!(a.is_empty());
            let (_, slot) = running.pop().unwrap();
            let took = Duration::from_millis(1);
            running = split(room.finish(slot, Nanos(i), took, Completion::Success)).0;
        }
        let tracked = room.lock().tenants.len();
        assert!(tracked <= 2 * MAX_IDLE, "{tracked} tenants tracked");
    }

    /// Random arrivals and completions: every request gets exactly one verdict, the limit
    /// holds, no slot is free while something waits, and the bookkeeping ends at zero.
    #[test]
    fn invariants_hold_under_random_traffic() {
        for (seed, order) in [Order::Fifo, Order::FairRequests, Order::FairWork]
            .into_iter()
            .cycle()
            .take(30)
            .enumerate()
        {
            let mut state = seed as u64 + 1;
            let mut random = |n: u64| {
                // xorshift64: enough to shuffle a test
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state % n
            };
            let mut c = config(order);
            c.max_queued = 20;
            let room = AdmissionController::new(Concurrency::Fixed(4), c);
            let mut running: Vec<(usize, Slot)> = Vec::new();
            let mut verdicts = vec![0; 3_000];
            let (mut now, mut sent) = (0, 0);
            while sent < verdicts.len() || !running.is_empty() {
                now += random(3 * MS);
                let out = if sent < verdicts.len() && (running.is_empty() || random(3) > 0) {
                    let tenant = format!("t{}", random(5));
                    sent += 1;
                    room.arrive(Nanos(now), &tenant, random(3) as u32, sent - 1)
                } else {
                    let (_, slot) = running.swap_remove(random(running.len() as u64) as usize);
                    let how = [
                        Completion::Success,
                        Completion::Dropped,
                        Completion::Ignored,
                    ][random(3) as usize];
                    room.finish(slot, Nanos(now), Duration::from_nanos(random(9 * MS)), how)
                };
                let (a, s) = split(out);
                for i in a.iter().map(|x| x.0).chain(s.iter().map(|x| x.0)) {
                    verdicts[i] += 1;
                }
                running.extend(a);
                assert_eq!(room.inflight(), running.len());
                assert!(running.len() <= 4);
                assert!(running.len() == 4 || room.queued() == 0, "a slot is wasted");
                let r = room.lock();
                assert_eq!(r.queued, r.tenants.values().map(|t| t.queue.len()).sum());
                let waiting = r.tenants.values().filter(|t| !t.queue.is_empty()).count();
                assert_eq!(r.ready.len(), waiting);
            }
            assert!(verdicts.iter().all(|&n| n == 1), "{order:?}");
        }
    }
}
