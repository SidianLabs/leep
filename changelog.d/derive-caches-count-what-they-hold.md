### The ancestry and batch frame caches count what they hold
- **Fixed.** The ancestry cache and the `POST /v1/blobs/batch` frame cache
  now count their hash tables' whole room, which removals never give back,
  the frame cache's order nodes, and what malloc adds to each frame, so
  that their limits bound real memory. Counted by entries, or by frame
  size plus a constant, each could hold 10 to 15% more than its limit
  (`leep_derive_cache_bytes{cache="ancestry"}`, `leep_batch_frame_cache_bytes`).
  The limits and flags are unchanged. The frame cache now holds fewer
  entries at the same limit. The ancestry cache is now bounded by bytes
  per map, 290 for each entry of its former entry bound. With one parent
  an entry it holds as many as before at the default (262,143 a map) and
  about as many at a smaller `--derive-cache-bytes` (31,600 against
  32,513 at 64 MiB); more when entries own no parents, and fewer when
  they are merges.
- **Changed.** When its table is full and a doubled one does not fit
  within its limit beside what it holds, the frame cache keeps the table: it frees a
  sixteenth of it and moves its entries into a new one of the same size,
  which clears the slots pushed-out entries leave deleted
  (`leep_batch_frame_cache_rebuilds_total`,
  `leep_batch_frame_cache_rebuild_seconds`).
- **Tests.** Each cache is filled, pushed out and read in a process of its
  own and its count held against `mallinfo2`; the frame cache also churns
  at a full table, with and without entries that age, and with small
  frames.
- **Added.** `leep_blob_pack_index_bytes`: what the packed blob store's
  loaded pack indexes hold, with each pack's id and tombstones. It has no
  limit and grows with the packed objects.
- **Added.** `leep_notices_remembered_bytes`: what the server remembers
  about notices said to each session and the `landed` walks it keeps, set
  at each purge of that memory.
- **Changed.** `leep-soak` counts what the batch frame cache and the pack
  indexes hold, by their gauges, in the bounds it holds the server's RSS
  to at the end (`--max-rss-over-bounds-mib`, still 384 MiB); its summary
  says how much of the bounds they were.
