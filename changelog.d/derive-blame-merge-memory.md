### Blame folds each side of a merge when it is replayed
- **Changed.** Blame folds each other parent of a merge into the merge when
  that parent is replayed, and keeps for each line the credit of the
  lowest-numbered parent that keeps it, as applying the parents in order
  does; a line's credit is held as an index into the blame's own list of
  changesets. Versions' texts are kept from one window of the replay to
  the next up to 64 MiB and read again past that. Answers and the cached
  blame rows are unchanged (ADR 0065).
- **Tests.** `cargo bench -p leep-derive --bench repo_ops -- blame` times a
  cold blame down a long history, across merged branches and at a merge of
  64 parents.
