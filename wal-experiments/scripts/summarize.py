#!/usr/bin/env python3
"""Summarise a Stage 0.5 matrix run against the pre-registered decision rule.

Reads <results>/rep<N>-rate<R>/proto-{a,b}-rate<R>-{summary.json,raw.csv},
recovery-*.json and crash-*.json. Writes summary.md and gate.json.

Latency CIs are bootstrap 95% percentile intervals over the measured accepted
admissions, pooled across the three repetitions. Throughput/RSS are medians of
the per-repetition point estimates. Nothing here changes a threshold; it only
evaluates the frozen decision-rule.json present in the run directory.
"""

import json
import pathlib
import statistics
import sys

import numpy as np

RATES = [64, 100, 1000, 10000, 20000]
REQUIRED_RATE = 1000
SATURATION_RATE = 20000
TARGETS = {"p50": 1.0e6, "p95": 2.0e6, "p99": 5.0e6}  # ns
MARGIN = 1.5
BOOTSTRAP = 300
rng = np.random.default_rng(20261207)


def read_latencies(path):
    values = []
    if not path.exists():
        return np.array(values, dtype=np.int64)
    with path.open() as handle:
        header = handle.readline().strip().split(",")
        i_lat = header.index("latency_ns")
        i_out = header.index("outcome")
        for line in handle:
            parts = line.rstrip("\n").split(",")
            if parts[i_out] == "accepted" and int(parts[i_lat]) > 0:
                values.append(int(parts[i_lat]))
    return np.array(values, dtype=np.int64)


def per_rep_latencies(results, engine, rate, reps):
    marker = "a" if engine == "custom" else "b"
    chunks = []
    for rep in range(1, reps + 1):
        path = (
            results
            / f"rep{rep}-rate{rate}"
            / f"proto-{marker}-rate{rate}-raw.csv"
        )
        chunks.append(read_latencies(path))
    return chunks


def bootstrap_quantile(values, q):
    if len(values) == 0:
        return 0.0, 0.0, 0.0
    point = float(np.quantile(values, q))
    idx = rng.integers(0, len(values), size=(BOOTSTRAP, min(len(values), 200_000)))
    sample = values[idx]
    estimates = np.quantile(sample, q, axis=1)
    low, high = np.percentile(estimates, [2.5, 97.5])
    return point, float(low), float(high)


def summaries(results, engine, rate, reps):
    marker = "a" if engine == "custom" else "b"
    rows = []
    for rep in range(1, reps + 1):
        path = (
            results
            / f"rep{rep}-rate{rate}"
            / f"proto-{marker}-rate{rate}-summary.json"
        )
        if path.exists():
            rows.append(json.loads(path.read_text()))
    return rows


def median_of(rows, key):
    values = [row[key] for row in rows if key in row]
    return statistics.median(values) if values else None


def ratio(a, b):
    if a is None or b is None or b == 0:
        return None
    return a / b


def fmt_ns(value):
    return f"{value / 1e6:.3f} ms" if value is not None else "n/a"


