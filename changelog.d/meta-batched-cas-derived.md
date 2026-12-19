### A squash's held rows are swapped in batches
- **Added.** `MetaStore::cas_derived_many` swaps up to 256 derived rows of
  one kind in one round trip and says which swaps took. Each swap is atomic
  on its own row. Postgres does it in one statement, with rows locked in key
  order; SQLite does it in one transaction.
- **Changed.** A squash's `squash-held-v1` appends (ADR 0129) use it. A
  squash of 1,000 changesets now makes 4 batched swaps in its create and 4
  in its land, where it made 1,000 swaps, four at a time. Only the rows
  whose swap lost are read and swapped again.
