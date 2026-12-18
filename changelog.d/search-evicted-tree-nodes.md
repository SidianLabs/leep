### Reads of a changeset no longer fail when the caches are small
- **Fixed.** A search, file listing or diff of a changeset that has not landed
  could answer `404 not found: tree ...` when other work pushed its
  directories out of the caches while it ran. The read now rebuilds the tree
  and goes on. The same applies to the other walks of such a tree: a land
  replayed on a moved `main`, `/v1/merge` and `/v1/rebase` and the merge
  found for a changeset, the review check of a merge, the GitHub mirror's
  commit, `verify` (which could report such a node as `missing_tree`) and the
  content retention pass, which looks in the tree of the one head that
  reached the node rather than in every head's.
