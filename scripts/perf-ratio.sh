#!/usr/bin/env bash
# The ratio bench (ADR 0081; docs/PERFORMANCE.md, "Ratio bench in CI"): run
# a base server (A) and a changed one (B) in turn on this machine, A B A B,
# under a short leep-land-bench and a 200-agent leep-swarm, and compare the
# runs with leep-perf-compare. A warm-up run of the base comes first and is
# shown but not judged: on CI runners the first run was the slowest. Counts
# and work per land gate hard; wall time gates only on collapses (p99 only
# when both B runs are slow); pool peaks are shown and not judged. When only
# p99 checks alarm, one more A and B run (a3, b3) confirm or clear them; at
# most one such pair is run.
#
# Usage:
#   scripts/perf-ratio.sh --pg postgres://user@host:5432/postgres \
#     --base DIR --pr DIR [--out DIR]
#
# --base and --pr are directories holding a release `leep-server`; --pr
# also holds the `leep-land-bench`, `leep-swarm` and `leep-perf-compare`
# that drive and judge both (the generator stays the same on both sides).
# Give the same directory twice for an A/A run. --pg is any database on a
# Postgres 16 server the user may create databases on; every run gets a
# fresh database, dropped afterwards. On 4 or more CPUs the server is
# pinned to CPUs 0-1 and the generators to 2-3, as on the dev box.
#
# To compare your working tree with its merge base locally:
#   cargo build --release -p leep-server -p leep-soak
#   mkdir -p /tmp/pr && cp target/release/leep-{server,land-bench,swarm,perf-compare} /tmp/pr/
#   git worktree add /tmp/base "$(git merge-base HEAD origin/main)"
#   (cd /tmp/base && cargo build --release -p leep-server) && mkdir -p /tmp/base-bin \
#     && cp target/release/leep-server /tmp/base-bin/    # same CARGO_TARGET_DIR
#   scripts/perf-ratio.sh --pg postgres://... --base /tmp/base-bin --pr /tmp/pr
set -euo pipefail

pg=""
base=""
pr=""
out=""
while [ $# -gt 0 ]; do
  case "$1" in
    --pg) pg=$2; shift 2 ;;
    --base) base=$2; shift 2 ;;
    --pr) pr=$2; shift 2 ;;
    --out) out=$2; shift 2 ;;
    -h|--help) sed -n '2,30p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

die() { echo "error: $*" >&2; exit 2; }
[ -n "$pg" ] || die "--pg is required"
[ -x "$base/leep-server" ] || die "no leep-server in --base $base"
for b in leep-server leep-land-bench leep-swarm leep-perf-compare; do
  [ -x "$pr/$b" ] || die "no $b in --pr $pr"
done
# For tests of this script only: a command run as `CMD NAME DIR BIN` in
# place of each server run, which writes that run's results to DIR; BIN is
# the directory of the server the run would start.
fake_run=${LEEP_PERF_RUN_CMD:-}
[ -n "$fake_run" ] || command -v psql >/dev/null || die "psql is required"
out=${out:-$(mktemp -d)}
mkdir -p "$out"

# Workload. Small enough for about three minutes in all; the server's pool
# is shrunk with it, so 200 agents press it as 1,000 press 32 connections.
POOL=${LEEP_PERF_POOL:-8}
LAND_AGENTS=${LEEP_PERF_LAND_AGENTS:-32}
LAND_SECONDS=${LEEP_PERF_LAND_SECONDS:-8}
SWARM_AGENTS=${LEEP_PERF_SWARM_AGENTS:-200}
SWARM_SECONDS=${LEEP_PERF_SWARM_SECONDS:-20}
SWARM_RAMP=${LEEP_PERF_SWARM_RAMP:-5}

if [ "$(nproc)" -ge 4 ]; then
  server_cpus=(taskset -c 0,1)
  load_cpus=(taskset -c 2,3)
else
  server_cpus=()
  load_cpus=()
fi

