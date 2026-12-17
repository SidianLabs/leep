### The storage budget test no longer depends on the machine's speed
- **Tests.** `storage_stays_within_its_budgets` budgets the database growth
  of a `gc` in whole pages and the sealed content segments in bytes, waits
  for a late consolidation, and consolidates from a 64th of the packs on, so
  slow and fast machines measure the same storage.
