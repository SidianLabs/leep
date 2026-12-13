### The whole test suite runs, and passes, every time
- **Tests.** `cargo test --workspace` no longer fails now and then on a
  loaded machine. The land batching tests held their lands back with a gate
  instead of hoping the scheduler would run them at once; the MCP review
  inbox test no longer stacked a commit on a changeset whose review it had
  just asked for, which supersedes the request whenever the two fall in
  different seconds; `scripts/changelog-assemble.sh --check` no longer
  reports a good fragment as having no entry when `grep -q` killed the
  `tail` feeding it (SIGPIPE under `pipefail`).
- **Tests.** `cargo test -p leep-e2e` runs on its own: the end-to-end tests
  build the binaries they drive (`cargo test --workspace --no-run`, a no-op
  inside a workspace run) instead of failing with "binary not found" or
  running stale ones. `LEEP_E2E_BIN_DIR` points them at binaries built
  elsewhere.
- **Tests.** Skipped Postgres tests are no longer silent: each test binary
  that skips them prints `SKIPPED: postgres (set LEEP_TEST_POSTGRES_URL)`,
  and `LEEP_TEST_REQUIRE_POSTGRES=1` makes them fail instead.
  `scripts/test-postgres.sh` runs a command against a throwaway Postgres,
  and `scripts/test-all.sh` runs the whole suite with it; CONTRIBUTING.md
  says how.
- **Tests.** The schema migration tests pass on Postgres. They counted the
  index Postgres builds for a `UNIQUE` column as an object a migration
  creates; they now leave out indexes that back a constraint, as they already
  did SQLite's autoindexes.
