### A switch back names a commit left behind there
- **Changed.** `leep switch NAME` and `leep status` on `NAME` say when a
  commit made for `NAME` was left behind by an earlier switch or checkout
  and `NAME` does not hold it, with `leep merge ID` to bring it back.
  `--json` adds `left_behind` to both. A commit counts as held when the
  ref's history holds it, a squash the server counts holds it, a copy a land
  made is found, or one of the ref's newest 32 changesets above the
  commit's merge base with it has its tree; a commit that undoes a change,
  whose tree an older changeset has, is still named. The look takes 1 s at
  most, and nothing more is asked of the server when nothing was left
  behind.
- **Added.** `leep branch --left --forget ID` drops a commit from the
  working copy's list of those left behind.
