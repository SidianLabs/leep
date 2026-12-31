### A damaged working copy says how to keep the edits

- **Fixed.** A working copy whose `.leep/state.json` or `.leep/config.json`
  is missing or cannot be read, or whose `.leep` is a file or a link to
  nothing, gets the same hint from every command: that leep changed no
  file, and the steps that keep the edits without taking back what others
  landed since. When state.json still names a whole base the server has,
  a fresh working copy in a new folder is moved to that base before the
  folder's files are copied over it, then committed, synced and landed.
  Without one, only the edited files are copied, and `leep diff` is read
  before committing so that nobody else's change is taken out. `leep init`
  refuses a folder with a `.leep` in any form before it asks any server.
