### Review refs landed as a copy stop being named
- **Fixed.** `leep who PATH` and the land notices no longer name a review
  ref that `main` holds whole as the server's rebased copies (a land that
  rebased it), also after `main` changes its files again.
- **Changed.** A ref whose tip is copied on `main` but not all of it (a
  conflict resolved and landed, or only the top of a stack picked) is
  named by `leep who` with `main has a reworked copy, SHORT` under it
  (`reworked` in `GET /v1/review-refs`). It is left out of the land
  notices only when every changeset of it is on `main`. ADR 0154.
