//! Overload with tenants: who is served when a backend has too little for everybody.
//!
//! Every policy gets the **same** requests, first in the simulator ([`sim::tenants`]) and
//! then in real time on the server's own layers and backend, driven through the Axum
//! router in this process (no network), as in [`crate::overload`].

use crate::machine::Machine;
use crate::overload::{DEADLINE_MS, SERVICE_MS, WORKERS, drive};
use crate::stats::Summary;
use axum::extract::Request as HttpRequest;
use axum::http::StatusCode;
use axum::middleware::{Next, from_fn};
use axum::response::IntoResponse;
use ratelab::admission::{Order, QueueConfig};
use ratelab::concurrency::{Concurrency, ConcurrencyLimiter, Gradient2Config};
use ratelab::{Cost, Nanos, RateLimitConfig, RateLimiter, TokenBucket};
use serde::{Deserialize, Serialize};
use server::admission::AdmissionLayer;
use server::capacity::{CapacityBackend, work_router};
use server::concurrency::ConcurrencyLimitLayer;
use server::layer::caller_key;
use sim::overload::{Request, Served, Status};
use sim::tenants::{Policy, TenantLoad, TenantMetrics, Workload, measure, smooth_rate};
use std::sync::Arc;
use std::time::Duration;

/// Tenants in every scenario.
pub const TENANTS: usize = 10;

/// How long and how often.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FairnessSize {
    /// Seconds per run.
    pub run_secs: u64,
    /// Seeds in the simulator.
    pub sim_seeds: u64,
    /// Seeds on the real server.
    pub real_seeds: u64,
}

impl FairnessSize {
    /// The published sizes.
    pub fn full() -> Self {
        Self {
            run_secs: 12,
            sim_seeds: 20,
            real_seeds: 3,
        }
    }

    /// For checking the pipeline; the numbers are not meaningful.
    pub fn quick() -> Self {
        Self {
            run_secs: 3,
            sim_seeds: 1,
            real_seeds: 1,
        }
    }
}

/// A named scenario.
#[derive(Debug, Clone)]
pub struct Scenario {
    /// Short name.
    pub name: &'static str,
    /// One sentence for the report.
    pub description: String,
    /// Backend and tenants.
    pub work: Workload,
    /// Tenant 0 is the problem; report how the others fare.
    pub noisy: bool,
}

/// Requests per second the healthy backend completes when each takes [`SERVICE_MS`].
pub fn capacity_rps() -> u64 {
    WORKERS as u64 * 1_000 / SERVICE_MS
}

/// The rate limits allow this share of the capacity, %. With none to spare they are at the
/// mercy of a backend that is slightly slower than planned: the real one's timers fire
/// about a millisecond late, and at 100% its queue then grows until every answer is late.
pub const RATE_PCT: u64 = 90;

