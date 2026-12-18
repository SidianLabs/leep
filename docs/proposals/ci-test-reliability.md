# Proposal: CI runs the whole suite with nothing skipped

Status: changes 1 and 2 are applied in `.github/workflows/rust.yml`. The
`test` and `crash` jobs both set the variable, and `test` fails on a
`SKIPPED:` line in the log of the workspace tests; the e2e steps are not
piped to a log, so a skip there is not caught. Change 3 is optional and not
planned.

## Why

`review/test-reliability` makes `cargo test --workspace` pass on a clean
checkout under load and makes skips visible: a test binary whose Postgres
tests did not run prints `SKIPPED: postgres (set LEEP_TEST_POSTGRES_URL) in
<binary>`. CI sets `LEEP_TEST_POSTGRES_URL`, so today it runs them, but
nothing would notice if the variable were dropped or misspelt: every
Postgres test would report `ok` without running.

## Changes

1. In the `test` job, add to `env`:

   ```yaml
   LEEP_TEST_REQUIRE_POSTGRES: "1"
   ```

   With it, a Postgres test that finds no `LEEP_TEST_POSTGRES_URL` fails
   instead of passing unrun.

2. After `cargo test --workspace`, fail the job if any test binary printed a
   skip line:

   ```yaml
   - run: cargo test --workspace 2>&1 | tee test.log
   - name: Nothing skipped
     run: "! grep '^SKIPPED:' test.log"
   ```

   (`set -o pipefail` is the default `bash` shell option on GitHub runners,
   so the tee keeps `cargo test`'s exit status.)

3. Optional: replace the `cargo test --workspace` step with
   `scripts/test-all.sh` once the runner image's Postgres is used instead of
   the service container; today the service container is simpler and should
   stay.

No change is needed for the end-to-end tests: `leep-e2e` now builds the
binaries it runs, so `cargo test --workspace` and `cargo test -p leep-e2e`
both run them.

## Cost

None in run time: the Postgres tests already run in CI. The grep adds
seconds.

## Timing flakes

Skips were one way a green run could mislead; tests that depend on timing
are the other. Four failed in CI on one night (December 2026), each on a
runner slower or faster than the machine the test was written on:

- `leep-meta` `postgres_write_guard_set_twice_at_once`: the write guard's
  advisory lock was one key for the whole database, so a guard change in one
  test's schema waited behind another's and timed out. A real fault, fixed
  by locking per schema.
- `leep-e2e` `events` `a_cursor_from_one_server_resumes_on_another`: a
  server that had caught up answered every event in one page, so the reader
  finished after one turn, and the old assertion needed pages from both
  servers. The test now always resumes a middle cursor on the other
  server.
- `leep-server` `land_packs`
  `the_background_repack_merges_land_packs_while_lands_continue` (Windows):
  it gave the background repack 200 ticks to merge while lands went on,
  and a slow runner had not landed enough by then. It now waits in lands,
  with a wall-clock backstop.
- `leep-e2e` `storage_size` `storage_stays_within_its_budgets`: the
  wide-land byte budget assumed every delta run would be consolidated, but
  how lands split into runs depends on the runner, and a run whose gain is
  under the rewrite threshold rightly stays whole. The budget now allows
  one such run, and the test checks that a consolidation ran.

The pattern: a wait measured in ticks or sleeps, or a figure that assumes
an ordering, where the test meant "once this much work is done". Such waits
should end on progress, with one generous wall-clock backstop that names
the progress it last saw (`leep_testkit::wait_for` and `Backstop`), and a
test that cannot be made independent of an ordering should force the
ordering it needs.
