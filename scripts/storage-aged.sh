#!/usr/bin/env bash
# The aged storage measurement: Leep's on-disk size at rest, after the
# search retention lapsed, against Git's for the same history (target: at
# most 2x), on the design of ADR 0109.
#
# The corpus is the land-driven one of ADR 0106, 0107 and 0109: Leep's own
# history at 89fb9ad, then 2,000 generated one-file edits imported five at
# a time (400 heads) beside a release server whose warmer indexes each
# head. The store is then aged in one of two orders:
#
#   A  retention lapses before the first seal: a server with derived
#      segments off retires the search rows no head keeps, then a server in
#      `retire` seals what is left;
#   B  retention lapses after it: a server in `retire` seals every row while
#      every head is inside the window, then one with a 1 s window expires
#      the segments' dead values (ADR 0109).
#
# Then, at rest: the server stopped, `gc --grace 0 --fence 0s
# --unsafe-no-fence`, VACUUM FULL (Postgres) or VACUUM (SQLite), and the
# sizes. Hidden debug flags only remove waits; every size threshold is the
# default.
#
# Usage:
#   CORPUS_GIT=<clone with 89fb9ad's full history> WORK=<dir> \
#     scripts/storage-aged.sh A [B ...]
# Environment:
#   LEEP_BIN    release binaries (default target/release); needs leep-server,
#               leep-git and examples/storage_breakdown
#   BACKEND     postgres (default) or sqlite
#   PG_ADMIN    Postgres admin URL (default $LEEP_TEST_POSTGRES_URL)
#   RUN         tag of the landed store, to land again for a variance run
#               (default 1)
#   CLEANUP=1   drop the databases and directories made, keeping the logs
#   SETTLE_MAX  seconds a server may take to settle before the run fails
#               (default 3600)
#   GITHUB_STEP_SUMMARY  where the per-part table goes as well (CI)
# Exits non-zero when an order is above 2x Git, `verify --full` is not
# clean, or the order's expiry did not run (see `verdict`).
set -euo pipefail

BASE=89fb9ad87b4f8d0461ef244a2b4e545d887e0048
BASE_COMMITS=231
EDITS=2000
STEP=5
: "${CORPUS_GIT:?set CORPUS_GIT to a git clone holding $BASE with its history}"
: "${WORK:?set WORK to a working directory}"
LEEP_BIN=${LEEP_BIN:-target/release}
BACKEND=${BACKEND:-postgres}
PG_ADMIN=${PG_ADMIN:-${LEEP_TEST_POSTGRES_URL:-}}
RUN=${RUN:-1}
[ "$#" -gt 0 ] || { echo "usage: $0 A|B [A|B ...]" >&2; exit 2; }
mkdir -p "$WORK"
WORK=$(cd "$WORK" && pwd)
LEEP_BIN=$(cd "$LEEP_BIN" && pwd)
TAG=$(printf '%s' "$(basename "$WORK")" | tr -c 'a-z0-9' '_')
if [ "$BACKEND" = postgres ]; then
    : "${PG_ADMIN:?set PG_ADMIN or LEEP_TEST_POSTGRES_URL}"
fi

log() { printf '[%s] %s\n' "$(date +%H:%M:%S)" "$*" >&2; }
die() { log "error: $*"; exit 1; }

# ---- stores ---------------------------------------------------------------

pg_url() { printf '%s/%s' "${PG_ADMIN%/*}" "$1"; }

