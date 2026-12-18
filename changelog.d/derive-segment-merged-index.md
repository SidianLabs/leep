### One merged index per derived segment family
- **Changed.** A derived segment lookup searched every live segment of its
  family, newest first: one binary search per segment, so a miss at 10,000
  segments took 3.8 ms. Each family now keeps one merged index in memory
  (nothing persisted): the segments published since the last fold plus
  levelled runs of 16-byte entries. A miss takes 16 to 29 ns from 10 to
  10,000 segments, and a hit 0.07 to 0.6 µs. A publish of a 16,384-key
  segment costs 2.3 to 5 ms amortized, and retiring one 2.5 ms at 10,000
  segments. The index adds about 18 bytes a key to the 40 the segment
  indexes hold, reported by the new gauge
  `leep_derived_segment_merged_bytes`. The rank inside a block is now
  counted by popcount.
