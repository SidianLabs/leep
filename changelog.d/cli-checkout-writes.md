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
- **Fixed.** A tracked file edited while `switch`, `checkout`, `sync`,
  `merge` or another command that moves the working copy was downloading
  was overwritten without warning: the clean check ran before the
  downloads. Every file about to be written or removed is now checked
  again after the downloads (against the status `sync`, `land` and `apply`
  took before asking the server) and just before its write. A change found
  before the first write stops the command with nothing written; one found
  later keeps the edit and stops (a checkout says how to finish; merge,
  rebase, pick, stash apply, sync with edits, land and apply put back what
  they wrote). A file such a command wrote and that was changed again
  afterwards is left as it is, and what it held before is saved under
  `.leep/saved/`; the error names every file not put back and where its
  earlier content is. A checkout that stops part way names every file holding
  edits that `checkout --force` would overwrite. Where the file system
  ignores case, a command's own write to `A.txt` is not taken for an edit
  of `a.txt`. `land`'s local rebase of a conflicting stack is now one such
  checked write, put back if it stops. `sync` carrying edits, `merge`,
  `cherry-pick`, `revert`, `stash apply`, `apply` and that rebase download
  what they write in batches before writing, as a checkout does, instead
  of one request per file. `leep apply` copies a file holding uncommitted
  edits to `.leep/saved/` before writing over it. The checks cost about 0.1 s per
  100,000 files written (release build, 8-vCPU 2.6 GHz Xeon VM, ext4).
- **Fixed.** An `init` or `clone` killed after making `.leep` but before
  writing any file gave no hint how to finish: `init` again said only
  "already a leep working copy", and `status` said "no base yet" and
  "working copy clean". Both now say that `leep sync` checks out the head
  of the target ref (or, for a checkout cut off part way, which `leep
  checkout ID` finishes it).
