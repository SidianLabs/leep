### A working copy diff lets go of the lock while it downloads
- **Fixed.** `leep diff` of the working copy held the working copy's lock
  while it downloaded the base versions, so a server outage blocked every
  other command for as long as the diff waited. It now reads the working
  copy, lets go of the lock, and downloads the base versions together,
  with one wait through an outage. The rename search, which runs first,
  may still read base versions under the lock, one try each.
- **Fixed.** `resolve --into` asked whether the server held both versions
  of a clashing TARGET with no time limit of its own. It now records the
  two sides only when both are in the local cache or on the server, asking
  the server once, for at most 3 s, about those not cached. When the server
  cannot be asked it leaves the record out, says why in a `note:` line
  (`note` in `--json`), and `--ours`/`--theirs` on that file name the
  possible reasons. `--json` says `sides_recorded` on a clash.
