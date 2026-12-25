#!/usr/bin/env bash
# The lazy-read sweep (ADR 0069): find every read of a tree created without
# its nodes that happens outside the walk scope that could derive it again.
#
# It runs the leep-derive and leep-server tests with every repository
# creating trees lazily (LEEP_TEST_LAZY_CREATE=1) and the caches emptied
# before every read from the blob store (LEEP_TEST_FORGET_LAZY_TREES=log).
# A read that then finds nothing records its site once, as its walk scope
# size and its leep stack frames, and goes on with the node, so one run
# finds every site. So does a read under no walk scope that the caches
# answer: emptying them does not forget who built a tree in this process,
# so such a read never misses here, and would on a server that did not
# build it. It fails when no line of scripts/lazy-read-sweep/allow.txt
# allows a site (scripts/lazy-read-sweep/unlisted.awk), or when a test fails.
#
# The tests in scripts/lazy-read-sweep/eager.txt assume stored trees; they
# run in a second pass without forced lazy creation, still in log mode. The
# tests in skip.txt do not run; each line says why. Nor do #[ignore] tests,
# in either pass.
#
# Usage: scripts/lazy-read-sweep.sh [--keep DIR]
# Memory stores only; it reports, and is not a required check yet.
# LEEP_SWEEP_BUILD_TIMEOUT bounds the listing, which builds the tests
# (default 1h), and LEEP_SWEEP_TIMEOUT each pass (default 2h); both take
# `timeout` syntax.
set -euo pipefail

keep=""
while [ $# -gt 0 ]; do
  case "$1" in
    --keep)
      [ $# -ge 2 ] || { echo "--keep needs a directory" >&2; exit 2; }
      keep=$(mkdir -p "$2" && cd "$2" && pwd); shift 2 ;;
    -h|--help) sed -n '2,25p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
command -v timeout > /dev/null || { echo "needs timeout (GNU coreutils)" >&2; exit 2; }
# With it every unscoped read errors before its miss is logged.
if [ -n "${LEEP_TEST_REQUIRE_SCOPE:-}" ] && [ "$LEEP_TEST_REQUIRE_SCOPE" != 0 ]; then
  echo "unset LEEP_TEST_REQUIRE_SCOPE: it fails a read before the sweep can log it" >&2
  exit 2
fi
cd "$(dirname "$0")/.."
data=scripts/lazy-read-sweep
out=${keep:-$(mktemp -d "${TMPDIR:-/tmp}/lazy-read-sweep.XXXXXX")}
[ -n "$keep" ] || trap 'rm -rf "$out"' EXIT
limit=${LEEP_SWEEP_TIMEOUT:-2h}
build_limit=${LEEP_SWEEP_BUILD_TIMEOUT:-1h}

# Test names, one per line, without comments or blank lines.
names() { sed -e 's/#.*//' -e 's/[[:space:]]*$//' -e '/^$/d' "$1"; }
totals() {
  grep '^test result' "$1" | awk '{p+=$4; f+=$6; i+=$8} END {print p+0, f+0, i+0}'
}
# A pass that failed to build or timed out shows no failed test: show why.
show_tail() { echo "last lines of $1:"; tail -n 30 "$1" | sed 's/^/  /'; }
# allow.txt names frames by path (`<leep_derive::repo::Repo>::read_tree`).
# Debug info that names inlined functions without their paths
# (line-tables-only) turns the frames into bare names no line can match,
# and every site would be reported as unlisted: stop instead. The logger
# drops its own frames by path, so a bare one left first shows it. Without
# debug info the frames come from the symbol table, which has the paths.
paths_or_stop() {
  if grep -Eq '^LAZY-SWEEP-SITE .* scope=[0-9]+ (log_sweep_site|missing_tree|check_read_scope)( <|$)' "$1"; then
    echo "the logged frames carry no paths (the logger's own frame is a bare name), so"
    echo "no line of allow.txt can match them. The tests were built with debug info that"
    echo "names functions without their paths: CARGO_PROFILE_DEV_DEBUG=${CARGO_PROFILE_DEV_DEBUG:-unset},"
    echo "CARGO_PROFILE_TEST_DEBUG=${CARGO_PROFILE_TEST_DEBUG:-unset} (line-tables-only does this)."
    echo "Build with both set to 0, which takes the frames from the symbol table."
    echo "First site logged ($1):"
    grep -m 1 '^LAZY-SWEEP-SITE ' "$1" | cut -c 1-300 | sed 's/^/  /'
    exit 2
  fi
}

unset LEEP_TEST_POSTGRES_URL
crates=(-p leep-derive -p leep-server)

# A name that matches no test runs nothing and passes, so check every name.
echo "listing tests (log in $out/list.log)"
if ! timeout "$build_limit" cargo test "${crates[@]}" -- --list > "$out/list.log" 2>&1; then
  show_tail "$out/list.log"
  exit 1
