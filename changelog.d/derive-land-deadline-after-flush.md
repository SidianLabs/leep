### A land that stalls for longer than the gc fence no longer moves the ref
- **Fixed.** With `gc --unreachable` running, a land whose blob writes or ref
  move stalled for longer than `--fence` could move a ref onto changesets the
  sweep had deleted meanwhile. The land now leaves the ref alone and answers a
  retryable 409.
- **Fixed.** When a ref move fails or takes over 60 s, the server cannot tell
  whether it applied. Every land of that batch now answers "landed" or 500,
  never 409 or a list of conflicts, which would say that nothing moved. The
  same holds for `rebase-onto`. Sending a land again is safe: with a land id
  the ref's record answers it, and without one the server looks for the
  changeset, or its rebased copy, in the ref's recent history.
- **Changed.** `gc --unreachable` counts a land batch as 60 s longer when it
  checks `--fence`. That matters only with a `--request-timeout` far below
  the default; such a setup may have to raise `--fence`.
