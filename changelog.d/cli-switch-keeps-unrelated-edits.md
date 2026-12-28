### `leep switch` keeps changes it does not touch
- **Changed.** `leep switch REF` goes on when no uncommitted change is on a
  path it writes or removes, as git does, and keeps those changes as they
  are; the switch line says how many, and `--json` adds `kept_paths`. It
  refused every uncommitted change before. A change on a path it writes, or
  a file or folder in the way of one, still stops it before it writes
  anything, and is now named.
- **Changed.** A change of mode, or a link in place of a file, counts as an
  uncommitted change the switch would overwrite, as an edit does. Where the
  disk folds case, an untracked file under another spelling of a path a
  switch, `checkout`, `sync` or `land` writes is refused, also when one of
  them finishes a cut-off run.
- **Note.** `leep switch -c NAME REV` looks for changes it would overwrite
  before it creates the branch, but something in the way of a file (a
  folder, an ignored file) is found only after: the branch then stays on
  the server, and the error says so and how to delete it.
