### An events read or append that waits out the events lock answers 503, not 500
- **Fixed.** On Postgres, a `GET /v1/events` whose read of the events'
  bounds waited more than 2 s for the events lock, held by an append that
  did not finish, failed as a storage error (500, "canceling statement due
  to lock timeout"). It is now refused: 503 with `Leep-Refused:
  events-lock` and `Retry-After`, nothing read, safe to send again. An
  append refused the same way is still counted in
  `leep_events_dropped_total{reason="error"}`.
- **Added.** `leep_notes_refused_total` counts note writes refused after
  waiting on the note lock or a held note row, as `reason="lock"`; they
  were not counted before.
- **Tests.** Each Postgres test schema (`leep_meta::pg_test::TestSchema`)
  now lives in a database of its own. Advisory locks are per database, so
  tests sharing one waited on each other's events and note locks, and a
  full parallel run now and then failed a migration test on the lock
  timeout.
