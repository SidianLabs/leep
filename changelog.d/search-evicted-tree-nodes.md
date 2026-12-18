### Reads of a changeset no longer fail when the caches are small
- **Fixed.** A search, file listing or diff of a changeset that has not landed
  could answer `404 not found: tree ...` when other work pushed its
  directories out of the caches while it ran. The read now rebuilds the tree
  and goes on. The same applies to the other walks of such a tree: a land
  replayed on a moved `main`, `/v1/merge` and `/v1/rebase`, the GitHub
  mirror's commit, `verify` and the content retention pass.
