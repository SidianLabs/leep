### A damaged working copy says how to keep the edits

- **Fixed.** A working copy whose `.leep/state.json` is missing or cannot
  be read, or whose `.leep` is a file, gets the same hint from every
  command: that leep changed no file, and how to keep the edits (a fresh
  `leep init` in a new folder, with this folder's files copied over it).
  `leep init` in a folder whose `.leep/config.json` names a server uses
  that server and says so, and `whoami` and `who` there still ask it.
