### Moves list only what changed
- **Changed.** A switch, checkout, sync, reset, or the checkout after a land
  builds the target's file list (and a merge, cherry-pick, revert or land
  that stops on a conflict, the base's) from the working copy's record and one diff
  from its base, and uses it only if its root tree is the target's (ADR
  0137); otherwise, and in a sparse checkout, it lists every file as
  before. In a 100,000-file tree this replaces 10 to 22 pages (15 to 33 MB)
  of listing with two small requests. `LEEP_LIST_BY_DIFF=0` turns it off.
