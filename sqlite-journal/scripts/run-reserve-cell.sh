#!/usr/bin/env bash
# Disposable bounded reserve/capacity cell runner.
#
# Owned file: sqlite-journal/scripts/run-reserve-cell.sh (new).
# It changes no production code, config, gate, threshold, or common script.
#
# Safety contract:
#   * the base must canonicalize to a directory strictly under /tmp;
#   * a unique mount directory is created with `mktemp -d` and mounted tmpfs
#     with size N MiB, mode 0700, nosuid,nodev,noexec;
#   * the mount type and total size are checked before the test starts;
#   * cleanup removes only the empty mount directory with `rmdir`; it never
#     recursively deletes a caller-provided path;
#   * the test runs with `--test-threads=1` and receives no extra harness args,
#     so execution arguments cannot bypass serial isolation;
#   * no binary is built or discovered: `--test-binary` must name an existing
#     executable produced in the scheduled shared build slot;
#   * if user+mount namespaces or `unshare` are unavailable, exits 2 with an
#     explicit UNSUPPORTED result instead of using the host filesystem.

set -uo pipefail

usage() {
    cat <<'EOF'
Usage: run-reserve-cell.sh --test-binary PATH [--tmpfs-mib N]

Run the already-built reserve_capacity test binary inside a fresh,
size-capped tmpfs in a private user+mount namespace.

Required:
  --test-binary PATH   existing executable; this runner never builds or
                       discovers a binary.

Options:
  --tmpfs-mib N        tmpfs size in MiB, 4..=64 (default 16).
  -h, --help           show this help.

Refused:
  --build              this runner never builds; use the shared build slot.
  --                   no extra harness arguments are accepted.

Exit statuses:
  0   all tests passed
  2   UNSUPPORTED (unshare/user+mount namespace/mount unavailable)
  64  usage or safety refusal
  124/137 timeout (including kill-after)
  *   otherwise, the test binary status is propagated
EOF
}

BASE=${RESERVE_CELL_DIR_BASE:-/tmp/opencode}
TMPFS_MIB=${RESERVE_CELL_TMPFS_MIB:-16}
TEST_BIN=${RESERVE_CELL_TEST_BIN:-}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --test-binary)
            [ "$#" -ge 2 ] || { echo "refuse: --test-binary needs a value" >&2; usage; exit 64; }
            TEST_BIN=$2
            shift 2
            ;;
        --test-binary=*)
            TEST_BIN=${1#*=}
            shift
            ;;
        --tmpfs-mib)
            [ "$#" -ge 2 ] || { echo "refuse: --tmpfs-mib needs a value" >&2; usage; exit 64; }
            TMPFS_MIB=$2
            shift 2
            ;;
        --tmpfs-mib=*)
            TMPFS_MIB=${1#*=}
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        --build)
            echo "refuse: this runner never builds; build in the scheduled slot and pass --test-binary" >&2
            exit 64
            ;;
        --)
            echo "refuse: extra harness arguments are not accepted (serial isolation)" >&2
            exit 64
            ;;
        *)
            echo "refuse: unknown argument: $1" >&2
            usage
            exit 64
            ;;
    esac
done

case "$TMPFS_MIB" in
    ''|*[!0-9]*)
        echo "refuse: --tmpfs-mib must be an integer" >&2
        exit 64
        ;;
esac
if [ "$TMPFS_MIB" -lt 4 ] || [ "$TMPFS_MIB" -gt 64 ]; then
    echo "refuse: --tmpfs-mib must be in 4..=64 (bounded cell)" >&2
    exit 64
fi

if [ -z "$TEST_BIN" ]; then
    echo "refuse: --test-binary is required; this runner has no build or discovery fallback" >&2
    exit 64
fi
TEST_BIN=$(realpath -e "$TEST_BIN" 2>/dev/null) || {
    echo "refuse: test binary does not exist: $TEST_BIN" >&2
    exit 64
}
if [ ! -f "$TEST_BIN" ] || [ ! -x "$TEST_BIN" ]; then
    echo "refuse: test binary is not a regular executable: $TEST_BIN" >&2
    exit 64
fi

BASE=$(realpath -e "$BASE" 2>/dev/null) || {
    echo "refuse: base directory does not exist: $BASE" >&2
    exit 64
}
if [ ! -d "$BASE" ]; then
    echo "refuse: base is not a directory: $BASE" >&2
    exit 64
fi
case "$BASE" in
    /tmp/?*) ;;
    *)
        echo "refuse: canonical base must be strictly under /tmp: $BASE" >&2
        exit 64
        ;;
