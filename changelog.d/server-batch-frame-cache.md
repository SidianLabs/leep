### Later clones of a tree are not compressed again
- **Added.** The server keeps the zstd frames of the blob batches it
  answers in a bounded in-memory cache, by blob hash (ADR 0148):
  `--batch-frame-cache-bytes` / `LEEP_BATCH_FRAME_CACHE_BYTES`, default
  128 MiB, `0` turns it off. Clones after the first take the tree's
  frames from the cache and need no compression slot, so many clones at
  once all get compressed answers; clones that start at the same moment may
  each compress. Entries used in the last 5 minutes are kept, so a tree
  larger than the cache still hits on the part it holds, but while one tree
  that fills the cache is cloned at least every 5 minutes, another gets no
  room (the misses counter shows it; raise the size). The cache measured
  up to 1.35 times what it holds in resident memory, so about 170 MB when
  the default fills. New
  metrics: `leep_batch_frame_cache_hits_total`, `_misses_total`, `_bytes`
  and `_entries`.
