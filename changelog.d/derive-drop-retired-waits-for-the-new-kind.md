### upgrade-index keeps a retired index until its replacement is complete
- **Fixed.** `leep-server upgrade-index --drop-retired` dropped the retired
  path-history kinds even when `history-tree-v4` still lacked rows after
  the fill, and it judged that kind complete by comparing totals, which
  rows of changesets no ref reaches can make up. It now looks up every
  changeset reachable when the run started, reading keys only and with no
  lease, and drops a retired path-history kind only when none is missing.
  It takes the index lease only to fill a gap; when a server holds it, the
  run fills nothing beside it, keeps the retired kind, names the holder,
  and exits 1. `--drop-first`, which drops before deriving, now checks
  `history-tree-v4` afterwards the same way and fills it or exits 1. Lands
  made during the run are not waited for. The other retired kinds are
  dropped as before.
