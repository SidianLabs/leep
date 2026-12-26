### A change follows a file moved unchanged
- **Added.** Where one side moved a file without changing it and the
  other changed it, merge, cherry-pick, revert, land, restack, sync and
  stash write the change at the new path and remove the old one, instead
  of leaving a conflict. The line `F OLD -> NEW` and `followed` in
  `--json` name it. Only an exact move is followed, and not when another
  file has the same content, for an empty file, or when two conflicts
  name the same new path; those are named as before. An abort undoes it;
  `stash pop` keeps the stash.
