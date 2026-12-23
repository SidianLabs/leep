#!/usr/bin/env bash
# Full checkout of a large repository (docs/PERFORMANCE.md, "Full checkout at
# 100,000 files"): a scratch release leep-server (SQLite, file blobs) on
# localhost, a synthetic tree imported in one commit, then cold and warm
# `leep init`, `status`, `switch -c`, a switch between branches a few files
# apart, a one-file commit and land, an init killed part way and its retry,
# and a git clone of the same tree, each on plain localhost and through a
# proxy adding DELAY_MS each way. Writes one JSON line per measurement to
# $WORK/results.jsonl.
#
#   cargo build --release -p leep-cli -p leep-server -p leep-soak
#   WORK=/tmp/scale scripts/scale-checkout.sh
#
# Never point it at a shared server: it is a load test.
set -euo pipefail

BIN=${BIN:-$(cd "$(dirname "$0")/.." && pwd)/target/release}
WORK=${WORK:?set WORK to an empty scratch directory}
FILES=${FILES:-100000}
RUNS=${RUNS:-3}
DELAY_MS=${DELAY_MS:-25}
PORT=${PORT:-7811}
GIT=${GIT:-1}
export PATH="$BIN:$PATH" NO_COLOR=1
unset LEEP_TOKEN LEEP_SERVER LEEP_URL

# shellcheck source=scripts/scale-lib.sh
. "$(dirname "$0")/scale-lib.sh"
scale_require_empty_work
for p in $(seq "$PORT" $((PORT + 4))); do scale_require_free_port "$p"; done
cd "$WORK"
OUT=$WORK/results.jsonl
LOCAL=http://127.0.0.1:$PORT
LAT=http://127.0.0.1:$((PORT + 2))
METRICS=127.0.0.1:$((PORT + 1))
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT

log() { echo "== $(date +%T) $*" >&2; }
disk() { df -h / | tail -1 >&2; }

# Every measurement goes through leep-scale measure; extra fields are added.
m() {
  local label=$1 extra=$2
  shift 2
  # shellcheck disable=SC2086
  leep-scale measure ${MOPTS:-} --label "$label" --metrics "$METRICS" --server-pid "$SRV" \
    --proxy-stats "$WORK/proxy.json" -- "$@" |
    jq -c --argjson x "$extra" '. + $x' | tee -a "$OUT" |
    jq -c '{l: .label, code: .exit, wall_s, requests, cli_peak_rss_mb, server_peak_rss_mb}' >&2
}

# Wait until the server has used under 5% of a core in three 5 s windows in
# a row: background indexing after the import comes in bursts, and would
# otherwise land in the measurements.
wait_idle() {
  local a b quiet=0
  for _ in $(seq 240); do
    a=$(awk '{print $14+$15}' "/proc/$SRV/stat")
    sleep 5
    b=$(awk '{print $14+$15}' "/proc/$SRV/stat")
    if (( b - a < 25 )); then quiet=$((quiet + 1)); else quiet=0; fi
    (( quiet >= 3 )) && return 0
  done
  log "server never went idle"
}

files() { find . -type f -not -path './.leep/*' | sed 's|^\./||' | sort; }
du_mb() { du -sm "$1" 2>/dev/null | cut -f1; }

log "server"
mkdir -p srv
leep-server --listen "127.0.0.1:$PORT" --metrics-listen "$METRICS" \
  --meta "sqlite://$WORK/srv/meta.db?mode=rwc" --blobs "$WORK/srv/blobs" \
  >"$WORK/srv/server.log" 2>&1 &
SRV=$!
PIDS+=("$SRV")
leep-scale proxy --listen "127.0.0.1:$((PORT + 2))" --upstream "127.0.0.1:$PORT" \
  --delay-ms "$DELAY_MS" --stats "$WORK/proxy.json" >"$WORK/proxy.log" 2>&1 &
PROXY=$!
PIDS+=("$PROXY")
scale_wait_ready "$SRV" "$LOCAL"
scale_wait_ready "$PROXY" "$LAT"

