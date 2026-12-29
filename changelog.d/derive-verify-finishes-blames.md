### Verify finishes a blame before it compares it
- **Fixed.** `leep-server verify --full` with blame recomputation noted a
  sound blame row as differing from a recomputation, and suggested dropping
  the cache, for a file with more than 1,024 merges and renames to follow
  (such as `Makefile` in git's own history): its recomputation stopped at
  the walk limit of one request, while the cached blame was finished by a
  second. It now goes on in rounds as a second request does, within the
  blame budget. A row the budget stops first counts as `unverifiable`, with
  a note that it was not checked.
