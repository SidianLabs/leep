### A change follows a file moved unchanged
- **Added.** Where one side moved a file without changing it and the
  other changed it, merge, cherry-pick, revert, land, restack, sync and
  stash write the change at the new path and remove the old one, instead
  of leaving a conflict. The line `F OLD -> NEW` and `followed` in
  `--json` name it. Only an exact move is followed, and not when another
  file has the same content, for an empty file, or when another conflict
  names the same new path or is at it (spelled otherwise, where the disk
  ignores case); those are named as before. When every conflict was
  followed, the first line says what happened ("Merged ... without
  conflicts left", "Not landed yet: ..."). An abort undoes it; `stash pop`
  keeps the stash.
