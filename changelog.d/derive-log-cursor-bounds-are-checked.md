### A log cursor's bounds are checked like its queued changesets
- **Fixed.** A log cursor whose filter-walk bound names an unknown changeset
  now answers `400 bad cursor: it names an unknown changeset`, as one naming
  an unknown queued changeset already did, instead of a later 404 or a page
  that ignored the bound.
- **Tests.** An empty file and one with content, added at the same path on
  the two sides, merge to the content without a conflict, both ways round,
  as git does.
