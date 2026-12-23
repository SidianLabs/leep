#!/usr/bin/env bash
# Kill `leep init` while it writes files, finish the checkout as `leep status`
# says to, and check that nothing but the checked-out files is left: a
# `.NAME.leep-tmp-PID` file from the killed writer shows in `leep status` as
# added, and the next commit would record it (docs/PERFORMANCE.md, "Full
# checkout at 100,000 files", "Killed part way"). Exits 1 while that happens,
# 3 (inconclusive) when no kill landed while files were being written, and 0
# only when some did and none left a file.
#
#   cargo build --release -p leep-cli -p leep-server -p leep-soak
#   WORK=/tmp/killed scripts/scale-killed-checkout.sh
set -euo pipefail

BIN=${BIN:-$(cd "$(dirname "$0")/.." && pwd)/target/release}
WORK=${WORK:?set WORK to an empty scratch directory}
FILES=${FILES:-20000}
TRIES=${TRIES:-5}
PORT=${PORT:-7831}
export PATH="$BIN:$PATH" NO_COLOR=1
unset LEEP_TOKEN LEEP_SERVER LEEP_URL

# shellcheck source=scripts/scale-lib.sh
. "$(dirname "$0")/scale-lib.sh"
scale_require_empty_work
scale_require_free_port "$PORT"
mkdir -p "$WORK/srv"
cd "$WORK"
URL=http://127.0.0.1:$PORT
leep-server --listen "127.0.0.1:$PORT" --meta "sqlite://$WORK/srv/meta.db?mode=rwc" \
  --blobs "$WORK/srv/blobs" >"$WORK/srv/server.log" 2>&1 &
SRV=$!
trap 'kill $SRV 2>/dev/null || true' EXIT
scale_wait_ready "$SRV" "$URL"

export LEEP_CACHE_DIR=$WORK/cache
leep --server "$URL" init --ref main imp >/dev/null
leep-scale tree --dir "$WORK/tree" --files "$FILES" >/dev/null
mv "$WORK"/tree/* imp/ && rmdir "$WORK/tree"
(cd imp && leep commit -m "tree" >/dev/null && leep land >/dev/null)
head=$(cd imp && leep --json log -n 1 main | jq -r '.entries[0].id')

left=0
# Tries whose kill landed while files were being written: the only ones
# that can leave a temporary file. `leep status` says so before the finish.
during_write=0
for t in $(seq "$TRIES"); do
  rm -rf "$WORK/wc"
  leep --server "$URL" init --ref main "$WORK/wc" >/dev/null 2>&1 &
  pid=$!
  # Kill once a tenth of the files are written: the writer is mid-way.
  until [[ $(find "$WORK/wc" -type f -not -path '*/.leep/*' 2>/dev/null | wc -l) -ge $((FILES / 10)) ]]; do
    kill -0 "$pid" 2>/dev/null || break
    sleep 0.05
  done
  kill -9 "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
  if (cd "$WORK/wc" && leep status 2>&1 | grep -q 'was interrupted'); then
    during_write=$((during_write + 1))
    how="killed while writing"
  else
    how="killed before or after writing"
  fi
  (cd "$WORK/wc" && leep checkout "$head" >/dev/null 2>&1 || leep sync >/dev/null 2>&1)
  extra=$(cd "$WORK/wc" && leep status | grep -c 'leep-tmp-' || true)
  echo "try $t ($how): $(cd "$WORK/wc" && leep status | tail -1); $extra leftover temp file(s)"
  (cd "$WORK/wc" && leep status | grep 'leep-tmp-' || true)
  left=$((left + extra))
done
if ((left > 0)); then
  echo "FAIL: $left leftover temp file(s) shown as added after finishing the checkout"
  exit 1
fi
if ((during_write == 0)); then
  echo "inconclusive: no kill landed while files were being written; raise TRIES or FILES"
  exit 3
fi
echo "ok: no leftover temp files after $during_write kill(s) while writing"
