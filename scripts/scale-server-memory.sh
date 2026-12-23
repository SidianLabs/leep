#!/usr/bin/env bash
# Is the server's memory after a large import a bounded cache or growth?
# (docs/PERFORMANCE.md, "Full checkout at 100,000 files", "Server memory".)
# A scratch release leep-server (SQLite, file blobs), FILES files imported in
# one commit, then ROUNDS cold `leep init`s of the whole tree; every 5 s one
# line with the server's resident memory and its cache gauges (blob cache,
# pack cache, the derived-data caches summed) goes to $WORK/memory.tsv.
# Extra server flags (say `--cache-bytes 0`) go in SERVER_ARGS.
#
#   cargo build --release -p leep-cli -p leep-server -p leep-soak
#   WORK=/tmp/mem scripts/scale-server-memory.sh
set -euo pipefail

BIN=${BIN:-$(cd "$(dirname "$0")/.." && pwd)/target/release}
WORK=${WORK:?set WORK to an empty scratch directory}
FILES=${FILES:-100000}
ROUNDS=${ROUNDS:-8}
PORT=${PORT:-7841}
SERVER_ARGS=${SERVER_ARGS:-}
export PATH="$BIN:$PATH" NO_COLOR=1
unset LEEP_TOKEN LEEP_SERVER LEEP_URL

# shellcheck source=scripts/scale-lib.sh
. "$(dirname "$0")/scale-lib.sh"
scale_require_empty_work
scale_require_free_port "$PORT"
scale_require_free_port $((PORT + 1))
mkdir -p "$WORK/srv"
cd "$WORK"
URL=http://127.0.0.1:$PORT
METRICS=127.0.0.1:$((PORT + 1))
# shellcheck disable=SC2086
leep-server --listen "127.0.0.1:$PORT" --metrics-listen "$METRICS" $SERVER_ARGS \
  --meta "sqlite://$WORK/srv/meta.db?mode=rwc" --blobs "$WORK/srv/blobs" \
  >"$WORK/srv/server.log" 2>&1 &
SRV=$!
trap 'kill $SRV 2>/dev/null || true' EXIT
scale_wait_ready "$SRV" "$URL"

T0=$(date +%s)
phase=start
echo "$phase" >"$WORK/phase"
sample() {
  local m rss
  m=$(curl -s "http://$METRICS/metrics")
  rss=$(awk '/VmRSS/ {print int($2 / 1024)}' "/proc/$SRV/status")
  printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$(( $(date +%s) - T0 ))" "$(cat "$WORK/phase")" "$rss" \
    "$(awk '/^leep_blob_cache_bytes / {print int($2 / 1048576)}' <<<"$m")" \
    "$(awk '/^leep_pack_cache_bytes / {print int($2 / 1048576)}' <<<"$m")" \
    "$(awk '/^leep_derive_cache_bytes\{/ {s += $2} END {print int(s / 1048576)}' <<<"$m")"
}
printf 'seconds\tphase\trss_mb\tblob_cache_mb\tpack_cache_mb\tderive_caches_mb\n' >"$WORK/memory.tsv"
(while kill -0 "$SRV" 2>/dev/null; do sample >>"$WORK/memory.tsv"; sleep 5; done) &
SAMPLER=$!
trap 'kill $SRV $SAMPLER 2>/dev/null || true' EXIT

echo import >"$WORK/phase"
export LEEP_CACHE_DIR=$WORK/cache-import
leep --server "$URL" init --ref main imp >/dev/null
leep-scale tree --dir "$WORK/tree" --files "$FILES" >/dev/null
mv "$WORK"/tree/* imp/ && rmdir "$WORK/tree"
(cd imp && leep commit -m tree >/dev/null && leep land >/dev/null)
rm -rf "$WORK/imp" "$WORK/cache-import"
echo idle-after-import >"$WORK/phase"
sleep 240
for r in $(seq "$ROUNDS"); do
  echo "init-$r" >"$WORK/phase"
  rm -rf "$WORK/wc" "$WORK/cache"
  LEEP_CACHE_DIR=$WORK/cache leep --server "$URL" init --ref main "$WORK/wc" >/dev/null
done
rm -rf "$WORK/wc" "$WORK/cache"
echo idle-end >"$WORK/phase"
sleep 60
column -t "$WORK/memory.tsv" 2>/dev/null || cat "$WORK/memory.tsv"
