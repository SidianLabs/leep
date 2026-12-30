### The derived segments pass leaves the blob caches alone
- **Changed.** The content liveness walk of the derived segments pass
  (ADR 0106) reads every tree node of the retention window. It used to fill
  the blob cache (`--cache-bytes`) and the pack reader's cache of decoded
  objects with those nodes, pushing out what lands and reads use, and
  raising an idle server's memory by up to the cache sizes. It now reads
  through both caches without adding to them: what they hold is still used.
- **Added.** `BlobStore::get_many_passing`, a `get_many` that leaves the
  store's caches as they were. The default calls `get_many`; the blob cache,
  the filesystem and object stores, and the server's store wrapper
  override it.