/// The scenarios for runs of `run_secs`.
pub fn scenarios(run_secs: u64) -> Vec<Scenario> {
    let run = Duration::from_secs(run_secs);
    let service = Duration::from_millis(SERVICE_MS);
    let share = capacity_rps() / TENANTS as u64;
    let base = |tenant: TenantLoad| Workload {
        duration: run,
        deadline: Duration::from_millis(DEADLINE_MS),
        workers: vec![(Duration::ZERO, WORKERS)],
        tenants: vec![tenant; TENANTS],
    };
    let steady = |rate| TenantLoad::steady(rate, service);

    let burst = Duration::from_millis(100);
    let mut spiky = vec![(Duration::ZERO, share / 2)];
    for s in 0..run_secs {
        let from = Duration::from_millis(s * 1_000 + 500);
        spiky.extend([
            (from, share / 2),
            (from, share * 3),
            (from + burst, share * 3),
            (from + burst, share / 2),
        ]);
    }

    let mut noisy = base(steady(share / 2));
    let flood = capacity_rps() * 2;
    noisy.tenants[0].load = vec![
        (Duration::ZERO, share / 2),
        (run / 3, share / 2),
        (run / 3, flood),
        (run * 2 / 3, flood),
        (run * 2 / 3, share / 2),
    ];

    let mut heavy = base(steady(share * 15 / 16));
    let (heavy_rate, heavy_service) = (share * 15 / 8, service * 4);
    heavy.tenants[0] = TenantLoad::steady(heavy_rate, heavy_service);

    let mut drop = base(steady(share * 3 / 4));
    drop.workers = vec![
        (Duration::ZERO, WORKERS),
        (run / 3, WORKERS / 2),
        (run * 2 / 3, WORKERS),
    ];

    vec![
        Scenario {
            name: "steady",
            description: "every tenant sends 1.5× its share, all the time".into(),
            work: base(steady(share * 3 / 2)),
            noisy: false,
        },
        Scenario {
            name: "bursty",
            description: "every tenant sends half its share, and once a second all of them \
                          send 3× their share for 100 ms"
                .into(),
            work: base(TenantLoad {
                load: spiky,
                service_mean: service,
            }),
            noisy: false,
        },
        Scenario {
            name: "noisy_neighbour",
            description: format!(
                "every tenant sends half its share, but for the middle third of the run one of \
                 them sends {flood} requests/s, twice what the backend can do"
            ),
            work: noisy,
            noisy: true,
        },
        Scenario {
            name: "heavy_neighbour",
            description: format!(
                "nine tenants send just under their share; the tenth sends {heavy_rate} requests/s \
                 that each take {} ms, four times as long",
                heavy_service.as_millis()
            ),
            work: heavy,
            noisy: true,
        },
        Scenario {
            name: "capacity_drop",
            description: "every tenant sends three quarters of its share; the backend loses half \
                          its workers for the middle third of the run"
                .into(),
            work: drop,
            noisy: false,
        },
    ]
}

/// The policies compared, simplest first.
pub fn policies() -> Vec<(&'static str, Policy)> {
    let adaptive = Concurrency::Gradient2(Gradient2Config::default());
    let queue = |order| {
        Policy::Queue(
            adaptive,
            QueueConfig {
                order,
                ..QueueConfig::default()
            },
        )
    };
    let rate = |per_second, policy: fn(RateLimitConfig) -> Policy| {
        // The constants give a limit above zero, so this never falls back.
        smooth_rate(per_second).map_or(Policy::Open, policy)
    };
    let allowed = capacity_rps() * RATE_PCT / 100;
    vec![
        ("none", Policy::Open),
        ("shared_rate", rate(allowed, Policy::SharedRate)),
        (
            "tenant_rate",
            rate(allowed / TENANTS as u64, Policy::TenantRate),
        ),
        ("static", Policy::Limit(Concurrency::Fixed(WORKERS))),
        ("gradient2", Policy::Limit(adaptive)),
        ("codel", queue(Order::Fifo)),
        ("fair_requests", queue(Order::FairRequests)),
        ("fair_work", queue(Order::FairWork)),
    ]
}

/// Runs `requests` through the server's own layer for `policy`, in real time.
pub async fn real_run(work: &Workload, requests: &[Request], policy: Policy) -> Vec<Served> {
    let config = work.backend();
    let backend = CapacityBackend::new(config.workers_at(Nanos(0)));
    let app = work_router(Arc::clone(&backend), config.deadline);
    let limited = |config, per_tenant: bool| {
        let bucket = Arc::new(TokenBucket::new(config));
        app.clone()
            .layer(from_fn(move |request: HttpRequest, next: Next| {
                let key = if per_tenant {
                    caller_key(&request)
                } else {
                    "everybody".to_owned()
                };
                let allowed = bucket.check(&key, Cost::ONE).allowed;
                async move {
                    if allowed {
                        next.run(request).await
                    } else {
                        StatusCode::TOO_MANY_REQUESTS.into_response()
                    }
                }
            }))
    };
    let app = match policy {
        Policy::Open => app,
        Policy::SharedRate(c) => limited(c, false),
        Policy::TenantRate(c) => limited(c, true),
        Policy::Limit(c) => app.layer(ConcurrencyLimitLayer::new(Arc::new(
            ConcurrencyLimiter::new(c),
        ))),
        Policy::Queue(c, q) => app.layer(AdmissionLayer::new(c, q)),
    };
    let mut served = drive(&app, &backend, &config, requests).await;
    // The server's deadline starts when the backend gets the request; the client's does not.
    for s in &mut served {
        if s.status == Status::Ok && s.latency > config.deadline {
            s.status = Status::Timeout;
        }
    }
    served
}

