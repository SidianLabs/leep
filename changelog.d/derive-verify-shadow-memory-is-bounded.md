### A full verify holds what the store lacks, not the history it derives
- **Fixed.** `verify --full` kept in memory every derived row its
  recomputations wrote, so its memory grew with the history (issue 167).
  It now keeps a written row only if the store does not hold exactly
  those bytes, reading the store in batches after each changeset, and
  drops the rest, which reads then find in the store. What it holds grows
  with the damage it finds and the rows the store lacks. Reports are
  unchanged.
