#!/usr/bin/env bash
# Moves by diff against moves by listing (docs/PERFORMANCE.md, "Moves by
# diff", ADR 0137): a scratch release leep-server (SQLite, file blobs) on
# localhost, a tree of FILES paths in the shape of scripts/scale-checkout.sh
# with small contents (the listing's cost follows the paths), then a switch
# to a branch 5 files away, a land on a moved branch (clean, and carrying an
# uncommitted change) and a sync onto a moved branch with one, each with
# LEEP_LIST_BY_DIFF=0 and without, on localhost and through a proxy adding
# 25 ms each way. One JSON line per measurement in $WORK/results.jsonl.
#
#   cargo build --release -p leep-cli -p leep-server -p leep-soak
#   WORK=/tmp/sbd scripts/scale-switch-by-diff.sh
#
# Never point it at a shared server: it is a load test.
set -euo pipefail
unset LEEP_SERVER LEEP_TOKEN LEEP_EXTRA_HEADERS LEEP_URL LEEP_REF
BIN=${BIN:-$(cd "$(dirname "$0")/.." && pwd)/target/release}
WORK=${WORK:?set WORK to an empty scratch directory}
FILES=${FILES:-100000}
RUNS=${RUNS:-3}
PORT=${PORT:-7831}
export PATH="$BIN:$PATH" NO_COLOR=1
# shellcheck source=scripts/scale-lib.sh
. "$(dirname "$0")/scale-lib.sh"
scale_require_empty_work
for p in $(seq "$PORT" $((PORT + 2))); do scale_require_free_port "$p"; done
cd "$WORK"
OUT=$WORK/results.jsonl
LOCAL=http://127.0.0.1:$PORT
LAT=http://127.0.0.1:$((PORT + 2))
METRICS=127.0.0.1:$((PORT + 1))
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
log() { echo "== $(date +%T) $*" >&2; }

m() {
  local label=$1 extra=$2
  shift 2
  leep-scale measure --label "$label" --metrics "$METRICS" --server-pid "$SRV" \
    --proxy-stats "$WORK/proxy.json" -- "$@" |
    jq -c --argjson x "$extra" '. + $x' | tee -a "$OUT" |
    jq -c '{l: .label, code: .exit, wall_s, requests, by_route}' >&2
}
wait_idle() {
  local a b quiet=0
  for _ in $(seq 240); do
    a=$(awk '{print $14+$15}' "/proc/$SRV/stat"); sleep 3
    b=$(awk '{print $14+$15}' "/proc/$SRV/stat")
    if (( b - a < 15 )); then quiet=$((quiet + 1)); else quiet=0; fi
    (( quiet >= 3 )) && return 0
  done
}
files() { find . -type f -not -path './.leep/*' | sed 's|^\./||' | sort; }


log server
mkdir -p srv
leep-server --listen "127.0.0.1:$PORT" --metrics-listen "$METRICS" \
  --meta "sqlite://$WORK/srv/meta.db?mode=rwc" --blobs "$WORK/srv/blobs" >"$WORK/srv/server.log" 2>&1 &
SRV=$!; PIDS+=("$SRV")
leep-scale proxy --listen "127.0.0.1:$((PORT + 2))" --upstream "127.0.0.1:$PORT" \
  --delay-ms 25 --stats "$WORK/proxy.json" >"$WORK/proxy.log" 2>&1 &
PIDS+=("$!")
scale_wait_ready "$SRV" "$LOCAL"
scale_wait_ready "${PIDS[1]}" "$LAT"

log import
export LEEP_CACHE_DIR=$WORK/cache
leep --server "$LOCAL" init --ref main wc >/dev/null
leep-scale tree --dir "$WORK/tree" --files "$FILES" --median-bytes 200 --binary-share 0 >"$WORK/tree.json"
mv "$WORK"/tree/* wc/ && rmdir "$WORK/tree"
cd wc
mkdir -p zz-mover && echo start >zz-mover/f.txt
leep --server "$LOCAL" commit -m "scale: tree" >/dev/null && leep --server "$LOCAL" land >/dev/null
leep --server "$LOCAL" switch -c scale/few >/dev/null
for f in $(files | awk -v s=$((FILES / 5)) 'NR % s == 7' | head -5); do echo "scale edit" >>"$f"; done
leep --server "$LOCAL" commit -m "scale: five" >/dev/null && leep --server "$LOCAL" land --create --ref scale/few >/dev/null
leep --server "$LOCAL" switch main >/dev/null
cd "$WORK"
LEEP_CACHE_DIR=$WORK/cache-mover leep --server "$LOCAL" init --ref main --prefix zz-mover mover >/dev/null
mover_land() {
  (cd "$WORK/mover" && export LEEP_CACHE_DIR=$WORK/cache-mover && leep --server "$LOCAL" switch "$1" >/dev/null &&
    echo "$RANDOM $(date +%N)" >zz-mover/f.txt &&
    leep --server "$LOCAL" commit -m "move $1" >/dev/null && leep --server "$LOCAL" land --ref "$1" >/dev/null)
}
wait_idle
du -sh "$WORK" >&2; df -h / | tail -1 >&2

for net in local lat; do
  url=$LOCAL; [[ $net == lat ]] && url=$LAT
  cd "$WORK/wc"
  for r in $(seq "$RUNS"); do
    for mode in 0 1; do
      export LEEP_LIST_BY_DIFF=$mode
      m switch-few "{\"net\":\"$net\",\"run\":$r,\"by_diff\":$mode,\"to\":\"few\"}" leep --server "$url" switch scale/few
      m switch-few "{\"net\":\"$net\",\"run\":$r,\"by_diff\":$mode,\"to\":\"main\"}" leep --server "$url" switch main
    done
  done
  for mode in 0 1; do
    export LEEP_LIST_BY_DIFF=$mode
    br="scale/$net-mv-$mode"
    leep --server "$url" switch -c "$br" >/dev/null
    leep --server "$url" land --create --ref "$br" >/dev/null 2>&1 || true
    f=$(files | sed -n "$((FILES / 2))p"); g=$(files | sed -n "$((FILES / 3))p")
    for r in $(seq "$RUNS"); do
      mover_land "$br"
      echo "c $r" >>"$f"; leep --server "$url" commit -m "clean $r" >/dev/null
      m land-moved-clean "{\"net\":\"$net\",\"run\":$r,\"by_diff\":$mode}" leep --server "$url" land
      mover_land "$br"
      echo "d $r" >>"$f"; leep --server "$url" commit -m "dirty $r" >/dev/null
      echo "u $r" >>"$g"
      m land-moved-dirty "{\"net\":\"$net\",\"run\":$r,\"by_diff\":$mode}" leep --server "$url" land
      mover_land "$br"
      m sync-moved-dirty "{\"net\":\"$net\",\"run\":$r,\"by_diff\":$mode}" leep --server "$url" sync
      leep --server "$url" restore "$g" >/dev/null
      leep --server "$url" --json status | jq -e '.changes == []' >/dev/null
    done
    leep --server "$url" switch main >/dev/null
  done
  cd "$WORK"
done
log done
du -sh "$WORK" >&2; df -h / | tail -1 >&2
