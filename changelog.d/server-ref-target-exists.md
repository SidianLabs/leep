### A ref can only point at a changeset the server holds
- **Fixed.** `POST /v1/refs/{name}` (raw moves, `leep undo`, `leep branch`,
  the git mirror's imports and restores) moved a ref to a changeset the
  server did not hold, leaving the ref pointing at nothing. It now answers
  404 `not_found` naming the changeset, and the ref and its log stay as
  they were. The check runs after the changeset sweep's rescue, so a move
  that races a collect of the same changeset either keeps it or is refused.
- **Changed.** `leep-git mirror run` says when the server refuses a move to
  a changeset from its map, and that a mirror run against a server restored
  from a backup needs a new, empty work dir.
