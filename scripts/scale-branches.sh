#!/usr/bin/env bash
# Many agents on separate branches (docs/PERFORMANCE.md, "Agents on separate
# branches"): a scratch release leep-server (SQLite, file blobs) on
# localhost; for each agent count, real `leep` processes, each agent with its
# own folder, object cache, session and branch, edit, commit and land in a
# loop for SECONDS; then the same agents all land on one shared branch. Each
# separate run is verified (every branch holds exactly its agent's commits)
# and every branch is then squash-landed on a fresh copy of main at once,
# OVERLAP of them also editing one shared line, which must be refused, and
# NEAR others each editing their own line of one shared file, which must all
# land with every edit kept.
#
#   cargo build --release -p leep-cli -p leep-server -p leep-soak
#   WORK=/tmp/scale-br scripts/scale-branches.sh
#
# Never point it at a shared server: it is a load test.
set -euo pipefail

BIN=${BIN:-$(cd "$(dirname "$0")/.." && pwd)/target/release}
WORK=${WORK:?set WORK to an empty scratch directory}
AGENTS=${AGENTS:-8 32 128}
SECONDS_EACH=${SECONDS_EACH:-60}
MODES=${MODES:-separate shared}
FILES=${FILES:-1000}
OVERLAP=${OVERLAP:-4}
NEAR=${NEAR:-8}
PORT=${PORT:-7821}
# Metadata store; default SQLite in WORK. A postgres:// URL must name an
# empty database.
META=${META:-}
export PATH="$BIN:$PATH" NO_COLOR=1
unset LEEP_TOKEN LEEP_SERVER LEEP_URL

mkdir -p "$WORK"
cd "$WORK"
URL=http://127.0.0.1:$PORT
METRICS=127.0.0.1:$((PORT + 1))
log() { echo "== $(date +%T) $*" >&2; }
disk() { df -h / | tail -1 >&2; }

mkdir -p srv
leep-server --listen "127.0.0.1:$PORT" --metrics-listen "$METRICS" \
  --meta "${META:-sqlite://$WORK/srv/meta.db?mode=rwc}" --blobs "$WORK/srv/blobs" \
  >"$WORK/srv/server.log" 2>&1 &
SRV=$!
trap 'kill $SRV 2>/dev/null || true' EXIT
for _ in $(seq 50); do curl -sf "$URL/v1/ready" >/dev/null && break; sleep 0.2; done

log "base tree of $FILES files on main"
export LEEP_CACHE_DIR=$WORK/cache-import
leep --server "$URL" init --ref main imp >/dev/null
leep-scale tree --dir "$WORK/tree" --files "$FILES" --binary-share 0 >&2
mv "$WORK"/tree/* imp/ && rmdir "$WORK/tree"
# Lines that branches edit one each when they land (--near).
mkdir -p imp/scale && seq -f "line %g" 0 $((3 * NEAR + 3)) >imp/scale/near.txt
(cd imp && leep commit -m "scale: base tree" >/dev/null && leep land >/dev/null)
sleep 5

for n in $AGENTS; do
  for mode in $MODES; do
    run=$mode-$n
    log "$run: $n agents for ${SECONDS_EACH}s"
    merge=()
    if [[ $mode == separate ]]; then
      # A target of its own per run, so every run starts from the same tree.
      (cd imp && leep branch "scale/$run/main" main >/dev/null 2>&1 ||
        leep land --create --ref "scale/$run/main" >/dev/null)
      merge=(--merge-into "scale/$run/main" --overlap "$OVERLAP" --near "$NEAR")
    fi
    leep-scale branches --server "$URL" --metrics "$METRICS" --server-pid "$SRV" \
      --leep "$BIN/leep" --work "$WORK/$run" --agents "$n" --mode "$mode" \
      --run "$run" --seconds "$SECONDS_EACH" --out "$WORK/$run.json" "${merge[@]}" \
      >/dev/null || log "$run: FAILED (see $WORK/$run.json)"
    jq -c '{run, lands, lands_per_s, land_p50: .land.p50_s, land_p95: .land.p95_s,
      errors, srv_cpu: .server_cpu_cores_mean, busy: .machine_cpu_busy_mean,
      verify_ok, merge_ok: .merge.ok}' "$WORK/$run.json" >&2 || true
    rm -rf "${WORK:?}/$run"
    disk
  done
done
log "done"