/// [`TenantMetrics`] over seeds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Agg {
    /// Useful work, % of the most possible.
    pub goodput_pct: Summary,
    /// The worst-off tenant, % of its fair share.
    pub worst_share_pct: Summary,
    /// `200`s, % of what the watched tenants sent.
    pub watched_ok_pct: Summary,
    /// p99 latency of the watched tenants' `200`s, ms.
    pub watched_p99_ms: Summary,
    /// p99.9 latency of the watched tenants' `200`s, ms.
    pub watched_p999_ms: Summary,
    /// Not answered in time, % of all requests.
    pub timeout_pct: Summary,
}

impl Agg {
    /// Summarises runs.
    pub fn of(runs: &[TenantMetrics]) -> Self {
        let s = |f: fn(&TenantMetrics) -> f64| Summary::of(&runs.iter().map(f).collect::<Vec<_>>());
        Self {
            goodput_pct: s(|m| m.goodput_pct),
            worst_share_pct: s(|m| m.worst_share_pct),
            watched_ok_pct: s(|m| m.watched_ok_pct),
            watched_p99_ms: s(|m| m.watched_p99_ms),
            watched_p999_ms: s(|m| m.watched_p999_ms),
            timeout_pct: s(|m| m.timeout_pct),
        }
    }
}

/// One policy in one scenario.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Row {
    /// Policy name.
    pub policy: String,
    /// Simulated, over `sim_seeds`.
    pub sim: Agg,
    /// Real, over `real_seeds` (absent with `--sim-only`).
    pub real: Option<Agg>,
    /// Watched tenants' `200`s, % of what they sent, per second: mean over the seeds of
    /// the real runs, or of the simulated ones without real runs.
    pub series: Vec<f64>,
}

impl Row {
    /// The real measurement if there is one.
    pub fn best(&self) -> &Agg {
        self.real.as_ref().unwrap_or(&self.sim)
    }
}

/// One scenario's results.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScenarioResult {
    /// Short name.
    pub name: String,
    /// What happens.
    pub description: String,
    /// Tenant 0 is the problem; "watched" means the others.
    pub noisy: bool,
    /// One row per policy.
    pub rows: Vec<Row>,
}

/// `results/fairness.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FairnessResults {
    /// File format version.
    pub schema: u32,
    /// Where it ran.
    pub machine: Machine,
    /// Run lengths and seeds.
    pub size: FairnessSize,
    /// Healthy backend workers.
    pub workers: usize,
    /// Tenants.
    pub tenants: usize,
    /// Mean service time of a normal request, ms.
    pub service_ms: u64,
    /// Deadline, ms.
    pub deadline_ms: u64,
    /// The scenarios.
    pub scenarios: Vec<ScenarioResult>,
}

fn mean_series(runs: &[TenantMetrics]) -> Vec<f64> {
    let seconds = runs.first().map_or(0, |m| m.watched_series.len());
    (0..seconds)
        .map(|s| runs.iter().map(|m| m.watched_series[s]).sum::<f64>() / runs.len() as f64)
        .collect()
}

