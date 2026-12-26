### leep status lists untracked files outside a sparse copy's prefixes
- **Added.** In a sparse working copy, `leep status` lists the untracked
  files outside the prefixes, which `leep commit` leaves out, in their own
  section with the way to take them in (`leep checkout @ --add-prefix
  PATH`), a folder outside as one line, and `--json` adds
  `untracked_outside`. `leep commit` says how many it leaves out in one
  line on stderr. Root ignore files outside the prefixes are read at the
  base and kept in `.leep`, so an ignored `target/` beside them stays out;
  the walk stops after 50000 entries and says so. Full working copies are
  unchanged.
