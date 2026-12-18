### An events read that waits out the events lock answers 503, not 500
- **Fixed.** On Postgres, a `GET /v1/events` whose read of the events'
  bounds waited more than 2 s for the events lock, held by an append that
  did not finish, failed as a storage error (500, "canceling statement due
  to lock timeout"). It is now refused: 503 with `Leep-Refused:
  events-lock` and `Retry-After`, nothing read, safe to send again; a
  stream already open ends, and its reader resumes from `Last-Event-ID`.
  An append (which answers no request) refused the same way is still
  counted in `leep_events_dropped_total{reason="error"}`.
- **Added.** `leep_notes_refused_total` counts note writes, reports and
  endorsements refused after waiting on the note lock or a held note row,
  as `reason="lock"`; writes and reports were not counted before, and
  endorsements counted as `endorse_other`.
- **Tests.** Each Postgres test schema (`leep_meta::pg_test::TestSchema`)
  now lives in a database of its own. Advisory locks are per database, so
  tests sharing one waited on each other's events and note locks, and a
  full parallel run now and then failed a migration test on the lock
  timeout. Test databases are named with the pid, a random tag and the
  minute they were made, so runs on two hosts sharing a server never take
  one another's; the first guard of a run drops those older than two days
  that nobody is connected to, which killed runs leave behind. It drops
  only plain names with a test prefix (`leep_test_`, `leep_e2e_`,
  `leep_measure_`) whose minute is plausible.
