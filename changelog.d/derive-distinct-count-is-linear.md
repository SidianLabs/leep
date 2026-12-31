### upgrade-index counts faster on stores with many segments
- **Fixed.** Counting the keys a derived segment family holds, which
  `leep-server upgrade-index` does for each kind it counts exactly, looked
  each key up in every newer segment, so its time grew with the square of
  the live segments. It is now one pass over the merged index of the
  family's segments, with the same count (issue 298).
