### A Postgres test that fails on a lock wait names who held the lock
- **Tests.** When a test against `LEEP_TEST_POSTGRES_URL` panics on a lock
  wait (a lock timeout, a deadlock, or a `note-lock` or `events-lock`
  refusal), `leep_meta::pg_test` prints the locks other backends hold at
  that moment, with each holder's database and `application_name`, which
  for a test schema is its name. A rare contention between tests is then
  named at its first failure.
