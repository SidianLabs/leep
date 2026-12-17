### Starting a branch keeps uncommitted changes
- **Changed.** `leep switch -c NAME` no longer refuses when there are
  uncommitted changes: the branch starts at the working copy's base, so they
  stay. `leep switch -c NAME REV` still refuses when `REV` is elsewhere.
- **Added.** `leep fetch`, `pull`, `push`, `clone` and `add` say which Leep
  command does that job instead of suggesting commands with similar names.
