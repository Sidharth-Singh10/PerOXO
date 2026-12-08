#!/usr/bin/env bash
# Build/test/clippy preflight. This does not run a benchmark.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT/sqlite-journal"

if [[ "${SKIP_CLIPPY:-0}" != "1" ]]; then
  cargo clippy --all-targets -- -D warnings
fi
cargo test
cargo build --release --bins
sha256sum target/release/bench target/release/crash_oracle
