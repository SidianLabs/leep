### An unreachable database answers 503, not 500
- **Changed.** A request that fails because the server cannot reach its
  Postgres database, or gets no connection to it (a pool timeout, a refused
  or reset connection, a database starting up, shutting down or out of
  connections), is answered 503 `unavailable` with `Retry-After: 2`
  instead of 500 `internal`. Its message says the database is not
  reachable, that this is usually short, and to try again, and names no
  host or user; the server logs the driver's words as a WARN. It carries
  no `Leep-Refused`, since a write may have taken effect before the
  database stopped answering, and a land still answers `Landed` when its
  commit applied. Other database errors stay 500, and SQLite is unchanged.
- **Changed.** `leep` no longer tells you to report such a 503 as a server
  failure: its hint says that this usually passes in a few seconds, and
  to see first whether a change the command was making was made.
