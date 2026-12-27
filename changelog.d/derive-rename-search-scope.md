### Conflict rename search reads the merge base under its changeset
- **Fixed.** The search that names where a deleted file went in a merge,
  rebase or land conflict reads the merge base's tree under the base's
  changeset. When that tree was not stored and the caches had dropped its
  directories, the search failed and the conflict said the rename was not
  searched.