esac

for tool in unshare mount mktemp realpath stat find rmdir dirname basename; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "UNSUPPORTED: required tool is missing: $tool" >&2
        exit 2
    fi
done
if ! unshare -Urnm -- true >/dev/null 2>&1; then
    echo "UNSUPPORTED: user+mount namespaces are unavailable; refusing to use the host filesystem" >&2
    exit 2
fi

ROOT=
cleanup() {
    [ -n "${ROOT:-}" ] || return 0
    local base name
    base=$(dirname -- "$ROOT" 2>/dev/null || true)
    name=$(basename -- "$ROOT" 2>/dev/null || true)
    if [ "$base" = "$BASE" ]; then
        case "$name" in
            sqlite-journal-reserve-cell.*)
                rmdir -- "$ROOT" 2>/dev/null || \
                    echo "CELL_LEFTOVER: could not rmdir $ROOT (not recursive; inspect manually)" >&2
                ;;
        esac
    fi
}
trap cleanup EXIT

ROOT=$(mktemp -d "$BASE/sqlite-journal-reserve-cell.XXXXXX") || {
    echo "refuse: could not create a unique mount directory under $BASE" >&2
    exit 64
}
ROOT=$(realpath -e "$ROOT" 2>/dev/null) || {
    echo "refuse: could not canonicalize the mount directory" >&2
    exit 64
}
if [ "$(dirname -- "$ROOT")" != "$BASE" ]; then
    echo "refuse: mount directory is not a direct child of the canonical base" >&2
    exit 64
fi
chmod 0700 "$ROOT" || {
    echo "refuse: could not restrict the mount directory" >&2
    exit 64
}
if [ -n "$(find "$ROOT" -mindepth 1 -maxdepth 1 -print -quit 2>/dev/null)" ]; then
    echo "refuse: mount directory is not empty before mount: $ROOT" >&2
    exit 64
fi

echo "CELL_RUN,base=$BASE,root=$ROOT,tmpfs_mib=$TMPFS_MIB,test_bin=$TEST_BIN"
if command -v sha256sum >/dev/null 2>&1; then
    echo "CELL_BIN,sha256=$(sha256sum "$TEST_BIN" | cut -d' ' -f1)"
fi

set +e
ROOT="$ROOT" TMPFS_MIB="$TMPFS_MIB" TEST_BIN="$TEST_BIN" \
timeout --kill-after=5s 180 unshare --kill-child -Urnm -- sh -eu -c '
    mount -t tmpfs -o "size=${TMPFS_MIB}m",mode=0700,nosuid,nodev,noexec tmpfs "$ROOT"
    fstype=$(stat -f -c %T "$ROOT")
    if [ "$fstype" != "tmpfs" ]; then
        echo "UNSUPPORTED: $ROOT is mounted as $fstype, not tmpfs; refusing" >&2
        exit 2
    fi
    size_line=$(stat -f -c "%b %S" "$ROOT")
    blocks=${size_line%% *}
    block_size=${size_line##* }
    total_bytes=$(( blocks * block_size ))
    cap_bytes=$(( TMPFS_MIB * 1024 * 1024 ))
    if [ "$total_bytes" -le 0 ] || [ "$total_bytes" -gt "$cap_bytes" ]; then
        echo "UNSUPPORTED: tmpfs total $total_bytes is above the configured $cap_bytes; refusing" >&2
        exit 2
    fi
    if [ -n "$(find "$ROOT" -mindepth 1 -maxdepth 1 -print -quit 2>/dev/null)" ]; then
        echo "refuse: mounted tmpfs is not empty" >&2
        exit 2
    fi
    echo "CELL_MOUNT,type=tmpfs,total_bytes=$total_bytes,cap_bytes=$cap_bytes"
    RESERVE_CELL_ROOT="$ROOT" \
    RESERVE_CELL_TMPFS_MIB="$TMPFS_MIB" \
    RESERVE_CELL_REQUIRE_NS=1 \
    RESERVE_CELL_SERIAL=1 \
    RUST_TEST_THREADS=1 \
        exec "$TEST_BIN" --ignored --nocapture --test-threads=1
'
STATUS=$?
set -e

case "$STATUS" in
    124|137)
        echo "CELL_TIMEOUT: the cell exceeded 180 s or was killed after timeout; no result is claimed" >&2
        ;;
esac
echo "CELL_EXIT,status=$STATUS"
exit "$STATUS"
