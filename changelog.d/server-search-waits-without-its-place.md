### A search that waits for the index keeps no other search out
- **Fixed.** A search sent without a `Leep-Indexing` header (an older
  client, `curl`, a script) held one of the server's few `search` permits
  (`--read-concurrency`) while it waited up to `--index-wait` for an index
  that was behind, so one or two of them had every other search refused. It
  now gives the permit back for the wait and takes the next one that frees
  after it. If none frees within `--index-wait` again, it is refused with
  503 and `Leep-Refused: read-class`, as by a full class
  ([ADR 0060](../docs/adr/0060-land-admission-and-read-limits.md), amendment of
  2026-12-29).
