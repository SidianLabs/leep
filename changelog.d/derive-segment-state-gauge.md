### A gauge for what the segment compactor holds in memory
- **Added.** `leep_derived_segment_state_bytes{family}`: about the bytes a
  server's derived segment compactor keeps between passes. It grows with the
  repository, about 72 bytes for each segmented search row and at least 37
  for each file and tree node that search retention keeps, and no metric
  showed it.
