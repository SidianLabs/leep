#!/usr/bin/env bash
# Fails if a normal or build dependency enables leep-core's `test-support`
# feature, which runs processes and must reach only test builds (ADR 0131).
set -euo pipefail
cd "$(dirname "$0")/.."
tree=$(cargo tree --locked --workspace --target all -e normal,build,features -i leep-core)
if grep -q 'leep-core feature "test-support"' <<<"$tree"; then
    echo "error: a normal dependency enables leep-core's test-support feature (ADR 0131):" >&2
    grep -B2 -A8 'leep-core feature "test-support"' <<<"$tree" >&2
    exit 1
fi
echo "ok: leep-core's test-support feature reaches only dev-dependencies"
