### Read-only commands name a damaged working copy
- **Fixed.** In a working copy whose `.leep/state.json` or
  `.leep/config.json` could not be read, `log`, `show`, `cat`, `search`,
  `refs`, `reflog`, `undo` and the other commands that also work outside a
  working copy went to the server's `main` and dropped the error. So they
  answered for `main` in place of the working copy's ref, and `undo` with
  no ref took back a move on `main`. They now fail naming the file and
  send nothing, with or without `LEEP_SERVER` (which used to warn and read
  on; ADR 0136 is amended). Outside any working copy they go to the server
  as before.
