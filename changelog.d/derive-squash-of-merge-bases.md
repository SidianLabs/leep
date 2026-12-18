### Merges know what a squash holds
- **Changed.** A merge counts what squashes hold (ADR 0129): a changeset
  named in the `squash-of-v1` row of a squash that only one side holds, and
  that only the other side holds, counts as common. A branch stacked on a
  review ref's tip, or an earlier tip, now merges the trunk that took the
  squash against that tip, instead of the squash's parent, so its own edits
  no longer conflict with themselves. The landed copy of a rebased squash is
  never the base. Server merges, review rules on merges and the path-scope
  check use the same bases. `GET /v1/merge-base` is unchanged.
- **Changed.** A merge is refused with a 400 when more than 100,000
  changesets are held by one side only (both sides counted together). The
  error says to merge an older changeset of the other side first.
