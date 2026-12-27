### A switch back names a commit left behind there
- **Changed.** `leep switch NAME` and `leep status` on `NAME` say when a
  commit made for `NAME` was left behind by an earlier switch or checkout
  and `NAME` does not hold it, with `leep merge ID` to bring it back.
  `--json` adds `left_behind` to both. The look takes 1 s at most, and
  nothing more is asked of the server when nothing was left behind.
- **Added.** `leep branch --left --forget ID` drops a commit from the
  working copy's list of those left behind.
