### A moved file's change can be resolved into where it went
- **Added.** `leep resolve --into TARGET PATH`, for a file one side
  moved or deleted and the other changed: merges the file both sides
  started from, TARGET as it is on disk and the changed version into
  TARGET, removes PATH and marks it resolved, keeping a copy of both
  first. A clash leaves markers in TARGET, a conflict of its own, and
  exits 5. The executable bit or link kind merges three ways too. A file
  that is not text, a merge too large to make, an ignored untracked
  TARGET, TARGET being PATH (also spelled otherwise where the disk ignores
  case), two different kind changes and a conflict an older leep recorded
  are refused, with the hand way named. The conflict line of a rename
  that was not followed names the command where it can work, and a plain
  resolve's refusal names `--into`. `.leep/state.json` keeps the
  conflict's base for it (`sides.deleted.base`).
