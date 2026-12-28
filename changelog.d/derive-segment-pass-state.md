### Derived segment passes keep half as much between them
- **Changed.** What a server remembers of the code search segments between
  two passes takes about half the memory: 39 MiB instead of 79 on a store of
  68,000 lands. A segmented row takes about 30 bytes instead of 72: 8 for
  its size and keyframe (its key is read from the segment's index, which the
  server holds anyway) and 33 for each keyframe, once a segment. The
  files and tree nodes search retention keeps take about 37 bytes each
  instead of 42 to 85. `leep_derived_segment_state_bytes` counts it. It still
  grows with the repository.
