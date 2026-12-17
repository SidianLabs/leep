#!/usr/bin/env bash
# Run the whole test suite the way a release check needs it: every crate,
# the end-to-end tests and the Postgres tests, nothing skipped.
#
#   scripts/test-all.sh                  # cargo test --workspace --no-fail-fast
#   scripts/test-all.sh -- --test-threads 8   # extra arguments go to the test binaries
#
# Starts a throwaway Postgres (scripts/test-postgres.sh) unless
# LEEP_TEST_POSTGRES_URL is already set, and sets LEEP_TEST_REQUIRE_POSTGRES
# so a Postgres test without a database fails instead of passing unrun.
# Needs git on PATH (the git bridge and mirror tests) and the Postgres server
# binaries. See CONTRIBUTING.md, "Running the whole test suite".
set -euo pipefail
cd "$(dirname "$0")/.."

if ! command -v git >/dev/null 2>&1; then
  echo "test-all: git is not installed; the git bridge and mirror tests need it" >&2
  exit 1
fi

export LEEP_TEST_REQUIRE_POSTGRES=1
cmd=(cargo test --workspace --no-fail-fast "$@")
if [ -n "${LEEP_TEST_POSTGRES_URL:-}" ]; then
  exec "${cmd[@]}"
fi
exec scripts/test-postgres.sh "${cmd[@]}"
