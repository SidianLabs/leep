### Soak: tighter limits on memory that grows
- **Added.** `leep-soak --max-index-kib-per-land` (3) judges what the server
  holds of its derived segments, which grows with the repository by design,
  and `--max-held-rest-mib-h` (120) the growth per hour of everything else
  outside the caches. The limits on both together stay as they were
  (`--max-held-kib-per-land` 24, `--max-held-mib-h` 160).
- **Changed.** In the check of RSS against the server's bounds the segment
  indexes count with what the compactor keeps, but for no more than that
  growth per land. They counted in full before, so indexes that grew too
  much raised their own bound.
