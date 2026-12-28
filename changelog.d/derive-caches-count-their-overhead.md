### The caches hold what their limits say
- **Fixed.** The byte-bounded caches charged an estimate of each value and
  nothing for the entry that holds it: the map slot, the `Arc`, malloc's
  rounding, and the fixed part of a decoded map. Small entries took 1.2 to
  8 times their charge, so `--derive-cache-bytes`, `--cache-bytes` and the
  pack cache held more than they said: in 20,000 lands of small changes the
  blob, pack and path-history caches were 1.4 to 1.7 times their gauges.
  Each entry is now charged what it keeps, within about 20% of malloc's own
  count (glibc on Linux). The limits are the same numbers, so a full cache
  holds fewer small entries, except the tree caches below.
- **Changed.** The tree, decoded node and derived node caches are 32 MiB
  each (were 16), so the default `--derive-cache-bytes` is 516 MiB (was
  468). Their old limits really held about twice their number in small tree
  nodes; the new ones keep about as many as before. Measured on a store of
  20,000 directories of 3 files and 723 changesets: a full repack's walk
  took 15 to 25% longer with the old limits under the new charges, and
  about 35% less than before with the new ones; directory reads and page
  listings beside 16 concurrent lands were as fast as before, and malloc
  held 90 to 125 MB less at the end. Peak resident memory varied by up to
  270 MB between runs of one build, so no change in peak is claimed. A
  server that sets `--derive-cache-bytes` itself keeps its total, and its
  shares shift a little towards the tree caches (each cache gets its
  default times the budget over 516 MiB instead of 468).
- **Changed.** `leep_derive_cache_bytes` has a `cache="unstored-tree-origins"`
  series, an estimate for the origin and depth maps of unstored trees
  (ADR 0069), bounded by entries: about 22 MB when full. The `ancestry`
  estimate is 290 bytes an entry, measured with its maps full (was 232).
- **Docs.** `docs/OPERATIONS.md`, "Memory per process", has the measured
  sizes.
