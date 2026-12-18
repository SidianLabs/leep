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