log "tree and import"
export LEEP_CACHE_DIR=$WORK/cache-import
leep --server "$LOCAL" init --ref main imp >/dev/null
leep-scale tree --dir "$WORK/tree" --files "$FILES" | tee "$WORK/tree.json" >&2
mv "$WORK"/tree/* imp/ && rmdir "$WORK/tree"
(cd imp && m import-commit '{"net":"local"}' leep commit -m "scale: $FILES-file tree" \
  && m import-land '{"net":"local"}' leep land)
rm -rf "$WORK/cache-import"
log "waiting for the server to finish indexing"
t0=$(date +%s)
wait_idle
echo "{\"label\":\"import-indexing\",\"wall_s\":$(( $(date +%s) - t0 ))}" >>"$OUT"
disk

# A branch five files away from main, for switching.
export LEEP_CACHE_DIR=$WORK/cache-import
(cd imp && leep switch -c scale/few >/dev/null &&
  for f in $(files | awk -v s=$((FILES / 5)) 'NR % s == 7' | head -5); do echo "scale edit" >>"$f"; done &&
  leep commit -m "scale: five files" >/dev/null && leep land --create --ref scale/few >/dev/null &&
  leep switch main >/dev/null)
rm -rf "$WORK/cache-import"

for net in local lat; do
  url=$LOCAL
  [[ $net == lat ]] && url=$LAT
  for r in $(seq "$RUNS"); do
    rm -rf "$WORK/wc" "$WORK/cache"
    export LEEP_CACHE_DIR=$WORK/cache
    wait_idle
    log "$net run $r: cold init"
    m init-cold "{\"net\":\"$net\",\"run\":$r}" leep --server "$url" init --ref main "$WORK/wc"
    echo "{\"label\":\"disk\",\"net\":\"$net\",\"run\":$r,\"checkout_mb\":$(du_mb "$WORK/wc"),\"cache_mb\":$(du_mb "$WORK/cache"),\"server_mb\":$(du_mb "$WORK/srv")}" >>"$OUT"
    rm -rf "$WORK/wc"
    log "$net run $r: warm init"
    m init-warm "{\"net\":\"$net\",\"run\":$r}" leep --server "$url" init --ref main "$WORK/wc"
    disk
  done

  # Working-copy operations in the last warm checkout.
  cd "$WORK/wc"
  for r in $(seq "$RUNS"); do
    m status "{\"net\":\"$net\",\"run\":$r}" leep status
  done
  for r in $(seq "$RUNS"); do
    m switch-c "{\"net\":\"$net\",\"run\":$r}" leep switch -c "scale/$net-new-$r"
    leep switch main >/dev/null
  done
  for r in $(seq "$RUNS"); do
    m switch-few "{\"net\":\"$net\",\"run\":$r,\"to\":\"scale/few\"}" leep switch scale/few
    m switch-few "{\"net\":\"$net\",\"run\":$r,\"to\":\"main\"}" leep switch main
  done
  leep switch -c "scale/$net-edit" >/dev/null
  f=$(files | sed -n "$((FILES / 2))p")
  echo first >>"$f"
  leep commit -m "scale: first edit" >/dev/null
  leep land --create --ref "scale/$net-edit" >/dev/null
  for r in $(seq "$RUNS"); do
    echo "edit $r" >>"$f"
    m commit-one "{\"net\":\"$net\",\"run\":$r}" leep commit -m "scale: edit $r"
    m land-one "{\"net\":\"$net\",\"run\":$r}" leep land
  done
  cd "$WORK"

  # Kill a cold init part way (once while downloading, once while writing
  # files), then finish it as the CLI says to.
  for at in download write; do
    rm -rf "$WORK/wc" "$WORK/cache"
    export LEEP_CACHE_DIR=$WORK/cache
    cold=$(jq -s --arg n "$net" '[.[] | select(.label == "init-cold" and .net == $n) | .wall_s] | sort | .[length/2|floor]' "$OUT")
    k=$(jq -n --argjson c "$cold" --arg at "$at" 'if $at == "download" then $c * 0.25 else $c * 0.75 end')
    wait_idle
    log "$net: init killed at ${k}s ($at)"
    MOPTS="--kill-after $k" m init-killed "{\"net\":\"$net\",\"at\":\"$at\"}" \
      leep --server "$url" init --ref main "$WORK/wc"
    written=$(find "$WORK/wc" -type f -not -path '*/.leep/*' | wc -l)
    cached=$(du_mb "$WORK/cache")
    hint=$(cd "$WORK/wc" && leep status 2>&1 >/dev/null | head -1 || true)
    echo "{\"label\":\"killed-state\",\"net\":\"$net\",\"at\":\"$at\",\"files_written\":$written,\"cache_mb\":$cached,\"status_says\":$(jq -Rn --arg s "$hint" '$s')}" >>"$OUT"
    head=$(cd "$WORK/wc" && leep --json log -n 1 main | jq -r '.entries[0].id')
    if [[ -n $hint ]]; then
      (cd "$WORK/wc" && m init-retry "{\"net\":\"$net\",\"at\":\"$at\",\"how\":\"checkout\"}" leep checkout "$head")
    else
      (cd "$WORK/wc" && m init-retry "{\"net\":\"$net\",\"at\":\"$at\",\"how\":\"sync\"}" leep sync)
    fi
    (cd "$WORK/wc" && leep status | tail -1 >&2)
  done
  rm -rf "$WORK/wc" "$WORK/cache"
done

if [[ $GIT == 1 ]] && command -v git >/dev/null; then
  log "git: one commit of the same tree, repacked, served by git daemon"
  cd "$WORK/imp"
  echo .leep >.git-exclude-tmp
  git init -q . && mv .git-exclude-tmp .git/info/exclude
  git -c user.name=scale -c user.email=scale@localhost add -A
  git -c user.name=scale -c user.email=scale@localhost commit -qm "scale tree"
  git repack -adq
  echo "{\"label\":\"git-repo\",\"pack_mb\":$(du_mb .git)}" >>"$OUT"
  cd "$WORK"
  git daemon --reuseaddr --base-path="$WORK" --export-all --listen=127.0.0.1 \
    --port=$((PORT + 3)) "$WORK/imp" >"$WORK/git-daemon.log" 2>&1 &
  GITD=$!
  PIDS+=("$GITD")
  leep-scale proxy --listen "127.0.0.1:$((PORT + 4))" --upstream "127.0.0.1:$((PORT + 3))" \
    --delay-ms "$DELAY_MS" --stats "$WORK/proxy-git.json" >/dev/null 2>&1 &
  GITP=$!
  PIDS+=("$GITP")
  sleep 1
  for p in "$GITD" "$GITP"; do
    kill -0 "$p" 2>/dev/null || { log "git daemon or its proxy exited; see $WORK/git-daemon.log"; exit 2; }
  done
  for net in local lat; do
    port=$((PORT + 3))
    [[ $net == lat ]] && port=$((PORT + 4))
    for r in $(seq "$RUNS"); do
      rm -rf "$WORK/gc"
      leep-scale measure --label git-clone --proxy-stats "$WORK/proxy-git.json" -- \
        git clone -q "git://127.0.0.1:$port/imp" "$WORK/gc" |
        jq -c --arg n "$net" --argjson r "$r" '. + {net: $n, run: $r}' | tee -a "$OUT" |
        jq -c '{l: .label, net, wall_s, cli_peak_rss_mb}' >&2
    done
    echo "{\"label\":\"disk\",\"net\":\"git\",\"checkout_mb\":$(du_mb "$WORK/gc")}" >>"$OUT"
    rm -rf "$WORK/gc"
  done
fi
du -sm "$WORK"/srv/blobs "$WORK"/srv/meta.db* >&2
disk
log "done: $OUT"
