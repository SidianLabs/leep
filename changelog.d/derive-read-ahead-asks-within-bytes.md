### History walks read ahead within bytes
- **Added.** `MetaStore::get_changesets_within` reads a prefix of a batch of
  changesets that holds about a given number of bytes once decoded. On
  Postgres the server stops sending rows near that size, and the answer
  says how far it got, so an id past the cut is never answered as absent;
  SQLite reads the batch and makes the same cut before decoding. Both stop
  decoding at the budget.
- **Changed.** The log's read-ahead and range derivation read changesets
  through it. A log of wide changesets holds a few batches' worth of
  changesets ahead of the walk instead of up to 512 of them, and a range
  derivation's reads end where its byte allowance runs out instead of after
  256 changesets. The answers are the same. A log of wide changesets
  holds a fraction of the memory it did; its summary is a few percent
  slower, and a full log is not. A log over many old merged branches of
  wide changesets is slower, since it reads some changesets a second time
  rather than hold them; none is read more than twice. Range
  derivation makes more, smaller reads. Their changeset reads now count
  under `op="get_changesets_within"` in `leep_meta_statements_total`,
  where they counted under `get_changesets`.
