#!/usr/bin/env bash
# Batched upload before and after (ADR 0134; docs/PERFORMANCE.md, "Batched
# upload"): for each build, each network (plain localhost, and a proxy
# adding DELAY_MS each way) and each run, a fresh scratch leep-server
# (SQLite, file blobs) on localhost, a commit of the whole FILES-file tree
# into an empty repository, then three one-file commits once the server is
# idle again. One JSON line per measurement goes to $WORK/results.jsonl.
#
# BEFORE and AFTER are directories holding `leep` and `leep-server`; SCALE is
# a `leep-scale` binary (crates/leep-soak, review ref
# review/test-scale-checkout-and-branches until that lands).
#
# Never point it at a shared server: it is a load test.
set -euo pipefail

BEFORE=${BEFORE:?directory with the before build}
AFTER=${AFTER:?directory with the after build}
SCALE=${SCALE:?leep-scale binary}
WORK=${WORK:?set WORK to an empty scratch directory}
FILES=${FILES:-100000}
RUNS=${RUNS:-3}
DELAY_MS=${DELAY_MS:-25}
PORT=${PORT:-7831}
NETS=${NETS:-local lat}
unset LEEP_TOKEN LEEP_SERVER LEEP_URL
export NO_COLOR=1

[[ -d $WORK && -z $(ls -A "$WORK") ]] || { echo "WORK must be an empty directory" >&2; exit 2; }
for p in "$PORT" $((PORT + 1)) $((PORT + 2)); do
  if (exec 3<>"/dev/tcp/127.0.0.1/$p") 2>/dev/null; then
    echo "port $p is in use; set PORT" >&2
    exit 2
  fi
done
cd "$WORK"
OUT=$WORK/results.jsonl
LOCAL=http://127.0.0.1:$PORT
LAT=http://127.0.0.1:$((PORT + 2))
METRICS=127.0.0.1:$((PORT + 1))
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
log() { echo "== $(date +%T) $*" >&2; }

ready() {
  local pid=$1 url=$2
  for _ in $(seq 100); do
    kill -0 "$pid" 2>/dev/null || { log "process $pid exited"; exit 2; }
    curl -fs "$url/v1/health" >/dev/null 2>&1 && return 0
    sleep 0.1
  done
  log "$url never answered"
  exit 2
}

# Under 5% of a core in three 5 s windows in a row.
wait_idle() {
  local a b quiet=0
  for _ in $(seq 240); do
    a=$(awk '{print $14+$15}' "/proc/$SRV/stat")
    sleep 5
    b=$(awk '{print $14+$15}' "/proc/$SRV/stat")
    if ((b - a < 25)); then quiet=$((quiet + 1)); else quiet=0; fi
    ((quiet >= 3)) && return 0
  done
  log "server never went idle"
}

m() {
  local label=$1 extra=$2
  shift 2
  "$SCALE" measure --label "$label" --metrics "$METRICS" --server-pid "$SRV" \
    --proxy-stats "$WORK/proxy.json" -- "$@" |
    jq -c --argjson x "$extra" '. + $x' | tee -a "$OUT" |
    jq -c '{l: .label, build, net, run, code: .exit, wall_s, requests,
      server_cpu_s, server_peak_rss_mb, cli_peak_rss_mb}' >&2
}

log "tree"
"$SCALE" tree --dir "$WORK/tree" --files "$FILES" >"$WORK/tree.json"

for build in before after; do
  bin=$BEFORE
  [[ $build == after ]] && bin=$AFTER
  for net in $NETS; do
    url=$LOCAL
    [[ $net == lat ]] && url=$LAT
    for r in $(seq "$RUNS"); do
      x="{\"build\":\"$build\",\"net\":\"$net\",\"run\":$r}"
      rm -rf "$WORK/srv" "$WORK/wc" "$WORK/cache" "$WORK/proxy.json"
      mkdir -p "$WORK/srv"
      "$bin/leep-server" --listen "127.0.0.1:$PORT" --metrics-listen "$METRICS" \
        --meta "sqlite://$WORK/srv/meta.db?mode=rwc" --blobs "$WORK/srv/blobs" \
        >"$WORK/srv/server.log" 2>&1 &
      SRV=$!
      PIDS+=("$SRV")
      "$SCALE" proxy --listen "127.0.0.1:$((PORT + 2))" --upstream "127.0.0.1:$PORT" \
        --delay-ms "$DELAY_MS" --stats "$WORK/proxy.json" >"$WORK/proxy.log" 2>&1 &
      PROXY=$!
      PIDS+=("$PROXY")
      ready "$SRV" "$LOCAL"
      ready "$PROXY" "$LAT"
      export LEEP_CACHE_DIR=$WORK/cache
      "$bin/leep" --server "$url" init --ref main "$WORK/wc" >/dev/null
      # Hard links: a commit only reads the files.
      cp -al "$WORK"/tree/. "$WORK/wc/"
      cd "$WORK/wc"
      log "$build $net run $r: import commit"
      m import-commit "$x" "$bin/leep" commit -m "scale: $FILES-file tree"
      "$bin/leep" land --ref main >/dev/null
      wait_idle
      for k in 1 2 3; do
        f=$(sed -n "$((k * FILES / 4))p" <(find . -type f -not -path './.leep/*' | sort))
        echo "edit $k" >>"$f"
        m commit-one "$(jq -c --argjson k "$k" '. + {edit: $k}' <<<"$x")" \
          "$bin/leep" commit -m "scale: edit $k"
        "$bin/leep" land --ref main >/dev/null
      done
      cd "$WORK"
      kill "$SRV" "$PROXY"
      wait "$SRV" "$PROXY" 2>/dev/null || true
      df -h / | tail -1 >&2
    done
  done
done
rm -rf "$WORK/srv" "$WORK/wc" "$WORK/cache"
log "done"
