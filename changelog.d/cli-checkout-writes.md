### Checkouts write safely
- **Fixed.** A command killed while writing files into the working copy
  (`init`, `checkout`, `switch`, `sync`, `merge`, `restore` and the rest)
  could leave `.NAME.leep-tmp-PID` beside a file, which `status` listed
  and a commit recorded. Temp files are now written in `.leep/tmp`, which
  the scan never reads, and the next command that writes files clears it.
  Across file systems (a mount inside the working copy) the temp file goes
  beside its target only after a record naming it, so only files leep
  made are ever removed. A file already at a temp file's name is never
  written through or removed (before, it was deleted). `status`, `commit`
  and `amend` warn about a leftover of the old shape, without hiding or
  deleting it.
