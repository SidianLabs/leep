### Tests that do not depend on the clock; one permit wait per parents read
- **Fixed.** `MetaStore::get_parents` on SQLite could wait for a CPU step
  permit once per 500-id query of a call, holding its connection each
  time, where it should wait once a call; on Postgres the read of rows
  naming a dictionary not yet loaded could wait a second time. A call now
  waits at most once.
- **Tests.** The `leep who` test compares two runs' text with the ages
  masked, so it no longer fails when an hour turns between them. The test
  that a timed-out search releases its permit accepts a timeout of the
  last search on a slow runner and still fails on a refusal. The test that
  a damaged row frees the store's only connection gives each row parents
  of its own and compares the read with `get_changesets`. The end-to-end
  test of `leep who` and review waits, with a limit, for a session landed
  on `main` to leave the list, which the server does just after the land's
  answer.
