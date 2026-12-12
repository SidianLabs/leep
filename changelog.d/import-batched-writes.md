### Batched import writes
- **Changed.** `leep-git import` stores changesets in batches (ADR 0115): one
  metadata transaction and about one pack of tree nodes per 512 commits,
  instead of one transaction and a durable write per tree node for every
  commit. `--batch-commits N` sets the batch size; `--batch-commits 1`
  stores each commit alone. A failed import keeps what it stored, and a
  rerun starts after it.
- **Added.** `Repo::write_batch` in leep-derive: stage many client
  changesets and store them with one flush, each stored as a lone create
  would store it.
