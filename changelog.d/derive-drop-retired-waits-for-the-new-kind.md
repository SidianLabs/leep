### upgrade-index keeps a retired index until its replacement is complete
- **Fixed.** `leep-server upgrade-index --drop-retired` dropped the retired
  path-history kinds even when `history-tree-v4` still lacked rows after
  the fill, and it judged that kind complete by comparing totals, which
  rows of changesets no ref reaches can make up. It now looks up every
  changeset reachable when the run started, fills the gaps it finds, and
  drops a retired path-history kind only when none is left; otherwise it
  keeps it, says which kind lacks how many rows, and exits 1. Lands made
  during the run are not waited for. The other retired kinds are dropped
  as before.