# A Postgres database name for store NAME.
pg_name() { local n=${1//-/_}; printf 'aged_%s_%s' "$TAG" "${n,,}"; }

# meta_url NAME: a fresh metadata store (Postgres database or SQLite file).
meta_url() {
    if [ "$BACKEND" = postgres ]; then
        pg_url "$(pg_name "$1")"
    else
        printf 'sqlite://%s/%s.db?mode=rwc' "$WORK" "$1"
    fi
}

meta_create() { # NAME [TEMPLATE]
    if [ "$BACKEND" = postgres ]; then
        psql "$PG_ADMIN" -Atqc "DROP DATABASE IF EXISTS $(pg_name "$1")"
        if [ -n "${2:-}" ]; then
            psql "$PG_ADMIN" -Atqc "CREATE DATABASE $(pg_name "$1") TEMPLATE $(pg_name "$2")"
        else
            psql "$PG_ADMIN" -Atqc "CREATE DATABASE $(pg_name "$1")"
        fi
    else
        rm -f "$WORK/$1.db" "$WORK/$1.db-wal" "$WORK/$1.db-shm"
        if [ -n "${2:-}" ]; then
            # Fold the write-ahead log in first: a copy of the main file
            # alone loses the last writes.
            sql "$2" "PRAGMA wal_checkpoint(TRUNCATE)" >/dev/null
            cp "$WORK/$2.db" "$WORK/$1.db"
        fi
    fi
}

meta_drop() {
    if [ "$BACKEND" = postgres ]; then
        psql "$PG_ADMIN" -Atqc "DROP DATABASE IF EXISTS $(pg_name "$1")"
    else
        rm -f "$WORK/$1.db" "$WORK/$1.db-wal" "$WORK/$1.db-shm"
    fi
}

# sql NAME QUERY: tab-separated rows.
sql() {
    if [ "$BACKEND" = postgres ]; then
        psql "$(pg_url "$(pg_name "$1")")" -AtqF $'\t' -c "$2"
    else
        python3 -I -c '
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
for r in c.execute(sys.argv[2]):
    print("\t".join("" if v is None else str(v) for v in r))
' "$WORK/$1.db" "$2"
    fi
}

vacuum() {
    if [ "$BACKEND" = postgres ]; then
        sql "$1" "VACUUM FULL" >/dev/null
    else
        sql "$1" "VACUUM" >/dev/null
    fi
}

db_bytes() {
    if [ "$BACKEND" = postgres ]; then
        sql "$1" "SELECT pg_database_size(current_database())"
    else
        sql "$1" "SELECT (SELECT page_count FROM pragma_page_count()) * (SELECT page_size FROM pragma_page_size()) - (SELECT freelist_count FROM pragma_freelist_count()) * (SELECT page_size FROM pragma_page_size())"
    fi
}

dir_bytes() { find "$1" -type f -printf '%s\n' | awk '{s += $1} END {print s + 0}'; }

# ---- server ---------------------------------------------------------------

free_port() { python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'; }

# Background work runs within seconds (as in ADR 0107's measurement).
FAST=(--request-timeout 2s --background-repack-interval 1s --background-repack-fence 3s
      --auto-repack-check-interval 1s --auto-repack-max-age 2s
      --auto-repack-consolidate-age 2s --auto-compact-interval 2s)
# The search window lapses at once: every head but the current one is out.
LAPSED=(--search-retention 1s --search-retention-interval 1s
        --debug-search-retention-first 1s --debug-search-retention-skew 0s)
# Derived segment passes without their waits (seal and retire at once,
# every second); size limits and the expiry floor stay the defaults.
RETIRE=(--derived-segments retire --derived-segments-retire-families all
        --debug-derived-segments-quick --debug-derived-segments-first 0s
        --derived-segments-interval 1s --derived-segments-expire-after 1s)

SERVER_PID=
METRICS=
server_start() { # NAME BLOBS LOG FLAGS...
    local name=$1 blobs=$2 logf=$3
    shift 3
    local port mport
    port=$(free_port)
    mport=$(free_port)
    METRICS="http://127.0.0.1:$mport/metrics"
    "$LEEP_BIN/leep-server" --meta "$(meta_url "$name")" --blobs "file://$blobs" \
        --listen "127.0.0.1:$port" --metrics-listen "127.0.0.1:$mport" "$@" \
        >>"$logf" 2>&1 &
    SERVER_PID=$!
    for _ in $(seq 1 300); do
        curl -fsS "$METRICS" >/dev/null 2>&1 && return 0
        kill -0 "$SERVER_PID" 2>/dev/null || die "leep-server exited; see $logf"
        sleep 0.2
    done
    die "leep-server did not start; see $logf"
}

server_stop() {
    [ -n "$SERVER_PID" ] || return 0
    kill -TERM "$SERVER_PID" 2>/dev/null || true
    wait "$SERVER_PID" 2>/dev/null || true
    SERVER_PID=
}
trap server_stop EXIT

# Sums the series of metric `m` (`name{a="x",b="y"}`) that carry every
# label it names, in any order, from Prometheus text in field `f` onwards.
SUM_SERIES='
    BEGIN {
        n = index(m, "{"); name = n ? substr(m, 1, n - 1) : m
        k = n ? split(substr(m, n + 1, length(m) - n - 1), want, ",") : 0
    }
    {
        line = $f
        if (index(line, name) != 1) next
        c = substr(line, length(name) + 1, 1)
        if (c != "{" && c != "" && c != " ") next
        for (i = 1; i <= k; i++) if (!index(line, want[i])) next
        s += $NF
    }
    END { print s + 0 }'

# metric NAME_WITH_LABELS: the sum of the series that match it.
metric() {
    curl -fsS "$METRICS" 2>/dev/null | awk -v m="$1" -v f=1 "$SUM_SERIES"
}

# What changes while background work runs: the blob store's files and
# sizes, the derived rows per kind, uncompressed changeset rows.
fingerprint() { # NAME BLOBS
    {
        find "$2" -type f -printf '%P %s\n' | sort
        sql "$1" "SELECT kind, COUNT(*), SUM(LENGTH(value)) FROM derived GROUP BY kind ORDER BY kind"
        sql "$1" "SELECT COUNT(*) FROM changesets"
    } | sha256sum | cut -c1-16
}

# Loose objects other than segment blobs (which stay loose, ADR 0108).
loose_objects() {
    local n=0 f
    for f in "$1"/[0-9a-f][0-9a-f]/*; do
        [ -f "$f" ] || continue
        case "$(head -c 10 "$f" | tr -d '\0')" in
            leep:deriv | leep:gc-ma) ;;
            *) n=$((n + 1)) ;;
        esac
    done
    echo "$n"
}

plain_rows() {
    if [ "$BACKEND" = postgres ]; then
        sql "$1" "SELECT COUNT(*) FROM changesets WHERE substring(data from 1 for 4) <> '\\x28b52ffd'::bytea"
    else
        sql "$1" "SELECT COUNT(*) FROM changesets WHERE hex(substr(data, 1, 4)) <> '28B52FFD'"
    fi
}

# settle NAME BLOBS: until every loose object is packed, no pack waits to be
# deleted, every changeset row is compressed and nothing changed for STILL
# seconds.
settle() {
    local name=$1 blobs=$2 still=${STILL:-30} deadline=$((SECONDS + ${SETTLE_MAX:-3600}))
    local last= since=$SECONDS fp loose retired plain
    while :; do
        sleep 3
        kill -0 "$SERVER_PID" 2>/dev/null || die "leep-server exited while settling"
        fp=$(fingerprint "$name" "$blobs")
        loose=$(loose_objects "$blobs")
        retired=$(grep -c . "$blobs/packs/retired" 2>/dev/null || true)
        plain=$(plain_rows "$name")
        if [ "$fp" != "$last" ] || [ "$loose" != 0 ] || [ "${retired:-0}" != 0 ] || [ "$plain" != 0 ]; then
            last=$fp
            since=$SECONDS
        elif [ $((SECONDS - since)) -ge "$still" ]; then
            return 0
        fi
        [ "$SECONDS" -lt "$deadline" ] ||
            die "did not settle: loose $loose, retired packs $retired, plain rows $plain"
    done
}

# ---- corpus ---------------------------------------------------------------

corpus() {
    local g=$WORK/git
    [ -f "$g/.edits-done" ] && return 0
    log "corpus: $BASE plus $EDITS one-file edits"
    rm -rf "$g"
    # Fetched by id: a CI checkout has no local main, and a shallow one
    # lacks the history (the count fails it rather than measuring less).
    local sha
    sha=$(git -C "$CORPUS_GIT" rev-parse -q --verify "$BASE^{commit}") ||
        die "$CORPUS_GIT does not hold $BASE (fetch-depth 0 needed)"
    git init -q "$g"
    git -C "$g" fetch -q --no-tags "$CORPUS_GIT" "$sha"
    [ "$(git -C "$g" rev-list --count "$sha")" = "$BASE_COMMITS" ] ||
        die "$BASE has $(git -C "$g" rev-list --count "$sha") commits in $CORPUS_GIT, not $BASE_COMMITS: a shallow clone?"
    git -C "$g" checkout -q -B main "$sha"
    git -C "$g" config user.name "Dev"
    git -C "$g" config user.email "dev@example.org"
    git -C "$g" config commit.gpgsign false
    # No automatic gc repacking under the importer's reads.
    git -C "$g" config gc.auto 0
    # One line of a text file changed: a word of it replaced by another
    # word of the same file. Seeded, with fixed dates, so the commits are
    # the same on every run.
    python3 -I - "$g" "$EDITS" <<'PY'
import os, random, re, subprocess, sys
root, n = sys.argv[1], int(sys.argv[2])
rng = random.Random(0x5EED0109)
exts = (".rs", ".md", ".toml", ".sh", ".sql", ".yml", ".yaml", ".txt")
files = []
for p in subprocess.run(["git", "-C", root, "ls-files"], capture_output=True, text=True,
                        check=True).stdout.split("\n"):
    full = os.path.join(root, p)
    if p.endswith(exts) and os.path.isfile(full) and 0 < os.path.getsize(full) < 200_000:
        files.append(p)
files.sort()
word = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
for k in range(n):
    p = files[rng.randrange(len(files))]
    full = os.path.join(root, p)
    with open(full, encoding="utf-8", errors="surrogateescape") as f:
        lines = f.read().split("\n")
    at = rng.randrange(len(lines))
    words = word.findall("\n".join(lines[: 400]))
    hits = list(word.finditer(lines[at]))
    old = lines[at]
    if hits and words:
        m = hits[rng.randrange(len(hits))]
        lines[at] = old[: m.start()] + words[rng.randrange(len(words))] + old[m.end():]
    if lines[at] == old:
        lines[at] = old + " // " + str(k)
    with open(full, "w", encoding="utf-8", errors="surrogateescape") as f:
        f.write("\n".join(lines))
    when = str(1_700_000_000 + 600 * k) + " +0000"
    env = dict(os.environ, GIT_AUTHOR_DATE=when, GIT_COMMITTER_DATE=when)
    area = p.split("/")[1] if p.startswith("crates/") and "/" in p[7:] else p.split("/")[0]
    msg = f"{area}: edit {os.path.basename(p)} ({k})\n\nGenerated edit {k} of the storage corpus.\n"
    subprocess.run(["git", "-C", root, "add", "--", p], check=True)
    subprocess.run(["git", "-C", root, "commit", "-q", "-m", msg], check=True, env=env)
PY
    git -C "$g" rev-list --reverse "$BASE..main" >"$g/.edits"
    [ "$(wc -l <"$g/.edits")" = "$EDITS" ] || die "expected $EDITS edits"
    touch "$g/.edits-done"
}

# Git's size for the same commits: objects/ of a bare copy after
# `git repack -adf` and `git prune-packed` (and, for reference, `git gc`).
git_baseline() {
    [ -f "$WORK/git-bytes" ] && return 0
    local b
    for how in repack gc; do
        b=$WORK/git-$how.git
        rm -rf "$b"
        git clone -q --bare --no-local --single-branch --branch main "$WORK/git" "$b"
        # One thread: a threaded delta search gives a few KB more or less
        # from run to run on the same commits.
        if [ "$how" = repack ]; then
            git -C "$b" -c pack.threads=1 repack -adf -q
            git -C "$b" prune-packed
        else
            git -C "$b" -c pack.threads=1 gc -q
        fi
        dir_bytes "$b/objects" >"$WORK/git-bytes-$how"
        rm -rf "$b"
    done
    cp "$WORK/git-bytes-repack" "$WORK/git-bytes"
    log "git $(git --version | cut -d' ' -f3): repack -adf $(cat "$WORK/git-bytes-repack"), gc $(cat "$WORK/git-bytes-gc") bytes"
}

# An empty store at the current schema, vacuumed: the baseline the
# database is measured above.
empty_baseline() {
    local f=$WORK/empty-$BACKEND-bytes
    [ -f "$f" ] && return 0
    meta_create empty
    "$LEEP_BIN/leep-server" --meta "$(meta_url empty)" --blobs "file://$WORK/empty-blobs" migrate >/dev/null
    vacuum empty
    db_bytes empty >"$f"
    meta_drop empty
    rm -rf "$WORK/empty-blobs"
}

# ---- the land-driven store ------------------------------------------------

land() {
    local name=landed-$RUN dir=$WORK/landed-$BACKEND-$RUN
    [ -f "$dir/.done" ] && return 0
    log "land: import $BASE, then $((EDITS / STEP)) heads of $STEP edits ($BACKEND, run $RUN)"
    rm -rf "$dir"
    mkdir -p "$dir/blobs"
    meta_create "$name"
    local meta logf=$dir/server.log
    meta=$(meta_url "$name")
    "$LEEP_BIN/leep-server" --meta "$meta" --blobs "file://$dir/blobs" migrate >/dev/null
    "$LEEP_BIN/leep-git" import --meta "$meta" --blobs "file://$dir/blobs" \
        --git-dir "$WORK/git" --rev "$BASE" --set-ref main >"$dir/import.log" 2>&1
    # Derived segments off: nothing is sealed before an order says so.
    server_start "$name" "$dir/blobs" "$logf" "${FAST[@]}" --derived-segments off
    local warmed before i sha t0 missed=0
    warmed='leep_index_rows_total{kind="tree-trigrams-v2"}'
    for _ in $(seq 1 600); do
        [ "$(metric "$warmed")" != 0 ] && break
        sleep 0.1
    done
    t0=$SECONDS
    i=$STEP
    while [ "$i" -le "$EDITS" ]; do
        sha=$(sed -n "${i}p" "$WORK/git/.edits")
        before=$(metric "$warmed")
        # An import that fails is retried: it resumes where it stopped.
        # This masks a probable bug in the importer, not noise: once, an
        # import failed with "object could not be found" for a commit the
        # unchanged corpus held, when it had two packs. The likely cause is
        # gix-odb's lazy index loading under leep-git's concurrent prepare
        # tasks on a freshly opened store: a standalone gix 0.89 loop of
        # concurrent lookups on a fresh two-pack store fails the same way,
        # if far more rarely. gc.auto 0 keeps the corpus at one pack, which
        # may hide it too.
        local try
        for try in 1 2 3; do
            "$LEEP_BIN/leep-git" import --meta "$meta" --blobs "file://$dir/blobs" \
                --git-dir "$WORK/git" --rev "$sha" --set-ref main >>"$dir/import.log" 2>&1 && break
            [ "$try" -lt 3 ] || die "leep-git import of $sha failed; see $dir/import.log"
            log "land: import of $sha failed (try $try); again"
            sleep 1
        done
        # Each head warmed before the next moves the ref.
        local n=0
        while [ "$(metric "$warmed")" = "$before" ]; do
            n=$((n + 1))
            if [ "$n" -gt 300 ]; then
                missed=$((missed + 1))
                break
            fi
            sleep 0.1
        done
        i=$((i + STEP))
    done
    log "land: $((EDITS / STEP)) heads in $((SECONDS - t0)) s, $missed not seen warmed"
    echo "$missed" >"$dir/missed"
    settle "$name" "$dir/blobs"
    server_stop
    touch "$dir/.done"
}

# ---- aging ----------------------------------------------------------------

age() { # ORDER
    local order=$1 name="order$1-$RUN" dir=$WORK/order-$1-$BACKEND-$RUN
    local src=landed-$RUN landed=$WORK/landed-$BACKEND-$RUN
    log "order $order: from the landed store (run $RUN)"
    rm -rf "$dir"
    mkdir -p "$dir"
    cp -a "$landed/blobs" "$dir/blobs"
    meta_create "$name" "$src"
    local logf=$dir/server.log
    local t0=$SECONDS
    : >"$dir/metrics"
    phase() { # LABEL FLAGS...
        local label=$1
        shift
        log "order $order: $label"
        server_start "$name" "$dir/blobs" "$logf" "${FAST[@]}" "$@"
        settle "$name" "$dir/blobs"
        curl -fsS "$METRICS" | sed "s/^/$label /" >>"$dir/metrics"
        server_stop
    }
    case "$order" in
        A)
            # Retention retires the rows no head keeps, and (segments off)
            # the dead directory filters' rows; then the first seal.
            phase lapse --derived-segments off --derived-segments-expire-after 1s "${LAPSED[@]}"
            phase seal "${RETIRE[@]}" "${LAPSED[@]}"
            ;;
        B)
            # Every row sealed and retired inside the 14-day window; then a
            # 1 s window: segments drop their dead values.
            phase seal "${RETIRE[@]}"
            phase lapse "${RETIRE[@]}" "${LAPSED[@]}"
            ;;
        *) die "order must be A or B" ;;
    esac
    log "order $order: aged in $((SECONDS - t0)) s; at rest: gc, vacuum"
    "$LEEP_BIN/leep-server" --meta "$(meta_url "$name")" --blobs "file://$dir/blobs" \
        gc --grace 0 --fence 0s --unsafe-no-fence >"$dir/gc.log" 2>&1
    vacuum "$name"
    measure "$order" "$name" "$dir"
}

# The expiry evidence, in the order `result` records it.
COUNTERS=('leep_derived_segment_expiries_total{family="content-v1",trigger="aged"}'
    'leep_derived_segment_expiries_total{family="content-v1",trigger="dead"}'
    'leep_derived_segment_filters_expired_total'
    'leep_search_retention_rows_total{kind="tree-trigrams-v2",outcome="expired"}'
    'leep_search_retention_rows_total{kind="blob-trigrams-v2",outcome="deleted"}')
measure() { # ORDER NAME DIR
    local order=$1 name=$2 dir=$3 git db empty blobs out=$3/report.txt
    git=$(cat "$WORK/git-bytes")
    empty=$(cat "$WORK/empty-$BACKEND-bytes")
    db=$(($(db_bytes "$name") - empty))
    blobs=$(dir_bytes "$dir/blobs")
    {
        echo "order $order, $BACKEND, run $RUN"
        echo "git $(git --version | cut -d' ' -f3): repack -adf $git bytes, gc $(cat "$WORK/git-bytes-gc")"
        awk -v d="$db" -v b="$blobs" -v g="$git" -v gg="$(cat "$WORK/git-bytes-gc")" 'BEGIN {
            printf "database above empty %d, blob store %d, total %d = %.3fx git (repack -adf), %.3fx (gc)\n",
                d, b, d + b, (d + b) / g, (d + b) / gg }'
        echo "--- blob store"
        "$LEEP_BIN/examples/storage_breakdown" "$(meta_url "$name")" "file://$dir/blobs" |
            tee "$dir/breakdown.tsv"
        echo "--- database tables (bytes with indexes and toast)"
        if [ "$BACKEND" = postgres ]; then
            sql "$name" "SELECT relname, pg_total_relation_size(c.oid) FROM pg_class c
                JOIN pg_namespace n ON n.oid = c.relnamespace
                WHERE n.nspname = 'public' AND c.relkind = 'r' ORDER BY 2 DESC"
            echo "--- derived rows by kind (rows, heap bytes by pg_column_size)"
            sql "$name" "SELECT kind, COUNT(*), SUM(pg_column_size(d.*)) FROM derived d GROUP BY kind ORDER BY 3 DESC"
        else
            sql "$name" "SELECT name, SUM(pgsize) FROM dbstat GROUP BY name ORDER BY 2 DESC" 2>/dev/null ||
                echo "(dbstat not available)"
            echo "--- derived rows by kind (rows, key and value bytes)"
            sql "$name" "SELECT kind, COUNT(*), SUM(LENGTH(key) + LENGTH(value)) FROM derived GROUP BY kind ORDER BY 3 DESC"
        fi
        echo "--- expiry ran (counters summed over the aging servers)"
        for m in "${COUNTERS[@]}" 'leep_derived_segment_filter_rounds_aborted_total'; do
            printf '%s %s\n' "$m" "$(awk -v m="$m" -v f=2 "$SUM_SERIES" "$dir/metrics")"
        done
        grep -E 'retired derived segment blobs (condemned|deleted)|^collect: .*deleted|condemned:' "$dir/gc.log" || true
        echo "--- verify --full"
        if "$LEEP_BIN/leep-server" --meta "$(meta_url "$name")" --blobs "file://$dir/blobs" \
            verify --full >"$dir/verify.log" 2>&1; then
            echo "verify --full: clean"
        else
            echo "verify --full: exit $? (see $dir/verify.log)"
        fi
    } >"$out"
    cat "$out"
    local c=() m
    for m in "${COUNTERS[@]}"; do c+=("$(awk -v m="$m" -v f=2 "$SUM_SERIES" "$dir/metrics")"); done
    {
        echo "git=$git db=$db blobs=$blobs total=$((db + blobs))"
        echo "aged=${c[0]} dead=${c[1]} filters=${c[2]} expired=${c[3]} deleted=${c[4]}"
        echo "collected=$(sed -n 's/^collect: retired derived segment blobs deleted: //p' "$dir/gc.log")"
        echo "verify=$(grep -q '^verify --full: clean$' "$out" && echo clean || echo failed)"
        echo "missed=$(cat "$WORK/landed-$BACKEND-$RUN/missed")"
    } | tr ' ' '\n' >"$dir/result"
}

cleanup() {
    [ "${CLEANUP:-}" = 1 ] || return 0
    log "cleanup"
    meta_drop "landed-$RUN"
    for o in "$@"; do meta_drop "order$o-$RUN"; rm -rf "$WORK/order-$o-$BACKEND-$RUN/blobs"; done
    rm -rf "$WORK/landed-$BACKEND-$RUN/blobs"
}

# ---- verdict --------------------------------------------------------------

# Strict: every order at most 2x Git, verify clean, and its expiry evidence
# above zero, or the run fails. A table to $GITHUB_STEP_SUMMARY when set.
verdict() {
    local o dir r k fails=0 why
    local summary=${GITHUB_STEP_SUMMARY:-/dev/null}
    local parts
    parts=$(for o in "$@"; do
        awk -F'\t' '!/^#/ && NF >= 2 && $1 != "blob store total" { print $1 }' \
            "$WORK/order-$o-$BACKEND-$RUN/breakdown.tsv"
    done | sort -u)
    {
        echo "### Aged storage at rest ($BACKEND)"
        echo
        echo "Git $(git --version | cut -d' ' -f3), \`repack -adf\`: $(cat "$WORK/git-bytes") bytes. Bar: at most 2.000x."
        echo
        printf '| part |'; for o in "$@"; do printf ' order %s |' "$o"; done; echo
        printf '|---|'; for o in "$@"; do printf -- '---:|'; done; echo
        while IFS= read -r part; do
            printf '| %s |' "$part"
            for o in "$@"; do
                printf ' %s |' "$(awk -F'\t' -v p="$part" '$1 == p { print $2 }' \
                    "$WORK/order-$o-$BACKEND-$RUN/breakdown.tsv")"
            done
            echo
        done <<<"$parts"
        for k in blobs db total; do
            printf '| %s |' "$(case $k in blobs) echo "**blob store**" ;; db) echo "**database above empty**" ;; total) echo "**total**" ;; esac)"
            for o in "$@"; do printf ' %s |' "$(sed -n "s/^$k=//p" "$WORK/order-$o-$BACKEND-$RUN/result")"; done
            echo
        done
        printf '| heads not seen warmed |'
        for o in "$@"; do printf ' %s |' "$(sed -n 's/^missed=//p' "$WORK/order-$o-$BACKEND-$RUN/result")"; done
        echo
        printf '| **x Git** |'
        for o in "$@"; do
            r=$WORK/order-$o-$BACKEND-$RUN/result
            printf ' %s |' "$(awk -F= '{ v[$1] = $2 } END { printf "%.3f", v["total"] / v["git"] }' "$r")"
        done
        echo
        echo
    } >>"$summary"
    for o in "$@"; do
        dir=$WORK/order-$o-$BACKEND-$RUN
        why=$(awk -F= -v o="$o" '{ v[$1] = $2 }
            END {
                if (v["total"] > 2 * v["git"])
                    printf "%.3fx Git, above 2.000x; ", v["total"] / v["git"]
                if (v["verify"] != "clean") printf "verify --full failed; "
                if (v["missed"] != "0") printf "%s heads not seen warmed while landing; ", v["missed"]
                if (o == "B" && v["aged"] + v["dead"] == 0) printf "no aged or dead segment expiry; "
                if (o == "B" && v["filters"] + 0 == 0) printf "no directory filter expired; "
                if (o == "B" && v["collected"] + 0 == 0) printf "gc deleted no derived segment blob; "
                if (o == "A" && v["expired"] + 0 == 0) printf "retention expired no filter row; "
                if (o == "A" && v["deleted"] + 0 == 0) printf "retention deleted no blob row; "
            }' "$dir/result")
        if [ -n "$why" ]; then
            log "order $o: FAIL: ${why%; }"
            echo "**Order $o failed:** ${why%; }" >>"$summary"
            fails=$((fails + 1))
        else
            log "order $o: pass"
        fi
    done
    [ "$fails" = 0 ]
}

corpus
git_baseline
empty_baseline
land
for o in "$@"; do age "$o"; done
status=0
verdict "$@" || status=1
cleanup "$@"
exit "$status"
