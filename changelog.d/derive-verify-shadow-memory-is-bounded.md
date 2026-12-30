### Full verify and dry-run repair hold what the store lacks, not the history
- **Fixed.** `verify --full` and `repair --dry-run` kept in memory every
  derived row their recomputations wrote, so their memory grew with the
  history (issue 167). They now keep a written row only if the store does
  not hold exactly those bytes, reading the store in batches after each
  changeset or batch of rows, and drop the rest, which reads then find in
  the store. What they hold grows with the damage they find and the rows
  the store lacks. Reports are unchanged.
