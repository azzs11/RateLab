# Research notes: open questions from recent papers, and what Ratelab answers

This file records which open problems from the 2021–2026 literature Ratelab takes on,
how each one maps to code, and what the measurements say. Every number below is
copied from [results/RESULTS.md](../results/RESULTS.md), which `just results`
regenerates. If they ever disagree, RESULTS.md is right and this file is stale.

## How the claims are made reliable

A claim is only as strong as the base it stands on. These are the rules the bench
follows, and the checks that enforce them:

| Rule | How it is enforced |
|---|---|
| Every number comes from code in the repo | `just results` writes `results/*.json`, RESULTS.md, the README block and the report. A test fails if the report is stale. |
| Reproducible bit for bit | Time is injected (`Clock`). The simulators are seeded discrete-event loops, and every result file records its seed count, commit and machine. |
| Compared with ground truth, not with another heuristic | An exact oracle for the request limits, and for LLM tokens an oracle that knows every answer's length in advance. The single-node cluster model is tested to make *exactly* the single limiter's decisions. |
| Spread, not single runs | 10 seeds per simulated configuration (5 before this round). Values are `mean ±h`, where `h` is the half-width of the 95% confidence interval (Student's t). |
| A comparison is a claim only if it is significant | `stats::paired` runs an exact sign-flip permutation test on per-seed differences, with the same seeds and the same arrivals on both sides. "Where adaptive leasing loses" and every quantile comparison report it. With 10 seeds the smallest possible p is 2/1024 ≈ 0.002. |
| Invariants hold for all inputs, not only the ones we picked | Property-based tests (proptest, with shrinking) cover: each algorithm's window bound and exact `retry_after`; the sliding window matching an independent oracle; reserve-max never overspending; reconcile and quantile modes charging exactly the true output, also from 8 threads; and the global budget holding on random networks with delay, jitter, skew, outages, partitions and crashes. |
| No undefined behaviour | Miri runs the core library's tests in CI (the crate forbids `unsafe`, but DashMap uses it). |
| Untrusted input never crashes the tool | The log parser is fuzzed with proptest: arbitrary and almost-valid logs, 20,000 cases per CI run. |
| Coverage | `cargo llvm-cov` with a 90% line gate on the core crate (93.7% at the time of writing). |
| Supply chain | `cargo deny` (advisories, licenses, sources) in CI. |
| The simulator matches reality | Every strategy runs on a real 3-node Redis cluster and in the simulator, on the same recorded requests (largest gap reported in RESULTS.md). The LLM simulator is checked against the real Tower layer. |

## Sources and how they were read

This environment could not open arxiv.org, usenix.org or datatracker.ietf.org. The
"open question" column below therefore comes from abstracts, search-engine excerpts
of the papers, and the papers' own text where a mirror showed it. Read the original
before citing any of it in writing.

| Paper | Year, venue | Open question or gap it states | What Ratelab does |
|---|---|---|---|
| Sheng et al., *Fairness in Serving Large Language Models* (VTC) | 2024, OSDI | Future work: run the virtual token counter for many replicas behind one dispatcher, which needs the counters synchronised; auto-scaling may need a hierarchical counter. | **Gap 2:** `sim::token_cluster` shares per-tenant token budgets across N gateways with four synchronisation strategies, cost known only after streaming. |
| *Prediction-Assisted Pricing and Admission for LLM APIs with Stochastic Token Consumption* (arXiv 2609.00710) | 2026 | Reserving the worst-case token envelope is overly conservative. Planning on the expected value needs a separate guard against rare long answers. Leaves an empirical protocol on real logs as next work. | **Gap 1:** `Accounting::ReserveQuantile` reserves a learned percentile, a tunable point between the mean and the maximum, measured on the real Azure trace. |
| *Dispatch Control for Priority-Based, Multi-Tenant Workflows under Multi-Resource External Rate Limits* (arXiv 2611.02926) | 2026 | Before a response arrives, token cost is only an input-based estimate. Adapting to drifting or provider-reported limits is not covered. | The quantile estimator learns from the answers seen, and decays every 4,096 answers to follow drift. Changing limits are still open (see below). |
| *TokenCast: Forecasting Token Consumption During LLM Agent Execution* (arXiv 2609.35760) | 2026 | Leaves feeding forecasts into a runtime decision framework under budget constraints as future work. | A percentile reservation is the smallest such integration: a forecast quantile used directly as the admission charge. |
| *Equinox: Holistic Fair Scheduling in Serving LLMs* (arXiv 2508.16646) | 2025 | Token-count fairness alone does not capture latency or utilisation. | Not yet addressed (see "Next"). |
| Locality-aware fair scheduling in LLM serving (arXiv 2501.14312) | 2025 | VTC across GPUs loses prefix locality; proposes a distributed variant. | Related to gap 2. Ratelab measures the cost of synchronising the budget, not of scheduling. |
| Xing et al., *Rajomon: Decentralized and Coordinated Overload Control for Latency-Sensitive Microservices* | 2025, NSDI | Decentralised, market-based overload control across call graphs. | Context for the overload section (AIMD and Gradient2); not reproduced. |
| *RetryGuard* (arXiv 2511.23278); *Prioritizing Microservice Requests via Retries* (arXiv 2610.20567) | 2025–2026 | Retry storms, self-inflicted or adversarial, interacting with limits. | Not yet addressed (see "Next"). |
| Raghavan et al., *Cloud Control with Distributed Rate Limiting* | 2007, SIGCOMM | The founding accuracy-versus-communication trade-off for global limits. | The coordination-strategy benchmark is an open, reproducible measurement of exactly that trade-off. |
| *Impact of Distributed Rate Limiting on Load Distribution in a Latency-sensitive Messaging Service* (arXiv 2101.05865) | 2021 | How distributed limits penalise uneven load. | The skewed placement (80% on one node) in both the request and the token experiments. |

## Findings

### Gap 1: reserving a percentile of answer lengths

Setting: the Azure LLM inference trace (28,185 real requests, two services), 10 seeded
tenant draws, and limits chosen so that an oracle which knows every answer's length
blocks about 5%.

| Accounting | Wrongly blocked % (vs the oracle) | Overspend % | Debts | Peak debt, units |
|---|---:|---:|---:|---:|
| reserve_max | 9.17 ±0.11 | 0.000 | 0 | – |
| admit_then_reconcile | 3.86 ±0.14 | 0.000 | 339 | 1330 |
| reserve_p50 | 4.11 ±0.21 | 0.000 | 413 | 1819 |
| **reserve_p90** | **3.17 ±0.09** | 0.000 | **22** | **970** |
| reserve_p95 | 3.46 ±0.13 | 0.000 | 15 | 842 |
| reserve_p99 | 4.47 ±0.16 | 0.000 | 3 | 568 |

- **Reserving more can turn away fewer requests.** p90 wrongly blocks less than
  admit-then-reconcile, which charges the mean (p = 0.002, paired over the 10 draws).
  The reason: a debt locks the tenant out until the refill repays it. Charging the mean
  puts a tenant in debt after every long answer, about 15× more often than p90 does,
  and those lockouts cost more than the extra budget held at admission.
- The curve is U-shaped. p50 is worse than the mean (answers are heavy-tailed, so the
  median sits below the mean). p99 is worse again, because it starts to behave like
  reserve-max.
- The synthetic heavy-tailed scenario agrees: p90 2.82 ±0.06 against reconcile
  3.37 ±0.13.

### Gap 2: one token budget, three gateways

Setting: the same trace on 3 simulated nodes, 250 µs plus up to 250 µs one way to
the store. Only the output budget is enforced. Placement is uniform or skewed (80% on
one node), 10 draws.

- **Deferred reconciliation stays safe when the budget is distributed.** No strategy
  overspent in any configuration.
- **The percentile result carries over.** reserve_p90 beats admit-then-reconcile under
  every strategy and placement, for example central 3.58 ±0.12 against 4.19 ±0.09
  (uniform).
- **Leasing helps far less for tokens than for requests.** Leasing cut store
  operations by only 4–27% against central (about 1,400–1,850 against 1,907–1,917
  per 1,000 requests). On request limits it saves much more. Likely reason, not yet
  isolated: one LLM request costs a large share of a tenant's per-minute budget, so a
  lease covers few requests; and tenants' requests are seconds apart, so leftover
  leases are often returned (after 1 s idle) before they are used.
- **Async sync is the cheapest, at a measurable cost.** Reporting every second needs
  about 1,180–1,360 operations per 1,000 requests, and turns away 0.4–0.8 points more
  than central.
- **Local split collapses under skew:** 13.9–15.4% wrongly blocked, against
  3.6–4.8% for the others.

### Strengthening the existing claims

- **Coordination strategies under partitions and crashes** (new). A partition hurts
  fail-open central and leasing most: about 66% over-admission while it lasts. A crash
  loses only the few tokens the dead node held (0–7 on average) and fails at most
  0.001% of requests. Local split, unlike the others, wastes the dead node's third of
  the budget (33% under-admission while it is down).
- **"Where adaptive leasing loses" is now significance-tested.** Against fixed leasing
  over the 14 multi-node configurations, adaptive leasing used fewer store calls in 4
  (all 4 significant) and had less error in 8 (5 significant).

## Threats to validity

- The Azure trace has no user ids (tenants are a seeded Zipf draw) and no timings
  (answers stream at an assumed speed). Results may differ with real tenant identities.
- The token-cluster model enforces only the output budget, uses a fixed-delay network
  model, and has not yet been checked against a real multi-node gateway the way the
  request strategies were.
- Limits are chosen so that the oracle blocks about 5%. The ranking of the modes may
  change at much looser or tighter limits. A sweep over the target is listed under
  "Next".
- Lease size and idle return were set once (5% and 25%; 1 s), not tuned per strategy.

## Next, ranked by value to the claims

1. **Sweep the limit tightness** (oracle blocks 1%, 5%, 10%) for gap 1, and check
   whether the best percentile moves.
2. **Token-cluster against a real deployment**: run `TokenLimitLayer` on 3 nodes
   sharing Redis with the same strategies, as was done for request limits.
3. **Changing provider limits** (the gap in arXiv 2611.02926): a capacity-change
   scenario for token budgets, mirroring the overload experiment.
4. **Retry behaviour** (RetryGuard): clients that honour `Retry-After` against clients
   that retry at once, and the goodput of each.
5. **Fairness beyond token counts** (Equinox): Jain's index on tokens served per
   tenant, and on latency, for each accounting mode.
