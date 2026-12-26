### Merges in a sparse working copy keep the changes outside it
- **Fixed.** `leep merge`, `cherry-pick`, `revert` and a land's conflict
  resolution in a sparse working copy, when they stop on a conflict,
  commit the other side's clean changes outside the prefixes, so the
  commit has the tree a full working copy commits. Before, they refused
  to start. The changes are not written to disk; `leep status` lists
  them, and the commit asks the server for them again. A conflict outside
  the prefixes is still refused.
- **Fixed.** `leep stash pop` and `apply` in a sparse working copy refuse a
  stash that changes paths outside the prefixes, naming them. Before, those
  changes were dropped with the stash.
