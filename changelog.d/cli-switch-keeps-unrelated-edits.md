### `leep switch` keeps changes it does not touch
- **Changed.** `leep switch REF` goes on when no uncommitted change is on a
  path it writes or removes, as git does, and keeps those changes as they
  are; the switch line says how many, and `--json` adds `kept_paths`. It
  refused every uncommitted change before. A change on a path it writes, or
  a file or folder in the way of one, still stops it before it writes
  anything, and is now named.
