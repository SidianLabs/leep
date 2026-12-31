#!/usr/bin/env bash
# Run one package's integration test files a few at a time, deleting each
# batch's test executables before the next, for a box with little disk
# (docs/OPERATIONS.md, "Checking many refs on one small box"). `cargo test`
# links every test executable it selects before it runs one; a batch holds
# only its own.
#
# Usage: scripts/test-batches.sh [--units] [--size N] PACKAGE [TEST ...]
#
#   PACKAGE   a workspace package, e.g. leep-server
#   TEST      test files to run (their target names); all of the package's
#             when none are named. A name the package does not have fails.
#   --units   first run the package's unit tests (lib and bins) and doc
#             tests, as `cargo test -p PACKAGE` would, and delete their
#             executables the same way
#   --size N  test files per batch (default 6)
#
# Runs from the repository root whatever the caller's directory, with the
# caller's cargo settings (CARGO_TARGET_DIR, profiles). Nothing else may
# build or run in the same target dir meanwhile: the batch deletes what it
# built. For leep-e2e it builds the workspace once and sets LEEP_E2E_BIN_DIR,
# unless that is set already, so the harness does not build every test
# executable itself. A batch that does not build is counted as failed and
# the next one runs; the exit status is 1 if any batch failed or did not
# build, 2 for a usage error.
set -euo pipefail
# Bash 3.2 (macOS) has no mapfile and calls an empty "${a[@]}" unbound
# under set -u: lines are read in loops, and arrays expanded with
# ${a[@]+"${a[@]}"}.

usage() {
    sed -n '/^# Usage:/,/^# *--size/p' "$0" | sed 's/^# \{0,1\}//' >&2
    exit 2
}

units=false
size=6
while [ $# -gt 0 ]; do
    case "$1" in
        --units) units=true; shift ;;
        --size)
            [ $# -ge 2 ] || usage
            size=$2; shift 2 ;;
        --help|-h) usage ;;
        --) shift; break ;;
        -*) echo "test-batches: unknown option $1" >&2; usage ;;
        *) break ;;
    esac
done
[ $# -ge 1 ] || usage
case "$size" in ''|*[!0-9]*|0) echo "test-batches: --size needs a positive number" >&2; exit 2 ;; esac
pkg=$1; shift
named=()
[ $# -eq 0 ] || named=("$@")

command -v jq >/dev/null || { echo "test-batches: needs jq" >&2; exit 2; }
cd "$(dirname "${BASH_SOURCE[0]}")/.."

meta=$(cargo metadata --format-version 1 --no-deps)
target=$(jq -r '.target_directory' <<<"$meta")
deps="$target/debug/deps"
pkg_json=$(jq -c --arg p "$pkg" '.packages[] | select(.name == $p)' <<<"$meta")
if [ -z "$pkg_json" ]; then
    echo "test-batches: no package $pkg in this workspace" >&2
    exit 2
fi
all=()
while IFS= read -r t; do
    all+=("$t")
done < <(jq -r '.targets[] | select(.kind | index("test")) | .name' <<<"$pkg_json" | sort)

tests=()
if [ ${#named[@]} -eq 0 ]; then
    tests=(${all[@]+"${all[@]}"})
else
    for t in "${named[@]}"; do
        found=false
        for a in ${all[@]+"${all[@]}"}; do [ "$a" = "$t" ] && found=true; done
        if ! $found; then
            echo "test-batches: $pkg has no test file $t" >&2
            exit 2
        fi
        tests+=("$t")
    done
fi
if [ ${#tests[@]} -eq 0 ] && ! $units; then
    echo "test-batches: $pkg has no test files" >&2
    exit 2
fi

if [ "$pkg" = leep-e2e ] && [ -z "${LEEP_E2E_BIN_DIR:-}" ]; then
    echo "== cargo build --workspace (the binaries the e2e tests run)"
    cargo build --workspace
    export LEEP_E2E_BIN_DIR="$target/debug"
fi

failed=0
json=$(mktemp)
trap 'rm -f "$json"' EXIT

# Build the test executables `cargo test -p PACKAGE ARGS` selects, run
# them, and delete those under the target dir's deps.
batch() {
    echo "== cargo test -p $pkg $*"
    # Diagnostics are shown once, on stderr; the messages go to $json.
    local built=true
    if ! cargo test -p "$pkg" "$@" --no-run --message-format=json-render-diagnostics >"$json"; then
        built=false
        failed=1
        echo "test-batches: cargo test -p $pkg $* did not build" >&2
    fi
    local exes=() e
    while IFS= read -r e; do
        exes+=("$e")
    done < <(jq -r 'select(.reason == "compiler-artifact" and .profile.test == true
        and .executable != null) | .executable' "$json")
    if $built && ! cargo test -p "$pkg" "$@" --no-fail-fast; then
        failed=1
    fi
    for e in ${exes[@]+"${exes[@]}"}; do
        if [ "$(dirname "$e")" = "$deps" ]; then
            rm -f -- "$e"
        fi
    done
}

if $units; then
    kinds=$(jq -r '[.targets[].kind[]] | unique | join(" ")' <<<"$pkg_json")
    unit_args=()
    case " $kinds " in *" lib "*) unit_args+=(--lib) ;; esac
    case " $kinds " in *" bin "*) unit_args+=(--bins) ;; esac
    if [ ${#unit_args[@]} -gt 0 ]; then
        batch "${unit_args[@]}"
    fi
    # Doc tests leave no executable in the target dir.
    case " $kinds " in
        *" lib "*)
            echo "== cargo test -p $pkg --doc"
            cargo test -p "$pkg" --doc || failed=1 ;;
    esac
fi

i=0
while [ $i -lt ${#tests[@]} ]; do
    args=()
    for t in "${tests[@]:i:size}"; do args+=(--test "$t"); done
    batch "${args[@]}"
    i=$((i + size))
done

if [ $failed -ne 0 ]; then
    echo "test-batches: $pkg: a batch failed or did not build" >&2
fi
exit $failed
