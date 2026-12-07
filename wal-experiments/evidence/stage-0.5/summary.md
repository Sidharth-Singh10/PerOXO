# Stage 0.5 result summary

Decision: **no-go (investigate: neither implementation meets the absolute latency requirement)**

| rate | engine | n | p50 | p95 | p99 | throughput/s | peak RSS KiB | writes B | data B |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 64 | custom | 1884 | 0.142 ms | 0.277 ms | 0.330 ms | 62.8 | 5716 | 0 | 1382017 |
| 64 | sqlite | 1884 | 0.235 ms | 0.393 ms | 0.509 ms | 62.8 | 9048 | 0 | 5402152 |
| 100 | custom | 2940 | 0.143 ms | 0.276 ms | 0.337 ms | 98.0 | 5944 | 0 | 2018846 |
| 100 | sqlite | 2940 | 0.238 ms | 0.391 ms | 1.184 ms | 98.0 | 9616 | 8192 | 6331968 |
| 1000 | custom | 29400 | 0.079 ms | 0.236 ms | 0.295 ms | 980.0 | 9940 | 0 | 20729908 |
| 1000 | sqlite | 29400 | 0.117 ms | 3.903 ms | 9.494 ms | 980.0 | 9952 | 0 | 26013416 |
| 10000 | custom | 294000 | 0.004 ms | 0.015 ms | 0.059 ms | 9800.0 | 80696 | 0 | 209738637 |
| 10000 | sqlite | 283039 | 4.387 ms | 231.292 ms | 273.806 ms | 9537.4 | 14528 | 12288 | 227393328 |
| 20000 | custom | 588000 | 0.004 ms | 0.014 ms | 0.140 ms | 19600.0 | 156796 | 0 | 421097130 |
| 20000 | sqlite | 190542 | 2770.187 ms | 5983.419 ms | 6748.831 ms | 7165.9 | 26316 | 45056 | 452534040 |

## Clauses
- `oracle_clean_both`: True
- `custom_meets_latency_at_required_rate`: True
- `sqlite_misses_latency_by_margin`: True
- `throughput_ratio_at_saturation`: 2.735176321187848
- `throughput_clause`: True
- `rss_ratio_at_saturation`: 5.958200334397325
- `rss_clause`: False
- `rss_ratio_at_required_rate`: 0.9987942122186495
- `recovery_ratio_250k`: 5.621287175559426
- `recovery_clause`: False

## SQLite vs 1.5× latency margin at the required rate
```json
{
  "p50": {
    "point": 116643.0,
    "ci_low": 114462.4125,
    "target": 1000000.0,
    "point_over_margin": false,
    "ci_low_over_margin": false,
    "counts": false
  },
  "p95": {
    "point": 3902742.249999994,
    "ci_low": 3289443.282499994,
    "target": 2000000.0,
    "point_over_margin": true,
    "ci_low_over_margin": true,
    "counts": true
  },
  "p99": {
    "point": 9494332.040000001,
    "ci_low": 9240024.293,
    "target": 5000000.0,
    "point_over_margin": true,
    "ci_low_over_margin": true,
    "counts": true
  }
}
```

## Recovery at 250k preloaded messages
```json
{
  "250k_custom": {
    "engine": "custom-journal",
    "mode": "recover-only",
    "recovered_ns": 494231101,
    "first_admit_ns": 11912,
    "first_admit_accepted": true,
    "frames_recovered": 490000,
    "admits_recovered": 245000,
    "completes_recovered": 245000,
    "torn_tail_bytes": 0,
    "data_bytes": 438520732,
    "stats": {
      "admits": 245001,
      "duplicates": 0,
      "conflicts": 0,
      "completed": 245000
    }
  },
  "250k_sqlite": {
    "engine": "sqlite-wal-normal",
    "mode": "recover-only",
    "recovered_ns": 87921340,
    "first_admit_ns": 3729370,
    "first_admit_accepted": true,
    "frames_recovered": 490000,
    "admits_recovered": 245000,
    "completes_recovered": 245000,
    "torn_tail_bytes": 0,
    "data_bytes": 467017880,
    "stats": {
      "admits": 245001,
      "duplicates": 0,
      "conflicts": 0,
      "completed": 245000
    }
  },
  "ratio": 5.621287175559426
}
```

## Crash campaigns
```json
{
  "custom": {
    "engine": "custom",
    "runs": 200,
    "seed": 99,
    "acked": 316418,
    "recovered_unacked": 191,
    "violations": 0
  },
  "sqlite": {
    "engine": "sqlite",
    "runs": 200,
    "seed": 99,
    "acked": 107046,
    "recovered_unacked": 102,
    "violations": 0
  }
}
```
