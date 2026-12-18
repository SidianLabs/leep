### Derived segment keys are held once in memory
- **Changed.** A folded derived segment's index no longer keeps its own
  sorted key array and ordinal maps: the merged index's runs hold each key
  once, with its slot and ordinal (40 bytes), and a table from each
  segment's ordinals to their places in the run, which the segment reads
  its keys through (values name earlier keys of their segment by
  ordinal). Family index memory falls from about 58 to about KEYS_AFTER
  bytes a key (PERFORMANCE.md, "Merged segment index"). Nothing persisted
  changes. `leep_derived_segment_index_bytes` now counts only the keys of
  segments not folded yet, and `leep_derived_segment_merged_bytes` the
  folded ones'.
- **Changed.** The compactor still reuses the view's indexes, folded ones
  included, and finds each listed key's holder through a run once per page
  rather than through each segment.
- **Tests.** Folded segments read every value of real histories as the
  decoded ones do, and old snapshots keep their answers; a pass reads no
  index blob the view holds; the crate's unit tests fold after two
  segments, so the read path and the compactor meet folded segments
  throughout.
