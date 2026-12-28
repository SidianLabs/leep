### The background repack uses the server's segment indexes
- **Fixed.** The background repack's walk read the store through a handle
  of its own, which held one more copy of every derived segment index and
  of the merged index. Both copies together took about twice what
  `leep_derived_segment_index_bytes` and `leep_derived_segment_merged_bytes`
  say, and grew with the store. The walk now uses the server's copy. It
  still reads segments through caches of its own, so a walk over all of
  history does not push out what readers use.
