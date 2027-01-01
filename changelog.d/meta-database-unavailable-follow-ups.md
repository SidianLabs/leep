### An unreachable database: clearer text, and verify stops on it
- **Changed.** The 503 for an unreachable database no longer tells a read
  that a write may have taken effect: its text now says that if the
  request was changing something, the change may have been made, so look
  before repeating it.
- **Fixed.** `leep-server verify` on Postgres now ends with the error when
  the database goes away during the run, instead of counting the rows it
  could not read as damaged.
- **Tests.** The random fault sweeps (lands, changeset rescue, coordinated
  lands and land admission) and the unknown-move tests now also inject the
  database-unavailable error, beside the storage errors.
