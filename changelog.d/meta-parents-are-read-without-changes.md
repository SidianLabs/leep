### History walks that need only parents read only parents
- **Added.** `MetaStore::get_parents` answers a batch of changesets'
  parents in the shape of `get_changesets`. On SQLite and Postgres it
  reads the rows as a stream and decodes and checks each one whole, as
  `get_changesets` does, but keeps only its parents. So a batch of wide
  changesets is no longer held at once. A damaged row fails it with the
  error `get_changesets` gives. Other stores answer from `get_changesets`.
- **Changed.** The repack order, the rederive plan, the walk that finds a
  derived kind's missing range, its first-parent chain walk and the bounded
  reachability walk read parents through it.