def main(results_dir):
    results = pathlib.Path(results_dir)
    reps = len(list(results.glob("rep*-rate64"))) or 3
    data = {}
    for rate in RATES:
        data[rate] = {}
        for engine in ("custom", "sqlite"):
            rows = summaries(results, engine, rate, reps)
            chunks = per_rep_latencies(results, engine, rate, reps)
            per_rep = {}
            for name, q in (("p50", 0.50), ("p95", 0.95), ("p99", 0.99)):
                points = []
                lows = []
                highs = []
                for values in chunks:
                    if len(values) == 0:
                        continue
                    point, low, high = bootstrap_quantile(values, q)
                    points.append(point)
                    lows.append(low)
                    highs.append(high)
                per_rep[name] = {
                    "points": points,
                    "median": statistics.median(points) if points else 0.0,
                    "ci_low": statistics.median(lows) if lows else 0.0,
                    "ci_high": statistics.median(highs) if highs else 0.0,
                    "min": min(points) if points else 0.0,
                    "max": max(points) if points else 0.0,
                }
            p = {name: entry["median"] for name, entry in per_rep.items()}
            ci = {name: (entry["ci_low"], entry["ci_high"]) for name, entry in per_rep.items()}
            data[rate][engine] = {
                "summary": rows,
                "n": sum(len(values) for values in chunks),
                "latency": p,
                "latency_per_rep": per_rep,
                "latency_ci_low": {k: v[0] for k, v in ci.items()},
                "throughput": median_of(rows, "throughput_per_s"),
                "rss": median_of(rows, "rss_peak_kb"),
                "write_bytes": median_of(rows, "write_bytes"),
                "data_bytes": median_of(rows, "data_bytes_after"),
                "conflicts": sum(row.get("conflicts", 0) for row in rows),
                "duplicates": sum(row.get("duplicates", 0) for row in rows),
            }

    def recovery(count, engine):
        path = results / f"recovery-{count}-{engine}.json"
        return json.loads(path.read_text()) if path.exists() else None

    crash = {}
    for engine in ("custom", "sqlite"):
        path = results / f"crash-{engine}.json"
        crash[engine] = json.loads(path.read_text()) if path.exists() else None

    req = data[REQUIRED_RATE]
    sat = data[SATURATION_RATE]
    custom_req = req["custom"]["latency"]
    sqlite_req = req["sqlite"]["latency"]
    sqlite_ci = req["sqlite"]["latency_ci_low"]

    custom_meets_latency = all(custom_req[k] < TARGETS[k] for k in TARGETS)
    sqlite_misses = {}
    for key, target in TARGETS.items():
        point = sqlite_req[key]
        low = sqlite_ci[key]
        sqlite_misses[key] = {
            "point": point,
            "ci_low": low,
            "target": target,
            "point_over_margin": point >= MARGIN * target,
            "ci_low_over_margin": low > MARGIN * target,
            "counts": point >= MARGIN * target and low > target,
        }
    sqlite_misses_latency = any(v["counts"] for v in sqlite_misses.values())

    tp_ratio = ratio(
        sat["custom"]["throughput"], sat["sqlite"]["throughput"]
    )
    rss_ratio_sat = ratio(sat["custom"]["rss"], sat["sqlite"]["rss"])
    rss_ratio_req = ratio(req["custom"]["rss"], req["sqlite"]["rss"])
    rec_custom = recovery(250_000, "custom")
    rec_sqlite = recovery(250_000, "sqlite")
    rec_ratio = ratio(
        rec_custom.get("recovered_ns") if rec_custom else None,
        rec_sqlite.get("recovered_ns") if rec_sqlite else None,
    )

    violations = {
        engine: (crash[engine] or {}).get("violations") for engine in crash
    }
    clauses = {
        "oracle_clean_both": all(value == 0 for value in violations.values()),
        "custom_meets_latency_at_required_rate": custom_meets_latency,
        "sqlite_misses_latency_by_margin": sqlite_misses_latency,
        "throughput_ratio_at_saturation": tp_ratio,
        "throughput_clause": tp_ratio is not None and tp_ratio >= 1.30,
        "rss_ratio_at_saturation": rss_ratio_sat,
        "rss_clause": rss_ratio_sat is not None and rss_ratio_sat <= 1.25,
        "rss_ratio_at_required_rate": rss_ratio_req,
        "recovery_ratio_250k": rec_ratio,
        "recovery_clause": rec_ratio is not None and rec_ratio <= 1.0,
    }
    custom_proceed = all(
        clauses[key]
        for key in (
            "oracle_clean_both",
            "custom_meets_latency_at_required_rate",
            "sqlite_misses_latency_by_margin",
            "throughput_clause",
            "rss_clause",
            "recovery_clause",
        )
    )
    sqlite_meets_absolute = all(sqlite_req[k] < TARGETS[k] for k in TARGETS)
    if custom_proceed:
        decision = "custom-proceed"
    elif sqlite_meets_absolute and clauses["oracle_clean_both"]:
        decision = "SQLite-selected"
    else:
        decision = "no-go (investigate: neither implementation meets the absolute latency requirement)"

    gate = {
        "decision": decision,
        "clauses": clauses,
        "sqlite_miss_detail": sqlite_misses,
        "required_rate": REQUIRED_RATE,
        "saturation_rate": SATURATION_RATE,
        "data": {
            str(rate): {
                engine: {
                    "n": cell["n"],
                    "latency_ns": cell["latency"],
                    "latency_per_rep": cell["latency_per_rep"],
                    "latency_ci_low_ns": cell["latency_ci_low"],
                    "throughput_per_s": cell["throughput"],
                    "rss_peak_kb": cell["rss"],
                    "write_bytes": cell["write_bytes"],
                    "data_bytes": cell["data_bytes"],
                    "conflicts": cell["conflicts"],
                    "duplicates": cell["duplicates"],
                }
                for engine, cell in engines.items()
            }
            for rate, engines in data.items()
        },
        "recovery": {
            "250k_custom": rec_custom,
            "250k_sqlite": rec_sqlite,
            "ratio": rec_ratio,
        },
        "crash": crash,
    }
    (results / "gate.json").write_text(json.dumps(gate, indent=2))

    lines = ["# Stage 0.5 result summary", ""]
    lines.append(f"Decision: **{decision}**")
    lines.append("")
    lines.append(
        "| rate | engine | n | p50 | p95 | p99 | throughput/s | peak RSS KiB | writes B | data B |"
    )
    lines.append("| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
    for rate in RATES:
        for engine in ("custom", "sqlite"):
            cell = data[rate][engine]
            lines.append(
                "| {} | {} | {} | {} | {} | {} | {:.1f} | {:.0f} | {:.0f} | {:.0f} |".format(
                    rate,
                    engine,
                    cell["n"],
                    fmt_ns(cell["latency"]["p50"]),
                    fmt_ns(cell["latency"]["p95"]),
                    fmt_ns(cell["latency"]["p99"]),
                    cell["throughput"] or 0,
                    cell["rss"] or 0,
                    cell["write_bytes"] or 0,
                    cell["data_bytes"] or 0,
                )
            )
    lines.append("")
    lines.append("## Clauses")
    for key, value in clauses.items():
        lines.append(f"- `{key}`: {value}")
    lines.append("")
    lines.append("## SQLite vs 1.5× latency margin at the required rate")
    lines.append("```json")
    lines.append(json.dumps(sqlite_misses, indent=2))
    lines.append("```")
    lines.append("")
    lines.append("## Recovery at 250k preloaded messages")
    lines.append("```json")
    lines.append(json.dumps(gate["recovery"], indent=2))
    lines.append("```")
    lines.append("")
    lines.append("## Crash campaigns")
    lines.append("```json")
    lines.append(json.dumps(crash, indent=2))
    lines.append("```")
    (results / "summary.md").write_text("\n".join(lines) + "\n")

    print("\n".join(lines))


if __name__ == "__main__":
    main(sys.argv[1] if len(sys.argv) > 1 else "results/stage-0.5-final2")
