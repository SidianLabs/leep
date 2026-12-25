### Published times for verify and GC against history length
- **Docs.** `docs/PERFORMANCE.md`, "Verify and GC against history length",
  gives the time and peak memory of `leep-server verify`, `verify --full`
  and the full and incremental GC marks at 10,000, 30,000 and 100,000
  changesets, warm, and the full mark cold, measured on SQLite and a local
  file:// blob store on 8 vCPU and 8 GB, so an operator can plan a
  maintenance window. Object stores and Postgres were not measured. The
  full mark grows somewhat faster than the history. `docs/OPERATIONS.md`
  links it from "Verify and repair" and "Blob garbage collection", and
  the ROADMAP ticks M6's item for it (the milestone stays open).
