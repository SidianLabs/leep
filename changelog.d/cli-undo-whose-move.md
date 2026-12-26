### leep undo looks at whose moves it takes back
- **Changed.** `leep undo` compares the moves it would take back with the
  caller's principal. When one is someone else's (or has no recorded
  actor), it changes nothing and names them, with `leep revert ID` and a
  land, or the same undo with `--force`, as the ways on. `--to SEQ` checks
  every move since SEQ, reading at most 10000 entries. On a server without
  tokens it goes on and says it cannot tell moves apart.
- **Changed.** On success, `leep undo` says which way the ref went (back,
  forward or sideways), what it took back and by whom, and how many
  changesets leave the ref when that is a straight line. `--json` adds
  `direction`, `taken_back`, `leaving` and `forced`.
