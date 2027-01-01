### Commands say how to go on after a cut-off run or a failed write
- **Changed.** The damaged-copy message names a cut-off `leep init
  --keep-files` and says that running it again finishes it, before the
  manual steps.
- **Changed.** `leep restack` run again after it finished says it is done
  and where the copies are (exit 6), instead of asking for `--after`, when
  the copy is on the ref it made, `--as` names it, its copies still sit on
  the target's head, and the source ref has had no commit since.
- **Changed.** `leep switch -c NAME` and `leep branch NAME` for an existing
  NAME say where it is, that `leep switch NAME` goes there, and whether it
  is where this run would have made it.
- **Changed.** A failed write names its file for every error, not only a
  full disk; a file past a size limit says which limits. For the commands
  whose writes are checked (commit, amend, switch, checkout, sync, merge,
  rebase, restack, cherry-pick, revert, stash, reset and land) the message
  ends with `nothing was changed` only when the command had changed
  nothing (no file or folder, record, kept copy or server request other
  than a read or a blob upload), or says that it had when that is certain;
  after such a request with no good answer, and for every other command,
  it says neither.
