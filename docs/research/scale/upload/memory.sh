#!/usr/bin/env bash
# Where a batched first commit's server memory goes (docs/PERFORMANCE.md,
# "Batched upload"): a fresh scratch leep-server (SQLite, file blobs) on
# localhost, the FILES-file scale tree committed into an empty repository,
# the server's VmRSS and VmHWM sampled every 100 ms, and the samples split
# at the request times in the server's log: the batches, then the create.
#
#   BIN=target/release WORK=/tmp/m docs/research/scale/upload/memory.sh
#   SRV_ARGS="--cache-bytes 0" ...   # server flags to compare
#
# BIN holds `leep`, `leep-server` and `leep-scale`. Never point it at a
# shared server: it is a load test.
set -euo pipefail
unset LEEP_SERVER LEEP_URL LEEP_TOKEN LEEP_EXTRA_HEADERS LEEP_REF LEEP_BLOB_UPLOAD_BATCH
REPO=$(cd "$(dirname "$0")/../../../.." && pwd)
BIN=$(cd "${BIN:?directory with leep, leep-server and leep-scale}" && pwd)
WORK=${WORK:?set WORK to an empty scratch directory}
FILES=${FILES:-100000}
PORT=${PORT:-7811}
export PATH="$BIN:$PATH" NO_COLOR=1
# shellcheck source=scripts/scale-lib.sh
. "$REPO/scripts/scale-lib.sh"
scale_require_empty_work
cd "$WORK"
URL=http://127.0.0.1:$PORT
METRICS=127.0.0.1:$((PORT + 1))
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT

mkdir -p srv
# shellcheck disable=SC2086
leep-server --listen "127.0.0.1:$PORT" --metrics-listen "$METRICS" \
  --meta "sqlite://$WORK/srv/meta.db?mode=rwc" --blobs "$WORK/srv/blobs" ${SRV_ARGS:-} \
  >"$WORK/server.log" 2>&1 &
SRV=$!
PIDS+=("$SRV")
scale_wait_ready "$SRV" "$URL"
export LEEP_CACHE_DIR=$WORK/cache
leep --server "$URL" init --ref main imp >/dev/null
# The working copy must name this scratch server before anything is written.
[[ $(jq -r .server imp/.leep/config.json) == "$URL" ]] || { echo "wrong server" >&2; exit 2; }
leep-scale tree --dir "$WORK/tree" --files "$FILES" >/dev/null
mv "$WORK"/tree/* imp/ && rmdir "$WORK/tree"
(while kill -0 "$SRV" 2>/dev/null; do
  echo "$(date +%s.%N) $(awk '/^VmRSS/{print $2}' "/proc/$SRV/status") $(awk '/^VmHWM/{print $2}' "/proc/$SRV/status")"
  sleep 0.1
done) >"$WORK/mem.tsv" 2>/dev/null &
PIDS+=("$!")
(cd imp && leep-scale measure --label import-commit --metrics "$METRICS" --server-pid "$SRV" \
  -- leep --server "$URL" commit -m "scale: $FILES-file tree") >"$WORK/measure.json"
sleep 3
cleanup
python3 -I - "$WORK" <<'PY'
import datetime, json, os, re, sys
d = sys.argv[1]
def ts(s):
    t = datetime.datetime.strptime(s[:26].rstrip("Z"), "%Y-%m-%dT%H:%M:%S.%f")
    return t.replace(tzinfo=datetime.timezone.utc).timestamp()
batches, create = [], None
for line in open(os.path.join(d, "server.log")):
    m = re.match(r"(\S+)Z\s+INFO request\{method=\w+ route=(\S+) .*latency_ms=([\d.]+)\}", line)
    if m:
        end = ts(m.group(1)); span = (end - float(m.group(3)) / 1000, end)
        if m.group(2) == "/v1/blobs/upload": batches.append(span)
        elif m.group(2) == "/v1/changesets": create = span
mem = [tuple(map(float, l.split())) for l in open(os.path.join(d, "mem.tsv")) if len(l.split()) == 3]
at = lambda t: ([x for x in mem if x[0] <= t] or mem[:1])[-1]
peak = lambda a, b: max(x[1] for x in mem if a <= x[0] <= b) / 1024
first, last = min(b[0] for b in batches), max(b[1] for b in batches)
m = json.load(open(os.path.join(d, "measure.json")))
print(json.dumps({
    "wall_s": round(m["wall_s"], 1), "requests": m["requests"], "batches": len(batches),
    "rss_mb_before": round(at(first)[1] / 1024),
    "rss_mb_end_of_batches": round(at(last)[1] / 1024),
    "peak_mb_batches": round(peak(first, last)),
    "peak_mb_create": round(peak(*create)),
    "rss_mb_after_create": round(at(create[1] + 0.3)[1] / 1024),
    "hwm_mb": round(at(create[1] + 0.3)[2] / 1024),
}))
PY
