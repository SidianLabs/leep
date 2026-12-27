### Review refs landed as a copy stop being named
- **Fixed.** `leep who PATH` and the land notices no longer name a review
  ref whose tip `main` holds as the server's rebased copy, also after
  `main` changes its files again.
- **Changed.** A ref whose tip a changeset on `main` only claims to rework
  (a conflict resolved and landed) is left out of the land notices, and
  `leep who` names it with `main has a reworked copy, SHORT` under it
  (`reworked` in `GET /v1/review-refs`). ADR 0154.
