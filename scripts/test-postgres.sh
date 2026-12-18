#!/usr/bin/env bash
# Start a throwaway Postgres for the test suite, run a command against it,
# and remove it afterwards.
#
#   scripts/test-postgres.sh cargo test --workspace
#   scripts/test-postgres.sh            # start one and print its URL; stop it
#                                       # with `scripts/test-postgres.sh --stop DIR`
#
# The command runs with LEEP_TEST_POSTGRES_URL pointing at the new server, so
# the Postgres tests run instead of skipping. Without it, each test binary that
# skips them prints `SKIPPED: postgres (set LEEP_TEST_POSTGRES_URL) in <binary>`,
# or fails if LEEP_TEST_REQUIRE_POSTGRES is set.
#
# Needs the Postgres server binaries (initdb, pg_ctl): on Debian/Ubuntu
# `apt-get install postgresql`, on macOS `brew install postgresql@16`. They are
# looked for on PATH, then in /usr/lib/postgresql/*/bin. The server listens on
# 127.0.0.1 on a free port, trusts local connections, keeps its data in a
# temporary directory and is stopped and deleted when the command ends.
# Must not run as root (initdb refuses).
set -euo pipefail

find_bin() {
  if command -v "$1" >/dev/null 2>&1; then
    command -v "$1"
    return
  fi
  local d
  for d in $(ls -d /usr/lib/postgresql/*/bin 2>/dev/null | sort -V -r) \
           /opt/homebrew/opt/postgresql@*/bin /usr/local/opt/postgresql@*/bin; do
    if [ -x "$d/$1" ]; then
      echo "$d/$1"
      return
    fi
  done
  echo "test-postgres: $1 not found; install the Postgres server (e.g. apt-get install postgresql)" >&2
  exit 1
}

if [ "${1:-}" = "--stop" ]; then
  "$(find_bin pg_ctl)" -D "$2/data" -m immediate stop >/dev/null 2>&1 || true
  rm -rf "$2"
  exit 0
fi

if [ "$(id -u)" = 0 ]; then
  echo "test-postgres: run as a normal user; initdb refuses root" >&2
  exit 1
fi

INITDB=$(find_bin initdb)
PG_CTL=$(find_bin pg_ctl)

dir=$(mktemp -d "${TMPDIR:-/tmp}/leep-pg.XXXXXX")
port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])' 2>/dev/null \
  || echo $((20000 + RANDOM % 20000)))

"$INITDB" -D "$dir/data" -U postgres --auth=trust --no-sync -E UTF8 >"$dir/initdb.log" 2>&1 || {
  cat "$dir/initdb.log" >&2
  exit 1
}
# The suite opens many databases and connections at once; fsync off because
# the data is thrown away.
"$PG_CTL" -D "$dir/data" -l "$dir/server.log" -w -t 60 \
  -o "-p $port -k $dir -c listen_addresses=127.0.0.1 -c max_connections=500 -c fsync=off -c synchronous_commit=off -c full_page_writes=off" \
  start >/dev/null || {
  cat "$dir/server.log" >&2
  exit 1
}

url="postgres://postgres@127.0.0.1:$port/postgres"

if [ $# -eq 0 ]; then
  echo "export LEEP_TEST_POSTGRES_URL=$url"
  echo "# stop and remove it with: $0 --stop $dir"
  exit 0
fi

cleanup() {
  "$PG_CTL" -D "$dir/data" -m immediate stop >/dev/null 2>&1 || true
  rm -rf "$dir"
}
trap cleanup EXIT INT TERM

echo "test-postgres: Postgres on $url" >&2
LEEP_TEST_POSTGRES_URL=$url "$@"
