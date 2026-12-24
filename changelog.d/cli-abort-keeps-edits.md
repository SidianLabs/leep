### Aborting a merge, cherry-pick or revert keeps your other edits
- **Fixed.** `leep merge --abort`, `cherry-pick --abort` and `revert --abort`
  throw away only the paths the operation wrote, with edits made to them
  since, and the files it created, and name what they discarded and what
  they kept. Before, they discarded every uncommitted change in the working
  copy, and counted them all.
- **Fixed.** An abort after a write that was cut off keeps the files the
  operation had not reached; a cut-off abort is refused by other commands
  until `--abort` runs again; and a file edited while the abort runs is not
  written over.
- **Fixed.** At a stop of `leep merge`, `cherry-pick` or `revert`, a file
  the other side adds that an ignore rule matches is listed by `leep
  status` and kept by the commit that ends the stop; before, the commit
  left it out.
- **Fixed.** The run that finishes a cut-off abort also names the paths the
  earlier run threw away, recorded as each is put back; one you edited
  since keeps the new edit and is named as both (`replaced_paths`). A stop
  an older leep recorded stays `sure: false` on the rerun. `leep restore`
  and `leep resolve` refuse while a write is cut off.
- **Fixed.** A merge, cherry-pick or revert that stops part way and cannot
  put back every file it wrote stays recorded, so its `--abort` puts them
  back later and keeps every other change; before, only `leep checkout
  --force` was offered, which drops every other edit.