/// Runs every scenario and policy. `real` adds the real-time runs, all policies of a
/// scenario side by side: they mostly wait for timers, and the simulated column shows if
/// they got in each other's way.
pub fn run(size: &FairnessSize, real: bool, step: impl Fn(&str)) -> Vec<ScenarioResult> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .ok()
        .filter(|_| real);
    let score = |sc: &Scenario, requests: &[Request], served: &[Served]| {
        measure(&sc.work, requests, served, |t| !sc.noisy || t > 0)
    };
    let mut out = Vec::new();
    for sc in scenarios(size.run_secs) {
        step(sc.name);
        let mut sim_runs = vec![Vec::new(); policies().len()];
        for seed in 1..=size.sim_seeds {
            let requests = sc.work.requests(seed);
            for (runs, (_, policy)) in sim_runs.iter_mut().zip(policies()) {
                runs.push(score(&sc, &requests, &policy.run(&sc.work, &requests)));
            }
        }
        let mut real_runs = vec![Vec::new(); policies().len()];
        if let Some(rt) = &runtime {
            for seed in 1..=size.real_seeds {
                let work = Arc::new(sc.work.clone());
                let requests = Arc::new(sc.work.requests(seed));
                let tasks: Vec<_> = policies()
                    .into_iter()
                    .map(|(_, policy)| {
                        let (work, requests) = (Arc::clone(&work), Arc::clone(&requests));
                        rt.spawn(async move { real_run(&work, &requests, policy).await })
                    })
                    .collect();
                for (runs, task) in real_runs.iter_mut().zip(tasks) {
                    if let Ok(served) = rt.block_on(task) {
                        runs.push(score(&sc, &requests, &served));
                    }
                }
            }
        }
        let rows = policies()
            .iter()
            .zip(sim_runs.iter().zip(&real_runs))
            .map(|((name, _), (sim, real))| Row {
                policy: (*name).to_owned(),
                sim: Agg::of(sim),
                real: (!real.is_empty()).then(|| Agg::of(real)),
                series: mean_series(if real.is_empty() { sim } else { real }),
            })
            .collect();
        out.push(ScenarioResult {
            name: sc.name.to_owned(),
            description: sc.description,
            noisy: sc.noisy,
            rows,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scenarios_say_what_they_do() {
        let work = |name: &str| {
            let all = scenarios(12);
            all.into_iter().find(|s| s.name == name).unwrap().work
        };
        // Worker time each tenant asks for per second; its equal share is 1.6 s.
        let asks = |w: &Workload, tenant: u32, from: u64, to: u64| {
            let used: f64 = w
                .requests(1)
                .iter()
                .filter(|r| r.tenant == tenant)
                .filter(|r| (from..to).contains(&(r.at.0 / 1_000_000_000)))
                .map(|r| r.service.as_secs_f64())
                .sum();
            used / (to - from) as f64
        };
        assert!((asks(&work("steady"), 3, 0, 12) - 2.4).abs() < 0.3);
        let noisy = work("noisy_neighbour");
        assert!((asks(&noisy, 0, 4, 8) - 32.0).abs() < 2.0);
        assert!(asks(&noisy, 0, 9, 12) < 1.2);
        assert!((asks(&noisy, 5, 0, 12) - 0.8).abs() < 0.2);
        let heavy = work("heavy_neighbour");
        assert!((asks(&heavy, 0, 0, 12) - 12.0).abs() < 1.5);
        assert!((asks(&heavy, 5, 0, 12) - 1.5).abs() < 0.2);
    }

    #[test]
    fn the_real_layers_match_the_simulator_on_a_light_load() {
        // Light load on Tokio's paused clock: nothing queues, so both sides serve
        // everything, in the time it takes the backend.
        let work = Workload {
            duration: Duration::from_secs(1),
            deadline: Duration::from_millis(DEADLINE_MS),
            workers: vec![(Duration::ZERO, WORKERS)],
            tenants: vec![TenantLoad::steady(10, Duration::from_millis(SERVICE_MS)); 2],
        };
        let requests = work.requests(1);
        for (name, policy) in policies() {
            // The rate limits read the real clock, which does not move here.
            if matches!(policy, Policy::SharedRate(_) | Policy::TenantRate(_)) {
                continue;
            }
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .unwrap();
            let real = rt.block_on(real_run(&work, &requests, policy));
            for (r, s) in real.iter().zip(policy.run(&work, &requests)) {
                assert_eq!((r.status, s.status), (Status::Ok, Status::Ok), "{name}");
                assert!(r.latency.abs_diff(s.latency) <= Duration::from_millis(2));
            }
        }
    }

    #[test]
    fn a_quick_run_has_every_row() {
        let out = run(&FairnessSize::quick(), false, |_| {});
        assert_eq!(out.len(), 5);
        for sc in &out {
            let names: Vec<_> = sc.rows.iter().map(|r| r.policy.as_str()).collect();
            assert_eq!(names, policies().iter().map(|p| p.0).collect::<Vec<_>>());
            assert!(
                sc.rows
                    .iter()
                    .all(|r| r.real.is_none() && r.series.len() == 3)
            );
        }
    }
}
