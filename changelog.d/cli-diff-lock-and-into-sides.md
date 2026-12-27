### A working copy diff lets go of the lock while it downloads
- **Fixed.** `leep diff` of the working copy held the working copy's lock
  while it downloaded the base versions, so a server outage blocked every
  other command for as long as the diff waited. It now reads the working
  copy, lets go of the lock, and downloads the base versions together,
  with one wait through an outage.
- **Fixed.** `resolve --into` asked whether the server held both versions
  of a clashing TARGET with no time limit of its own. It now asks once, for
  at most 3 s; when the server cannot be asked it leaves the record of the
  two sides out, says why in a `note:` line (`note` and
  `"sides_recorded": false` in `--json`), and `--ours`/`--theirs` on that
  file name the possible reasons.
