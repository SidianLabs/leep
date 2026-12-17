### A land that stalls for longer than the gc fence no longer moves the ref
- **Fixed.** With `gc --unreachable` running, a land whose blob writes or ref
  move stalled for longer than `--fence` could move a ref onto changesets the
  sweep had deleted meanwhile. The land now leaves the ref alone. If the blob
  writes stalled it answers a retryable 409; a ref move is given up on after
  60 s and answers 500, as below.
- **Fixed.** When a ref move fails or takes over 60 s, the server cannot tell
  whether it applied. Every land of that batch now answers "landed" or 500,
  never 409 or a list of conflicts, which would say that nothing moved. The
  same holds for `rebase-onto`. Sending a land again with its land id is
  safe: the ref's record answers it, however far the ref has moved since.
  `leep land` always sends one. Without a land id the server looks for the
  changeset in the ref's history, and for its rebased copy in the ref's last
  1,024 changesets; a copy further back is not found, and the land then lands
  a second time.
- **Changed.** `gc --unreachable` counts a land batch as 60 s longer when it
  checks `--fence`. That matters only with a `--request-timeout` far below
  the default; such a setup may have to raise `--fence`.
