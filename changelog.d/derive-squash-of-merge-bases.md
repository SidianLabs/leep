### Merges know what a squash holds
- **Changed.** Once `leep-server index-squash-holds` has run, a merge
  counts what squashes hold (ADR 0129): a changeset
  named in the `squash-of-v1` row of a squash that only one side holds, and
  that only the other side holds, counts as common. A branch stacked on a
  review ref's tip, or an earlier tip, now merges the trunk that took the
  squash against that tip, instead of the squash's parent, so its own edits
  no longer conflict with themselves. The landed copy of a rebased squash is
  never the base. Server merges, review rules on merges and the path-scope
  check use the same bases. `GET /v1/merge-base` and `land` are unchanged:
  a land compares the base it expects with the single merge base, which
  reads no squash row. A merge reads the rows of the changesets one side
  alone holds; it walks the trunk only when the branch, too, holds more
  than 10,000 of its own, as before.
- **Added.** `squash-held-v1` rows name, for each changeset a squash holds,
  the squashes that hold it, so a merge can find them from one side. They are
  written before the squash is stored, for a claim and for a land's copy.
  `leep-server index-squash-holds` builds them for squashes stored before
  this and sets the marker that turns the merge change on; until it runs,
  merges are as before. `verify --full` reports `missing_squash_held` once
  the marker is set. Run it only once every server of the store is on this
  version.
