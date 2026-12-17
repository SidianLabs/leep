### A land that stalls for longer than the gc fence no longer moves the ref
- **Fixed.** With `gc --unreachable` running, a land whose blob writes or ref
  move stalled for longer than `--fence` could move a ref onto changesets the
  sweep had deleted meanwhile. The land now answers a retryable 409 and leaves
  the ref alone.
- **Changed.** `gc --unreachable` counts a land batch as 60 s longer when it
  checks `--fence`. That matters only with a `--request-timeout` far below
  the default; such a setup may have to raise `--fence`.
