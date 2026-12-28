### The caches hold what their limits say
- **Fixed.** The byte-bounded caches charged an estimate of each value and
  nothing for the entry that holds it: the map slot, the `Arc`, malloc's
  rounding, and the fixed part of a decoded map. Small entries took 1.2 to
  8 times their charge, so `--derive-cache-bytes`, `--cache-bytes` and the
  pack cache held more than they said: in 20,000 lands of small changes the
  blob, pack and path-history caches were 1.4 to 1.7 times their gauges.
  Each entry is now charged what it keeps, within about 20% of malloc's own
  count (glibc on Linux). The limits are the same numbers, so a full cache holds fewer small
  entries.
- **Changed.** `leep_derive_cache_bytes` has a `cache="unstored-tree-origins"`
  series, an estimate for the origin and depth maps of unstored trees
  (ADR 0069), bounded by entries: about 22 MB when full. The `ancestry`
  estimate is 290 bytes an entry, measured with its maps full (was 232).
- **Docs.** `docs/OPERATIONS.md`, "Memory per process", has the measured
  sizes.
