### `leep-server repack` waits out a server's sweep on object stores too
- **Fixed.** On an object store, `leep-server repack` beside a running
  server exited at once with "another repack is running on this blob
  store (lease packs/repack.lease held by ... until unix time T)" when it
  started while the server's sweep held the lease. It now waits up to 5
  seconds, asking again every 500 ms, as it does for a filesystem store's
  lock; then the error, which says until when the lease is held, ends
  "(waited 5000 ms for it)". The server's own work still skips a held
  lease.
