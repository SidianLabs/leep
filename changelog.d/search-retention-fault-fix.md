### Retention fault sweep reads a fresh segment view
- **Tests.** The search retention fault sweep failed on seed 60324 with
  "filter ... stored without the row of file ...", but the store was
  intact. Its fault-free compaction passes retire rows into segments at
  once, and the checking reader still held a segment manifest from before
  them. The reader now refreshes its view before the closure check, and a
  test pins seed 60324.