fi
sed -n 's/: test$//p' "$out/list.log" | sort -u > "$out/all-tests"
stale=$( (names "$data/skip.txt"; names "$data/eager.txt") | sort -u | comm -23 - "$out/all-tests")
if [ -n "$stale" ]; then
  echo "names in skip.txt or eager.txt that are not tests:"
  echo "$stale" | sed 's/^/  /'
  exit 1
fi

# One test that reads on its own (a `T` line of allow.txt) shows, in
# seconds, whether the frames carry paths before an hour of passes.
probe=lazy_tree_tests::an_inherited_unstored_directory_outlives_its_origin
if grep -qx "$probe" "$out/all-tests"; then
  echo "probe: $probe (log in $out/probe.log)"
  LEEP_TEST_LAZY_CREATE=1 LEEP_TEST_FORGET_LAZY_TREES=log LEEP_TEST_SWEEP_LOG="$out/probe-sites.log" \
    timeout "$limit" cargo test "${crates[@]}" -- --exact "$probe" > "$out/probe.log" 2>&1 || true
  [ -f "$out/probe-sites.log" ] && paths_or_stop "$out/probe-sites.log"
fi

both=$(comm -12 <(names "$data/skip.txt" | sort -u) <(names "$data/eager.txt" | sort -u))
if [ -n "$both" ]; then
  echo "names in both skip.txt and eager.txt:"
  echo "$both" | sed 's/^/  /'
  exit 1
fi

skip_args=()
while read -r t; do skip_args+=(--skip "$t"); done < <(names "$data/skip.txt"; names "$data/eager.txt")
eager=()
while read -r t; do eager+=("$t"); done < <(names "$data/eager.txt")

export LEEP_TEST_FORGET_LAZY_TREES=log LEEP_TEST_SWEEP_LOG="$out/sites.log"
: > "$LEEP_TEST_SWEEP_LOG"

failed=0
# Whether both passes ran to the end: lines no site used say something only
# then.
complete=1
echo "pass 1: lazy creation forced (log in $out/lazy.log)"
if ! LEEP_TEST_LAZY_CREATE=1 timeout "$limit" cargo test "${crates[@]}" --no-fail-fast -- \
  --exact "${skip_args[@]}" > "$out/lazy.log" 2>&1; then
  failed=1
  grep -q '^error: [0-9]* targets\? failed' "$out/lazy.log" || complete=0
  show_tail "$out/lazy.log"
fi
read -r p f i < <(totals "$out/lazy.log")
echo "pass 1: $p passed, $f failed, $i ignored"

echo "pass 2: ${#eager[@]} tests that assume stored trees (log in $out/eager.log)"
: > "$out/eager.log"
if [ ${#eager[@]} -gt 0 ]; then
  if ! timeout "$limit" cargo test "${crates[@]}" --no-fail-fast -- --exact "${eager[@]}" \
    > "$out/eager.log" 2>&1; then
    failed=1
    grep -q '^error: [0-9]* targets\? failed' "$out/eager.log" || complete=0
    show_tail "$out/eager.log"
  fi
fi
read -r p f i < <(totals "$out/eager.log")
echo "pass 2: $p passed, $f failed, $i ignored"
if [ $((p + f + i)) -lt ${#eager[@]} ]; then
  echo "pass 2 ran $((p + f + i)) of the ${#eager[@]} tests in eager.txt"
  failed=1
fi

if [ $failed = 1 ]; then
  echo "failed tests (fix them, or list them in eager.txt or skip.txt with why):"
  cat "$out/lazy.log" "$out/eager.log" | grep -E '^test .* FAILED$' | sed 's/^/  /' | sort -u || true
fi

paths_or_stop "$LEEP_TEST_SWEEP_LOG"
grep '^LAZY-SWEEP-SITE ' "$LEEP_TEST_SWEEP_LOG" | sed -E 's/.* (scope=[0-9]+ )/\1/' | sort -u > "$out/sites" || true
awk -v unused="$out/unused" -f "$data/unlisted.awk" "$data/allow.txt" "$out/sites" > "$out/unlisted"
echo "sites: $(wc -l < "$out/sites") distinct, $(wc -l < "$out/unlisted") not in allow.txt"
if [ $complete = 0 ]; then
  echo "a pass did not finish (build failure or timeout): not checking for unused lines"
elif [ -s "$out/unused" ]; then
  echo "lines of allow.txt no site used (closed: remove them):"
  sort "$out/unused" | sed 's/^/  /'
  failed=1
fi
if [ -s "$out/unlisted" ]; then
  echo "sites not in allow.txt (a read outside its walk's scope, or a site to add with why):"
  echo "(the site set can move a little from run to run: run again before adding a line)"
  # One logged line per site: the one whose site is exactly it.
  awk 'NR == FNR { want[$0] = 1; next }
       /^LAZY-SWEEP-SITE / {
         i = index($0, " scope="); site = substr($0, i + 1)
         if (site in want) { print "  " substr($0, 17); delete want[site] }
       }' "$out/unlisted" "$LEEP_TEST_SWEEP_LOG"
  failed=1
fi
exit $failed
