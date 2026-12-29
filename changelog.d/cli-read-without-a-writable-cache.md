### Reads go on without a cache that cannot be written
- **Fixed.** With a cache folder that is read-only or on a full disk,
  `leep diff`, `leep show` with a diff, and the file reads of `leep-mcp`
  failed though the content had arrived, and `leep status` missed renames
  of edited files. They now answer, and stderr says once that the cache
  cannot be written. Content is still checked against its hash. Commands
  that write files from the cache (`leep init`, `leep switch`, `leep
  restore`) still stop, before they write anything.
