# Guide

Everything the [README](../README.md) leaves out: what each part does, how to run it,
and how the project is tested. Measured results live in
[results/RESULTS.md](../results/RESULTS.md) and the
[report](report/the-price-of-exactness.md).

## Contents

- [Features](#features)
- [Playground](#playground)
- [Running it](#running-it)
- [Reproducing the numbers](#reproducing-the-numbers)
- [Testing](#testing)
- [Tech stack](#tech-stack)
- [Contributing](#contributing)

## Features

#### Algorithms (in-process, `ratelab`)

| Algorithm | How it works | Trade-off |
|-----------|--------------|-----------|
| **Token Bucket** | Tokens refill at a constant rate; each request spends its cost | Allows bursts up to the bucket size |
| **Leaky Bucket** | Requests fill a bucket that drains at a constant rate | Smooths bursts; bursty traffic gets rejected |
| **Fixed Window** | Counts usage per fixed time window | Simplest; can admit a burst above the limit around a window boundary |
| **Sliding Window** | Stores each admitted request in the window | Exact limit, but memory grows with the limit |
| **GCRA** | Tracks one theoretical arrival time per key | Same decisions as the token bucket, one number of state per key |

How they behave:

- **One API:** `check(&self, key, cost)` returns a `Decision` with `allowed`,
  `remaining`, `reset_after` and `retry_after`.
- **Thread-safe:** limiters take `&self` and keep per-key state in a `DashMap`, so one
  instance can be shared across threads. State is **not** shared between processes.
- **Injected time:** algorithms read time from a `Clock`. Tests use `ManualClock`
  and never sleep.
- **Exact integer arithmetic:** the same inputs give the same decisions on every
  platform, including WebAssembly.
- **Shared conformance suite:** every algorithm must pass the same tests
  (`crates/core/tests/conformance.rs`), including an exact `retry_after` and a
  multi-threaded no-over-admission check.

#### Shared through Redis (`drl-redis-store`)

`RedisRateLimiter` keeps a token bucket per key in Redis, so every node that talks
to the same Redis enforces one shared limit.

- **One multiplexed connection** per limiter, reconnecting automatically.
- **EVALSHA:** the Lua script ([`scripts/token_bucket.lua`](../crates/redis-store/scripts/token_bucket.lua))
  is sent by hash; the full script only goes over the wire again after `NOSCRIPT`.
- **Redis `TIME`:** the script reads Redis's clock, not the application server's,
  so nodes with skewed clocks still agree.
- **Exact integers:** token amounts are scaled by the window in microseconds and
  kept below 2^53, so Lua's doubles never round.
- **Circuit breaker:** `GuardedLimiter` wraps the store in a closed / open /
  half-open breaker (`ratelab::CircuitBreaker`). While Redis is down, each
  call's `FailurePolicy` decides: **fail open** (allow) or **fail closed** (deny).
- **Tested against a real Redis** started by testcontainers, including an outage.

#### Coordination strategies (`ratelab::strategies`)

How N nodes enforce **one** limit together. Each strategy is a state machine with no
I/O: it receives requests, store replies and timer ticks, and returns decisions and
messages for a shared store (the logic Redis runs). The same code runs in the
simulator, in tests, and on the real cluster: `web-server --backend strategy
--strategy adaptive_leasing` runs a node against Redis through `scripts/store_op.lua`.

| Strategy | Talks to the store | Trade-off |
|----------|--------------------|-----------|
| `central_exact` | once per request | exact; every request waits a round trip |
| `local_split` | never | each node gets `limit / N`; wrong when traffic is uneven |
| `async_sync` | one sync per key every few ms | never waits; over-admits between syncs |
| `fixed_leasing` | once per fixed chunk of tokens | spends borrowed tokens locally; leftovers expire |
| `adaptive_leasing` | leases sized by demand | lease grows when used up fast, shrinks when the store is short, idle leftovers go back |

The simulator (`sim::cluster`) runs N nodes and a store over a simulated network with
delay, jitter, clock skew, timeouts and outages, from one event queue and a seed, so
every run is reproducible bit for bit. Every strategy passes a shared conformance
suite (`crates/sim/tests/strategy_conformance.rs`).

#### HTTP server (`crates/server`)

An Axum app with a Tower `RateLimitLayer` on real routes:

| Route | Policy | When Redis is down |
|-------|--------|--------------------|
| `GET /api/hello` | `public` | fails open |
| `POST /api/orders` | `orders` | fails closed |
| `GET /health`, `GET /metrics` | not limited | |

Every limited response carries the IETF draft headers
([draft-ietf-httpapi-ratelimit-headers](https://datatracker.ietf.org/doc/draft-ietf-httpapi-ratelimit-headers/)):

```text
RateLimit-Policy: "public";q=100;w=1
RateLimit: "public";r=99;t=1
Retry-After: 1                       (on 429 only)
x-drl-source: redis                  (local | redis | breaker_open | redis_error)
```

Callers are identified by the `x-api-key` header, else their IP. Time values are
rounded **up** to whole seconds, so a client that waits `Retry-After` never retries
too early. `/metrics` exports Prometheus counters and a decision-time histogram
(through the `metrics` crate).

##### Token limits for LLM traffic

An LLM request costs its prompt tokens, known on arrival, and its answer's tokens,
known only when the answer has finished streaming. `ratelab::tokens` keeps an input
and an output budget per tenant, charges tokens times a per-model weight (so a large
model can cost more per token), and offers three ways to charge for the answer:

| Accounting | At admission | When the answer is done |
|---|---|---|
| `estimate_only` | a learned estimate | nothing |
| `reserve_max` | the request's `max_tokens` | refund what was not used |
| `admit_then_reconcile` | a learned estimate | charge or refund the difference; a shortfall is debt, and the tenant waits until the refill repays it |

```bash
cargo run -p server --bin web-server -- --llm --token-accounting admit_then_reconcile
curl -N -H 'x-api-key: alice' -d '{"model":"small","prompt_tokens":120,"max_tokens":200}' \
     localhost:3001/v1/completions
```

`--llm` serves a mock model at `POST /v1/completions` that streams one server-sent
event per token. `TokenLimitLayer` counts the tokens as they stream back and reconciles
when the stream ends, or when the client hangs up, so a client pays for exactly what
it received.

##### Overload protection

A rate limit caps requests per window, but it cannot see a backend slow down: it keeps
admitting the same rate, queues grow past the clients' deadlines, and the backend
spends its time on answers nobody waits for. `ConcurrencyLimitLayer` caps requests
**in flight** instead and answers `503` at once above the limit. The limit can be
static or adapt to what each finished request reports:

- **AIMD:** +1 while the limit is in use, ×0.9 on a timeout or `5xx`;
- **Gradient2:** shrinks when recent latency rises above 1.5× its long-term average.

```bash
cargo run -p server --bin web-server -- --concurrency gradient2   # or aimd, fixed:64, off
```

The layer sits outside the rate limit (a shed request spends no quota) and reports the
current limit in `x-drl-concurrency-limit`. Both algorithms follow Netflix's
`concurrency-limits` library and live in `ratelab::concurrency`, with no I/O.

A concurrency limit protects the backend, not the callers from each other: one that sends
ten times more requests also takes ten times more of the free places. Add `--fair`, and
requests above the limit wait briefly instead, in a queue per caller (`AdmissionLayer`,
`ratelab::admission`):

```bash
cargo run -p server --bin web-server -- --concurrency gradient2 --fair
```

- **Who goes next:** the caller that has used the least of the backend's time (start-time
  fair queueing). A request is charged its caller's average at first and corrected when it
  finishes.
- **Who has waited too long:** once a caller's queue is *standing* (its shortest wait stays
  above 5 ms for 100 ms), its requests that waited over 10 ms are shed. This is CoDel as
  servers use it (Facebook's folly library). A short burst is let through.

Callers are told apart by API key or address, so the keys must be ones a caller cannot make
up: somebody who can invent new keys gets a new share with each.

#### Other

- **Simulator** (`crates/sim`): seeded, deterministic traffic (steady Poisson, on/off,
  heavy-tailed Pareto, diurnal ramp, flash crowd, the fixed-window boundary attack)
  replayed through any limiter, identical on every platform
- **WebAssembly bindings** (`crates/wasm`): the same algorithms, compiled for the
  browser, for the upcoming playground

#### Workspace layout

| Crate | What it holds |
|-------|---------------|
| `crates/core` (`ratelab`, [on crates.io](https://crates.io/crates/ratelab)) | Algorithms, coordination strategies, concurrency limits, token budgets, `Clock`, `Decision`, circuit breaker, unit newtypes. No I/O. |
| `crates/redis-store` (`drl-redis-store`) | Redis token bucket (Lua, EVALSHA, Redis `TIME`) and `GuardedLimiter` |
| `crates/server` | Axum server with the Tower layer (`web-server`, serves the built playground), demo binary (`demo`) |
| `crates/sim` | Deterministic traffic scenarios and the multi-node cluster simulator |
| `crates/wasm` | wasm-bindgen bindings: live limiter, traffic, lab traces, cluster simulator, log replay |
| `crates/bench` | Exact oracle, measurement suite, load generator, RESULTS.md writer, Criterion benches |
| `crates/cli` (`ratelab-cli`) | The `ratelab` command: simulate, replay a log, quick benchmark |
| `examples/axum-api` | A small Axum API using the published crate: a rate limit per API key and a concurrency limit |
| `deploy/` | Dockerfile and Docker Compose: 3 nodes, Redis, load generator |
| `web/` | The playground: Vite + TypeScript + the WebAssembly module, deployed to GitHub Pages |

## Playground

**[azzs11.github.io/RateLab](https://azzs11.github.io/RateLab/)**

The playground runs the project's own Rust code in the browser (compiled to
WebAssembly), so every number it shows is computed live by the library, or comes from
the benchmark's result files.

It reads as a short paper with live figures: the controls are the underlined words
in its sentences (drag a number, pick a word), so the question and the knob that
changes it are the same text.

| Page | What you can do |
|------|-----------------|
| **Essay** | The argument in seven sections: the boundary attack, five algorithms, a cluster, the price of exactness, overload, what went wrong, and how to use it, each with a live figure |
| **Lab** | One algorithm, or two side by side, on any traffic and limit; play and scrub through every decision and the algorithm's state: the bucket level, the window counter, the sliding log, GCRA's theoretical arrival time |
| **Cluster** | 2 to 8 nodes sharing one limit with any coordination strategy; change delay, clock skew and traffic skew, cut the store off, and watch admission error against a perfectly coordinated limiter |
| **Explorer** | The benchmark's Pareto chart (store calls against admission error); select any point to replay that configuration in the cluster instrument |
| **Overload** | A backend with limited capacity behind no limit, a static limit, AIMD and Gradient2; change its workers, service time, deadline and load, and watch goodput and the limit each algorithm settles on |
| **Replay** | Drop an access log (CSV, JSON Lines or nginx/Apache combined). It is replayed through every algorithm and strategy **inside the page**, nothing is uploaded, and you get the smallest limit that keeps blocking under your target |
| **Results** | Every result file as tables, with the machine and commit each was measured on |

<p align="center">
  <img src="screenshots/playground-story.png" width="49%" alt="The essay: title, contents in the margin and the first section with its live figure" />
  <img src="screenshots/playground-cluster.png" width="49%" alt="The cluster instrument in dark mode during a store outage" />
</p>

Built for everyone: light and dark themes, full keyboard control, screen-reader
labels for every figure, and stepped frames instead of animation when the system asks
for reduced motion. Checked by Playwright and axe in CI on desktop and mobile.

```bash
just play     # development server on http://localhost:5173
just site     # production build into web/dist; `just serve` then serves it on :3001
```

Building it needs the wasm32 target and `wasm-bindgen-cli` at the crate's version:
`rustup target add wasm32-unknown-unknown` and
`cargo install wasm-bindgen-cli --version 0.2.130 --locked`.

## Running it

### Prerequisites

- Rust 1.89 or newer via [rustup](https://rustup.rs/) (the minimum is checked in CI)
- Docker (optional): for the Redis tests and the 3-node cluster
- [just](https://github.com/casey/just) (optional): `cargo install just --locked`
- Node.js 24 (optional): for the playground in `web/`

### Build from source

```bash
git clone https://github.com/azzs11/RateLab.git
cd RateLab

cargo build --release
cargo test --workspace

cargo run -p server --bin demo        # terminal demo of every algorithm
cargo run -p server --bin web-server  # API on http://localhost:3001
```

### Basic usage

```rust
use ratelab::{Cost, RateLimitConfig, RateLimiter, TokenBucket};

// 100 requests per second
let config = RateLimitConfig::per_second(100)?;
let limiter = TokenBucket::new(config);

let decision = limiter.check("user_123", Cost::ONE);
if decision.allowed {
    println!("Request allowed, {} left", decision.remaining.0);
} else {
    println!("Rate limited, retry in {:?}", decision.retry_after);
}
```

`limiter` takes `&self`, so you can wrap it in an `Arc` and share it across threads.
Pick an algorithm at runtime with `"gcra".parse::<Algorithm>()?.build(config, clock)`.

### Testing with a manual clock

```rust
use ratelab::{Cost, Gcra, ManualClock, RateLimitConfig, RateLimiter};

let clock = ManualClock::new();
let limiter = Gcra::with_clock(RateLimitConfig::per_second(2)?, &clock);

assert!(limiter.check("k", Cost(2)).allowed);
let denied = limiter.check("k", Cost::ONE);
assert!(!denied.allowed);

clock.advance(denied.retry_after.unwrap()); // no sleeping
assert!(limiter.check("k", Cost::ONE).allowed);
```

### Shared through Redis

```rust
use ratelab::{BreakerConfig, CircuitBreaker, Cost, FailurePolicy, MonotonicClock, RateLimitConfig};
use drl_redis_store::{GuardedLimiter, RedisRateLimiter};
use std::time::Duration;

let config = RateLimitConfig::per_second(1000)?;
let store = RedisRateLimiter::connect("redis://127.0.0.1/", config).await?;
let breaker = CircuitBreaker::new(BreakerConfig::new(5, Duration::from_secs(1))?, MonotonicClock::new());
let limiter = GuardedLimiter::new(store, breaker);

let checked = limiter.check("global_api_key", Cost::ONE, FailurePolicy::FailClosed).await;
println!("allowed: {} (decided by {:?})", checked.decision.allowed, checked.source);
```

### Server with Redis

```bash
docker run --rm -p 6379:6379 redis:7.4-alpine
cargo run -p server --bin web-server -- --backend redis --limit 100 --window-ms 1000

curl -i -H 'x-api-key: alice' localhost:3001/api/hello
```

Every flag can also be set by environment variable (`DRL_BACKEND`, `DRL_LIMIT`, ...);
`--help` lists them.

## Reproducing the numbers

```bash
just results
```

One command runs everything and rewrites [results/RESULTS.md](../results/RESULTS.md)
and the README's results:

1. `cargo run -p bench --release -- local`: in-process accuracy, latency,
   throughput and fairness (`results/local.json`);
2. `cargo run -p bench --release --bin memory`: bytes per key (`results/memory.json`);
3. `cargo run -p bench --release -- strategies`: the five coordination strategies on
   1, 3 and 8 simulated nodes, plus clock skew, store outage and traffic shift
   (`results/strategies.json`);
4. `just traces`: **real traffic**: a public request log (NASA KSC, 1995) downloaded
   into memory, checked against a pinned SHA-256 and replayed through every algorithm
   and strategy (`results/traces.json`); nothing is saved;
5. `just cluster`: 3 nodes + Redis + load generator in Docker Compose
   (`results/cluster.json`);
6. `just cluster-strategies`: **every strategy on the real cluster** with Redis as the
   shared store, and the simulator fed the same recorded requests
   (`results/real_strategies.json`);
7. `cargo run -p bench --release -- overload`: **overload**: no limit, a static limit,
   AIMD and Gradient2 in front of a backend with limited capacity, during a load ramp
   and a capacity change, in the simulator and on the real Tower layer with the same
   requests (`results/overload.json`, about 5 minutes);
8. `cargo run -p bench --release -- fairness`: **overload with tenants**: rate limits,
   concurrency limits, CoDel and fair queues when ten tenants share that backend and one
   floods it, sends heavy requests, or the backend shrinks (`results/fairness.json`,
   about 3 minutes);
9. `cargo run -p bench --release -- llm`: **LLM tokens**: estimate-only, reserve-max
   and admit-then-reconcile on real requests from the Azure LLM inference trace
   (downloaded into memory, never saved) and on synthetic requests, plus a real-time
   check through the server's layer (`results/llm.json`, about 3 minutes);
10. `cargo run -p bench --release -- report`: the Markdown and the charts, from the JSON
    files only.

Everything a run needs is removed as soon as it finishes: the downloaded log only ever
lives in memory, and each Docker run removes its containers, networks, volumes and
images. `just clean` frees the rebuildable caches (Rust build output and Docker's build
cache).

**Method.**

- **Accuracy:** measured against an exact oracle, a plain log per key that admits a
  request only if the key stays within its limit in every window-long span. The
  oracle shares no code with the library.
- **Strategies:** admission error counts units admitted above (or missing below) one
  perfectly coordinated token bucket, per key and per window. RESULTS.md lists every
  configuration where adaptive leasing is beaten.
- **Scenarios:** seeded, so accuracy numbers are reproducible bit for bit.
- **Latency and throughput:** warmed up, then repeated; the tables show mean and
  min–max.
- **Overload:** goodput counts answers `200` within the deadline, as a share of what
  the backend could have served; latency is for those answers.
- **Overload with tenants:** everything is counted in backend time, not requests. A
  tenant's fair share is worked out per second (max-min) from what every tenant asked for.
- **Machine:** every result file records the machine, OS, rustc and commit it was
  measured on.

Criterion micro-benchmarks for regression checks: `cargo bench -p bench`.

## Testing

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check

# Starts Redis containers with testcontainers (needs Docker; CI runs these on every push)
cargo test --workspace -- --ignored

# The playground: types, log parser, end-to-end and accessibility (after `just site`)
just test-web
```

No test sleeps: time-dependent tests drive a `ManualClock`, and the Redis outage
test pauses Redis with `CLIENT PAUSE` instead of waiting.

## Tech stack

- **Rust** (2024 edition): library, server, benchmark
- **DashMap**: thread-safe per-key state
- **Redis** (`redis` crate, Lua scripting): shared state across nodes
- **Axum** and **Tower**: HTTP server and rate limit middleware
- **metrics** with the Prometheus exporter: metrics
- **testcontainers** and **Docker Compose**: real Redis in tests, 3-node cluster
- **wasm-bindgen**: WebAssembly bindings
- **Vite** and **TypeScript**: the playground, with no UI framework; charts drawn
  directly on canvas and SVG
- **Playwright** and **axe-core**: end-to-end and accessibility tests

## Contributing

1. Fork the repository
2. Create a feature branch (`git checkout -b feature/my-change`)
3. Make sure `just test` passes (or `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo fmt --all -- --check`)
4. Open a pull request
