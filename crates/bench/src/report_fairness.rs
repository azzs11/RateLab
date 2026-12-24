//! The "Overload with tenants" part of RESULTS.md, its chart and its README line.

use crate::fairness::{Agg, FairnessResults, RATE_PCT, Row, ScenarioResult};
use crate::report::{capitalise, spread};
use crate::stats::Summary;
use crate::svg;
use std::fmt::Write as _;

/// File name of the chart.
pub const FAIRNESS_CHART: &str = "fairness-noisy_neighbour.svg";

/// Colour, dash pattern and width per policy in the chart (Okabe–Ito colours).
const STYLES: [(&str, &str, &str, f64); 5] = [
    ("none", "#E69F00", "9 3 2 3", 2.0),
    ("shared_rate", "#56B4E9", "2 3", 2.0),
    ("gradient2", "#CC79A7", "5 3", 2.0),
    ("codel", "#0072B2", "", 2.0),
    ("fair_work", "#009E73", "", 3.0),
];

/// What the well-behaved tenants got, second by second, next to a noisy one.
pub fn chart(f: &FairnessResults) -> Option<(String, String)> {
    let sc = f.scenarios.iter().find(|s| s.name == "noisy_neighbour")?;
    let series: Vec<svg::Series> = STYLES
        .iter()
        .filter_map(|&(name, colour, dash, width)| {
            let row = sc.rows.iter().find(|r| r.policy == name)?;
            Some(svg::Series {
                name: name.replace('_', " "),
                colour,
                dash,
                width,
                points: (0..)
                    .map(f64::from)
                    .zip(row.series.iter().copied())
                    .collect(),
            })
        })
        .collect();
    let source = if sc.rows.iter().any(|r| r.real.is_some()) {
        "real"
    } else {
        "simulated"
    };
    Some((
        FAIRNESS_CHART.to_owned(),
        svg::lines(
            &series,
            &format!(
                "A tenant floods the backend for the middle third: how the others fare ({source})"
            ),
            "Seconds",
            "Other tenants' requests served, %",
        ),
    ))
}

/// The largest gap between the real layers and the simulator, in percentage points of
/// goodput or of the worst-off tenant's share, and where it was.
pub fn sim_gap(f: &FairnessResults) -> Option<(f64, String)> {
    let mut worst: Option<(f64, String)> = None;
    for sc in &f.scenarios {
        for r in &sc.rows {
            let Some(real) = &r.real else { continue };
            let gap = [
                (&real.goodput_pct, &r.sim.goodput_pct),
                (&real.worst_share_pct, &r.sim.worst_share_pct),
            ]
            .iter()
            .map(|(a, b)| (a.mean - b.mean).abs())
            .fold(0.0, f64::max);
            if worst.as_ref().is_none_or(|w| gap > w.0) {
                worst = Some((gap, format!("{}, {}", sc.name, r.policy)));
            }
        }
    }
    worst
}

/// Every policy that beat `fair_work` by at least a point, or 5 ms, in this scenario.
fn beaten_by(sc: &ScenarioResult) -> Vec<String> {
    let Some(fair) = sc.rows.iter().find(|r| r.policy == "fair_work") else {
        return Vec::new();
    };
    let (mut out, fair) = (Vec::new(), fair.best());
    let mut best = |label: &str, unit: &str, margin: f64, sign: f64, f: fn(&Agg) -> &Summary| {
        // A policy that lets requests time out is not fast, whatever its 200s say.
        let candidates = sc
            .rows
            .iter()
            .filter(|r| sign > 0.0 || r.best().timeout_pct.mean < 1.0);
        let Some(top) = candidates
            .max_by(|a, b| (sign * f(a.best()).mean).total_cmp(&(sign * f(b.best()).mean)))
        else {
            return;
        };
        if sign * (f(top.best()).mean - f(fair).mean) >= margin {
            out.push(format!(
                "{label} ({}: {:.0}{unit} against {:.0}{unit})",
                top.policy,
                f(top.best()).mean,
                f(fair).mean
            ));
        }
    };
    best("goodput", "%", 1.0, 1.0, |a| &a.goodput_pct);
    best("the worst-off tenant's share", "%", 1.0, 1.0, |a| {
        &a.worst_share_pct
    });
    best("p99 latency", " ms", 5.0, -1.0, |a| &a.watched_p99_ms);
    out
}

fn table_row(md: &mut String, r: &Row) {
    let a = r.best();
    let _ = writeln!(
        md,
        "| {} | {} | {} | {} | {} | {} | {} |",
        r.policy,
        spread(&a.goodput_pct, 1),
        spread(&a.worst_share_pct, 1),
        spread(&a.watched_ok_pct, 1),
        spread(&a.watched_p99_ms, 0),
        spread(&a.watched_p999_ms, 0),
        spread(&a.timeout_pct, 1)
    );
}

