### `leep-server repack` waits out a server's sweep
- **Fixed.** On a filesystem store, `leep-server repack` beside a running
  server could exit with "another repack is running on this blob store"
  when it started during the server's sweep, which takes the repack lock
  for a moment at each tick of its background repack. It now waits up to
  5 seconds for the lock, asking again every 50 ms; held longer, it exits
  with that error, which now ends "(waited 5000 ms for it)". When the
  lock is taken at its start, it says in one line that it skipped its
  clean-up of what earlier runs left. The server's own sweeps and merges
  still skip a held lock.
