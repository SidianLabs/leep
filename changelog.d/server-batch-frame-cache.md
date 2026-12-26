### Clones of one tree compress it once
- **Added.** The server keeps the zstd frames of the blob batches it
  answers in a bounded in-memory cache, by blob hash (ADR 0148):
  `--batch-frame-cache-bytes` / `LEEP_BATCH_FRAME_CACHE_BYTES`, default
  128 MiB, `0` turns it off. Later clones of the same tree are not
  compressed again, and need no compression slot, so many clones at once
  all get compressed answers. Entries used in the last 5 minutes are kept,
  so a tree larger than the cache still hits on the part it holds. New
  metrics: `leep_batch_frame_cache_hits_total`, `_misses_total`, `_bytes`
  and `_entries`.