base_url=${pg%/*}
port=17471
server_pid=""
db=""
cleanup() {
  if [ -n "$server_pid" ]; then kill "$server_pid" 2>/dev/null || true; wait "$server_pid" 2>/dev/null || true; fi
  if [ -n "$db" ]; then psql -q "$pg" -c "DROP DATABASE IF EXISTS $db WITH (FORCE)" >/dev/null 2>&1 || true; fi
}
trap cleanup EXIT

run() {
  local name=$1 bin=$2
  local dir=$out/$name
  rm -rf "$dir"; mkdir -p "$dir/blobs"
  if [ -n "$fake_run" ]; then
    $fake_run "$name" "$dir" "$bin"
    return
  fi
  db=leep_perf_${name}_$$
  psql -q "$pg" -c "DROP DATABASE IF EXISTS $db WITH (FORCE)" -c "CREATE DATABASE $db" >/dev/null
  local url=$base_url/$db
  # Ports this script picks, so that a base server of any age works (one
  # older than the listening lines' log target says nothing at warn). The
  # start is ours only once our pid owns both sockets: a port taken
  # meanwhile makes our server exit on the bind error, and the bench would
  # otherwise drive whatever answers there; then the next ports are tried.
  local api="" metrics="" started=""
  for _ in $(seq 1 10); do
    port=$((port + 2))
    port_free "$port" && port_free $((port + 1)) || continue
    RUST_LOG=warn "${server_cpus[@]}" "$bin/leep-server" --listen "127.0.0.1:$port" \
      --metrics-listen "127.0.0.1:$((port + 1))" --meta "$url" --blobs "file://$dir/blobs" \
      --meta-pool-size "$POOL" >"$dir/server.log" 2>&1 &
    server_pid=$!
    own=0
    wait_own "$server_pid" "$port" $((port + 1)) || own=$?
    if [ "$own" = 0 ]; then
      started=1
      break
    fi
    [ "$own" = 2 ] && die "$name: cannot show which process listens on 127.0.0.1:$port (needs ss that shows processes, or lsof), so an answer there may not be our server's"
    # A server that lost its port exits on its own; give it the time to
    # say why before stopping it.
    for _ in $(seq 1 25); do kill -0 "$server_pid" 2>/dev/null || break; sleep 0.2; done
    kill "$server_pid" 2>/dev/null || true; wait "$server_pid" 2>/dev/null || true; server_pid=""
    grep -q "Address already in use" "$dir/server.log" ||
      { cat "$dir/server.log" >&2; die "$name: server did not start"; }
    echo "   $name: port $port or $((port + 1)) was taken; trying the next ones"
  done
  [ -n "$started" ] || die "$name: no free ports in 10 tries"
  api=http://127.0.0.1:$port metrics=http://127.0.0.1:$((port + 1))
  echo "== $name ($bin): land bench, $LAND_AGENTS agents for ${LAND_SECONDS}s"
  local cpu0 tx0
  cpu0=$(server_cpu_ticks) tx0=$(db_commits "$db")
  "${load_cpus[@]}" "$pr/leep-land-bench" --server "$api" --metrics "$metrics" --target land \
    --agents "$LAND_AGENTS" --duration "$LAND_SECONDS" --files 2 --json "$dir/land.json" \
    >"$dir/land.txt" || { alive "$name" "land bench" "$dir"; die "$name: the land bench failed"; }
  alive "$name" "land bench" "$dir"
  # Not gated: context for reading a wall-time verdict. Equal work per land
  # with unequal wall time points at the runner, not the change.
  echo "   $name land bench: server CPU $(( ($(server_cpu_ticks) - cpu0) * 1000 / $(getconf CLK_TCK) )) ms," \
    "Postgres commits $(( $(db_commits "$db") - tx0 )), load $(cut -d' ' -f1-3 /proc/loadavg)"
  echo "== $name: swarm, $SWARM_AGENTS agents for ${SWARM_SECONDS}s"
  "${load_cpus[@]}" "$pr/leep-swarm" --server "$api" --metrics "$metrics" --database-url "$url" \
    --agents "$SWARM_AGENTS" --think-ms 500 --duration "$SWARM_SECONDS" --ramp "$SWARM_RAMP" \
    --json "$dir/swarm.json" >"$dir/swarm.txt" ||
    { alive "$name" swarm "$dir"; die "$name: the swarm failed"; }
  alive "$name" swarm "$dir"
  kill "$server_pid"; wait "$server_pid" 2>/dev/null || true; server_pid=""
  psql -q "$pg" -c "DROP DATABASE IF EXISTS $db WITH (FORCE)" >/dev/null; db=""
}

# Stop unless the server of run $1 lived through its load $2: a server that
# died would leave readings of whatever it answered before.
alive() {
  kill -0 "$server_pid" 2>/dev/null && return 0
  local status=0
  wait "$server_pid" 2>/dev/null || status=$?
  server_pid=""
  tail -n 20 "$3/server.log" >&2 || true
  die "$1: the server exited (status $status) during the $2"
}

# Whether nothing listens on 127.0.0.1:$1 yet.
port_free() {
  ! (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null
}

# The pids listening on 127.0.0.1:$1, one a line, from ss where it shows
# processes (Linux), else lsof (macOS); status 2 where neither can.
port_owners() {
  # Whole outputs in variables, not `| grep -q`: under pipefail a grep that
  # ends first can fail the pipe while ss still writes.
  local all=""
  command -v ss >/dev/null && all=$(ss -ltnpH 2>/dev/null || true)
  if [[ $all == *pid=* ]]; then
    all=$(ss -ltnpH "sport = :$1" 2>/dev/null || true)
    printf '%s\n' "$all" | grep -o 'pid=[0-9]*' | cut -d= -f2 || true
  elif command -v lsof >/dev/null; then
    lsof -nP -iTCP:"$1" -sTCP:LISTEN -t 2>/dev/null || true
  else
    return 2
  fi
}

# Wait until the server `pid` answers /v1/health on 127.0.0.1:$2 and owns
# the sockets on ports $2 and $3. Status 1 if it exits first, another
# process owns one of them, or 20 s pass; 2 if no owner can be shown.
wait_own() {
  local pid=$1 api=$2 metrics=$3 p owners mine
  for _ in $(seq 1 100); do
    kill -0 "$pid" 2>/dev/null || return 1
    if curl -sf "http://127.0.0.1:$api/v1/health" >/dev/null 2>&1; then
      mine=0
      for p in "$api" "$metrics"; do
        owners=$(port_owners "$p") || return 2
        if [[ $'\n'$owners$'\n' == *$'\n'$pid$'\n'* ]]; then
          mine=$((mine + 1))
        elif [ -n "$owners" ]; then
          return 1
        fi
      done
      [ "$mine" = 2 ] && return 0
    fi
    sleep 0.2
  done
  return 1
}

# User plus system CPU ticks of the running server, 0 where /proc is absent.
server_cpu_ticks() {
  awk '{print $14 + $15}' "/proc/$server_pid/stat" 2>/dev/null || echo 0
}
db_commits() {
  psql -qtA "$pg" -c "SELECT xact_commit FROM pg_stat_database WHERE datname = '$1'" 2>/dev/null || echo 0
}

started=$(date +%s)
run w0 "$base"
run a1 "$base"
run b1 "$pr"
run a2 "$base"
run b2 "$pr"
echo "== runs took $(( $(date +%s) - started ))s; results in $out"
compare() {
  "$pr/leep-perf-compare" --warmup "$out/w0" --a "$out/a1,$out/a2" --b "$out/b1,$out/b2" "$@"
}
# Status 3: only p99 checks alarmed. One more pair, then the final verdict;
# a second 3 is an error, so the job never runs more than one extra pair.
status=0
compare || status=$?
[ "$status" = 3 ] || exit "$status"
echo "== only p99 checks alarmed: one more pair to confirm or clear them"
run a3 "$base"
run b3 "$pr"
status=0
compare --extra-a "$out/a3" --extra-b "$out/b3" || status=$?
[ "$status" != 3 ] || die "leep-perf-compare asked for another pair after the third"
exit "$status"
