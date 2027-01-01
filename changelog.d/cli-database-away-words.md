### A land says what the server answered, and reads wait out a database outage
- **Fixed.** `leep land` after leep-server's own 5xx, or a 408, says that
  the server reported an error (or that the request was stopped at a time
  limit) and that the land may or may not have been carried out, not that
  its answer was lost. Running the same land again still settles it.
- **Changed.** A read that leep-server answers 503 `unavailable` with
  `Retry-After` and without `Leep-Refused` (it cannot reach its database)
  waits about the stated time, at most 10 s, and is sent once more.
  Writes, and clients that must not wait, are unchanged.
- **Fixed.** `leep land` says that it landed before it moves the working
  copy, and the reads that only add to its report share 10 s: a server that
  stops answering after a land no longer holds the command for minutes.
  What they could not read is said.
