# wal-experiments — Stage 0.5 storage evaluation

Isolated, disposable prototypes for the pre-registered custom-journal versus
SQLite decision. **Not production storage.** No workspace member, no service
dependency, no deployment wiring, no migration, no Scylla, no synchronisation
publication. It exists to produce the evidence for
`docs/wal/BENCHMARK_AND_FAULT_TEST_PLAN.md` §3 and then be deleted or replaced
by the real engine.

## What is here

| File | Role |
| --- | --- |
| `src/format.rs` | frozen v1 subset: segment header, frame header/trailer, `ADMIT`, `COMPLETE`, CRC32C, bounds, UUIDv1 construction |
| `src/journal.rs` | prototype A: single-writer append journal, strict scan, torn-tail retention, segment roll, identity index rebuilt on open |
| `src/sqlite_engine.rs` | prototype B: SQLite `journal_mode=WAL`, `synchronous=NORMAL`, one connection |
| `src/engine.rs` | shared experiment interface and logical outcomes |
| `src/workload.rs` | deterministic seeded fixture (scope mix, size mix, 2% retries, timestamps) |
| `src/bin/bench.rs` | open-loop driver, latency/queue/throughput/RSS/IO, preload and recovery modes |
| `src/bin/crash_oracle.rs` | external oracle + SIGKILL campaign |
| `tests/` | golden bytes, bounds, cross-engine equivalence, fault injection |

## Equivalent guarantees

Both prototypes, for every message, execute the same six steps from the same
seed: scoped identity, duplicate/conflict decision, canonical assignment inside
the durable write, settle-mask completion, deterministic simulator fields, and
recovery. The pairing is the one allowed by the plan:

| axis | A: custom | B: SQLite WAL/NORMAL |
| --- | --- | --- |
| acceptance | one complete `write_all` returned | `COMMIT` returned |
| crash | strict scan | WAL replay |
| fsync before accept | none | none |
| dedup | exact-scope in-memory index | `UNIQUE(stream_key, client_message_id)` |
| completion | one `COMPLETE` frame per target | one transaction per target |
| power loss | not claimed | not claimed |

Both engines derive the same `server_message_id` from `(tick, admission_seq)`,
so the equivalence test asserts byte-equal canonical coordinates rather than
merely equal counts.

## Deliberate deviations (recorded, not hidden)

- **Segment roll.** The slice's 64 MiB single-segment cap would stop a 10k msg/s
  run after a few seconds. The prototype appends a new `seg-N.wal` file when the
  cap is reached. There is no manifest, no seal, no rotation protocol, and no
  reclamation; recovery scans all files in ordinal order.
- **Completion boundary.** SQLite commits each completion target separately
  rather than one transaction per batch, matching the custom engine's one-frame
  per-target boundary. Batch *triggering* (64 targets or 2 ms) is identical.
- **Index in RAM.** The plan's §3.4 pairing is used: the custom engine keeps the
  exact-scope index in memory and rebuilds it on recovery; SQLite uses its
  persistent unique index. This is a real architectural difference and is
  measured (RSS, recovery), not normalised away.
- **No fsync on the oracle's own admission path.** The oracle log is external
  and fsync'd, but the measured engines never fsync. This answers process-crash,
  not power-loss.

## Reproduce

```bash
cargo test --release                     # golden vectors, bounds, fault injection
cargo build --release
./scripts/run_matrix.sh results/stage-0.5
```

The runner freezes `decision-rule.json` and the fixture digest **before** the
timed cells, interleaves A/B per repetition, and then runs the recovery scaling
and crash campaigns. `env.txt` records commit, tree, compiler, CPU, kernel,
filesystem, load, and binary hashes. Results land in `results/` (gitignored:
raw CSV; the summary JSON is small enough to retain).

Single cell:

```bash
./target/release/bench --engine custom --dir /tmp/a --rate 1000 \
  --warmup 2 --duration 10 --seed 42 --out-dir results/one
./target/release/bench --engine sqlite --dir /tmp/b.db --rate 1000 \
  --warmup 2 --duration 10 --seed 42 --out-dir results/one
```

Recovery:

```bash
./target/release/bench --engine custom --dir /tmp/a --preload 100000
./target/release/bench --engine custom --dir /tmp/a --recover-only
```

Crash campaign:

```bash
./target/release/crash_oracle --engine custom --runs 200 --out-dir results/crash
```

## Test coverage

- byte-exact golden `ADMIT`/`COMPLETE` fixtures (independently computed);
- every decode rejection class that must fail closed;
- one-byte-cap `write_all` and `WriteZero` behaviour;
- truncation sweep over every prefix of a segment;
- torn suffix retained byte-for-byte, append continues in a new segment;
- interior corruption fails closed;
- exclusive writer lock and release on drop;
- unknown/mismatched completion is typed and does not halt the writer;
- both engines agree on ids, sequences, duplicates, conflicts, completions, and
  recovery-visible facts;
- external SIGKILL oracle: every acknowledged message is recoverable with an
  unchanged fingerprint and canonical binding; recovered-but-unacknowledged is
  allowed.