/// The section of RESULTS.md.
pub fn section(md: &mut String, f: &FairnessResults) {
    let capacity = f.workers as u64 * 1_000 / f.service_ms.max(1);
    let real = f
        .scenarios
        .iter()
        .any(|s| s.rows.iter().any(|r| r.real.is_some()));
    let _ = write!(
        md,
        "## Overload with tenants: who gets served\n\n\
         The same backend ({} workers, {} ms per request on average, {capacity} requests/s, \
         answers useless after {} ms), now shared by {} tenants. Each policy gets the **same \
         requests**, over {} seed(s) in the simulator and {} on the server's real layers \
         (in-process, no network), {} s per run. The tables show {}.\n\n\
         - **none:** everything goes to the backend.\n\
         - **shared_rate:** one token bucket at {RATE_PCT}% of the healthy capacity. At 100% there is \
         nothing to spare: a backend slightly slower than planned falls behind for good.\n\
         - **tenant_rate:** a token bucket per tenant with an equal part of that.\n\
         - **static**, **gradient2:** concurrency limits, as above; what is over the limit is \
         refused at once.\n\
         - **codel:** Gradient2, but a refused request waits in one queue for everybody. Once \
         the queue is standing (its shortest wait stays above 5 ms for 100 ms), requests that \
         waited over 10 ms are shed; nothing waits over 100 ms.\n\
         - **fair_requests**, **fair_work:** the same with a queue per tenant. The tenant that \
         had the fewest requests, or used the least backend time, goes next.\n\n\
         *Goodput* is the backend time spent on answers in time, as a % of the most possible. \
         A tenant's *fair share* is an equal part of the capacity, plus an equal part of what \
         others leave unused, up to what it asked for (per second, in backend time). *Served* \
         and latency are for the tenants named in the column.\n\n",
        f.workers,
        f.service_ms,
        f.deadline_ms,
        f.tenants,
        f.size.sim_seeds,
        f.size.real_seeds,
        f.size.run_secs,
        if real {
            "the real layers"
        } else {
            "the simulator"
        },
    );
    for sc in &f.scenarios {
        let _ = write!(
            md,
            "### {}\n\n{}.\n\n",
            sc.name,
            capitalise(&sc.description)
        );
        if sc.name == "noisy_neighbour" {
            let _ = write!(
                md,
                "![Other tenants' requests served over time]({FAIRNESS_CHART})\n\n"
            );
        }
        let who = if sc.noisy { "Others" } else { "All" };
        let _ = write!(
            md,
            "| Policy | Goodput % | Worst-off tenant, % of its fair share | {who} served % | \
             {who} p99 ms | {who} p99.9 ms | Timed out % |\n\
             |---|---:|---:|---:|---:|---:|---:|\n"
        );
        for r in &sc.rows {
            table_row(md, r);
        }
        md.push('\n');
    }
    md.push_str("### Where fair_work loses\n\n");
    let lost: Vec<_> = f
        .scenarios
        .iter()
        .map(|sc| (&sc.name, beaten_by(sc)))
        .filter(|(_, by)| !by.is_empty())
        .collect();
    for (name, by) in &lost {
        let _ = writeln!(md, "- **{name}:** {}.", by.join("; "));
    }
    if lost.is_empty() {
        md.push_str("In none of these scenarios.\n");
    }
    if let Some((gap, place)) = sim_gap(f) {
        let _ = writeln!(
            md,
            "\nLargest gap between the real layers and the simulator, in goodput or the worst-off \
             tenant's share: **{gap:.1} percentage points** ({place})."
        );
    }
    md.push('\n');
}

/// The README's paragraph.
pub fn readme_line(md: &mut String, f: &FairnessResults) {
    let find = |scenario: &str, policy: &str| {
        f.scenarios
            .iter()
            .find(|s| s.name == scenario)
            .and_then(|s| s.rows.iter().find(|r| r.policy == policy))
            .map(Row::best)
    };
    if let (Some(rate), Some(g2), Some(fair), Some(heavy_g2), Some(heavy_req), Some(heavy)) = (
        find("noisy_neighbour", "tenant_rate"),
        find("noisy_neighbour", "gradient2"),
        find("noisy_neighbour", "fair_work"),
        find("heavy_neighbour", "gradient2"),
        find("heavy_neighbour", "fair_requests"),
        find("heavy_neighbour", "fair_work"),
    ) {
        let _ = writeln!(
            md,
            "**Overload with tenants** ({} tenants on one backend): while one of them flooded it, \
             Gradient2 alone served {:.0}% of the others' requests; with a fair queue in front it \
             served {:.0}%, at {:.0}% goodput against {:.0}% for a rate limit per tenant. When one \
             tenant's requests were four times as heavy, the others got {:.0}% with Gradient2, \
             {:.0}% counting requests and {:.0}% counting backend time. The price is waiting: p99 \
             {:.0} ms instead of {:.0} ms there.\n",
            f.tenants,
            g2.watched_ok_pct.mean,
            fair.watched_ok_pct.mean,
            fair.goodput_pct.mean,
            rate.goodput_pct.mean,
            heavy_g2.watched_ok_pct.mean,
            heavy_req.watched_ok_pct.mean,
            heavy.watched_ok_pct.mean,
            heavy.watched_p99_ms.mean,
            heavy_g2.watched_p99_ms.mean,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(policy: &str, goodput: f64, share: f64, p99: f64, timeouts: f64) -> Row {
        let s = |v| Summary::of(&[v]);
        let sim = Agg {
            goodput_pct: s(goodput),
            worst_share_pct: s(share),
            watched_ok_pct: s(share),
            watched_p99_ms: s(p99),
            watched_p999_ms: s(p99),
            timeout_pct: s(timeouts),
        };
        Row {
            policy: policy.into(),
            sim,
            real: None,
            series: vec![],
        }
    }

    #[test]
    fn losses_are_listed_and_timeouts_are_not_called_fast() {
        let mut sc = ScenarioResult {
            name: "x".into(),
            description: "x".into(),
            noisy: false,
            rows: vec![
                row("none", 40.0, 30.0, 10.0, 60.0),
                row("static", 97.0, 80.0, 50.0, 0.0),
                row("fair_work", 95.0, 90.0, 140.0, 0.0),
            ],
        };
        assert_eq!(
            beaten_by(&sc),
            [
                "goodput (static: 97% against 95%)",
                "p99 latency (static: 50 ms against 140 ms)"
            ]
        );
        sc.rows.remove(1);
        assert!(beaten_by(&sc).is_empty());
    }
}
