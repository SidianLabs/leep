### A store can refuse rows from servers that do not know a kind's rules
- **Added.** `MetaStore` has a write guard for single kinds of derived rows,
  kept in the database, so it also stops an older server that is already
  running (ADR 0128). Nothing sets one yet; the review index will.
