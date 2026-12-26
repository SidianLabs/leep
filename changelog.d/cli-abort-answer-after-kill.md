### An abort's answer lists each path once
- **Fixed.** `leep merge --abort` (and `cherry-pick`, `revert`) run again
  after one was stopped between its last write and its final save no longer
  names a conflicted path it had already put back as discarded, kept and
  not reached at once, and ends with no conflict recorded. A folder written
  where a conflicted file was is no longer named itself, and an ignored
  file the abort did not reach is listed in `kept_paths` as well.
- **Tests.** The CLI's mock server answers a delete against a change with
  no text merge, as the server does.
