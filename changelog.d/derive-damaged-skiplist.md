### Damaged ancestry and root tree rows no longer fail every land
- **Fixed.** A `skiplist`, `generation` or `root_tree` row that did not
  decode failed every read of it. On a ref's head, or on a changeset its
  first-parent chain passes, that was every non-fast-forward land onto
  the ref, and for a generation or root tree row every changeset created
  on it. Such a row is now computed for the read and not written: an
  ancestry row from the parents' rows, a root tree from the changeset and
  its first parent's tree, in memory, storing no node. A run of them is
  computed with a stack, not recursion, and a changeset created on one
  stores its true rows. The GC mark still reads the root tree row itself
  and computes the root as before. `verify --full` still reports the row and
  `leep-server repair rederive --kind KIND` rewrites it. A new counter,
  `leep_derived_damaged_rows_total{kind}`, counts each once per process.
- **Tests.** A copy made while the changeset sweep runs keeps its rebase
  chain once it is put on a ref: tests cover a copy made by `/v1/rebase`
  and then moved onto a ref, as `leep restack` does, and a git import
  whose ref move brings a copy into the ref's landed-copy window.
- **Docs.** The roadmap's two open self-hosting items, on copies made
  inside the sweep's fence and on damaged rows in a land's window, are
  ticked, and the M5 clock's last result names the 2026-12-21 soak and the
  2026-12-24 fault sweep and fuzz runs.
