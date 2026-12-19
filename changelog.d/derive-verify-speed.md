### `verify --full` takes a fifth of the time on long histories
- **Changed.** `leep-server verify --full` compares tree filter rows in
  history order, once per kind, under the changeset that reaches each tree,
  and only the rest in key order. It reads the stored rows of a window of
  changesets together, and keeps recently read history chunks. On a soak
  store of 13,148 changesets, a run with the default blame budget takes
  332 s instead of 1,805 s.
- **Changed.** Blame rows are recomputed within a time budget, 30 s by
  default, starting at an offset taken from the clock, so runs on different
  days check different rows. A recomputation walks the file's history,
  about 3 s a row at 13,000 changesets, and a difference only adds a note.
  The report says how many rows were recomputed and from which offset.
  `--blame-offset N` repeats a run's choice, and `--blame-recompute all`
  recomputes every row, as before.
- **Docs.** OPERATIONS.md gives the time per changeset and the memory,
  about 2-3 MiB per 10,000 changesets, and describes the blame budget.
- **Tests.** Each tree node is read about once per filter kind in a
  soak-shaped history (eight times before). A damaged tree row is found in
  history order or in key order. Blame rows are recomputed within a budget
  from an offset.
