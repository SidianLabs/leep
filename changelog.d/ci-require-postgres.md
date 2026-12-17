### CI fails when its Postgres tests do not run
- **Tests.** The `test` and `crash` jobs set `LEEP_TEST_REQUIRE_POSTGRES`, so a
  missing or misspelt `LEEP_TEST_POSTGRES_URL` fails them instead of passing
  every Postgres test unrun. `test` also fails when a test binary prints a
  `SKIPPED:` line. The Postgres test of `leep-soak` follows both rules.
