### Read-only commands name a damaged working copy
- **Fixed.** In a working copy whose `.leep/state.json` or
  `.leep/config.json` could not be read, `log`, `show`, `cat`, `search`,
  `refs`, `reflog`, `undo` and the other commands that also work outside a
  working copy went to the server's `main` and dropped the error. So they
  answered for `main` in place of the working copy's ref, and `undo` with
  no ref took back a move on `main`. They now fail naming the file and
  send nothing, with or without `LEEP_SERVER` or `--server` (`LEEP_SERVER`
  used to warn and read on; ADR 0136 is amended). The error says to run
  the command from outside the working copy to ask the server alone. The
  same holds for the commands that take a default from the working copy:
  `session start`, `session update` without a session key, `session end`
  and `show` without an id or session key, `who --overlaps` without a
  session key, `note add` without `--at`, `note list` and `context`
  without `--ref`, and `work start`. The rest of that group (`whoami`,
  `watch`, `session list`, `who`, the note commands that take an id, and
  the like) takes only extras from the working copy: it goes on without
  them and says so in one warning. A `.leep` that is not a folder counts
  as damaged. Outside any working copy the commands go to the server as
  before, and `undo` there needs a ref (`leep undo main`).
