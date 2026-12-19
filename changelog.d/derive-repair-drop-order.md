### `repair drop` removes a completeness marker before the rows it vouches for
- **Changed.** A kind can name marker kinds that vouch for its rows
  (`DropPolicy::Allowed`'s `first`). `leep-server repair drop` deletes them
  to the last row, in a walk of their own, before any row they vouch for, so
  a drop stopped part way never leaves a marker over rows that are gone. The
  review index's marker, `review-by-changeset-complete-v1`, is the first:
  it went first before too, by a step only that kind had.
- **Docs.** OPERATIONS.md, "Checking many refs on one small box": run the
  crash test from a cleared target dir, as its harness builds the workspace's
  test binaries again on top of the other checks' builds.
