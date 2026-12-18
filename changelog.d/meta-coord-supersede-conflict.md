### A note write that waits out a held note answers 503, not 500
- **Fixed.** On Postgres, a note supersession or report that waited more
  than 2 s for the note's row, held by another write (another principal's
  report of it, an endorsement, a retraction, the expiry sweep), failed as
  a storage error (500, "canceling
  statement due to lock timeout"). It is now refused like a wait on the
  note lock: 503 with `Leep-Refused: note-lock` and `Retry-After`, nothing
  written.
- **Tests.** The coordination contract lets a loser of 16 concurrent
  supersessions be told to retry (503) as well as that the note is no
  longer open (409): on a loaded database, such as a full parallel test
  run whose schemas share the database's advisory locks, some wait out the
  note lock.
