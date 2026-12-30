### The derived segments pass leaves the blob caches alone
- **Changed.** The content liveness walk of the derived segments pass
  (ADR 0106) reads every tree node of the retention window. It used to fill
  the blob cache (`--cache-bytes`) and the pack reader's cache of decoded
  objects with those nodes, pushing out what lands and reads use, and
  raising an idle server's memory by up to the cache sizes. It now reads
  through both caches without adding to them: what they hold is still used.
  A node it misses is asked for again as before (ADR 0070), and that rare
  second read is still kept.
  The walk now reads each level in the order the store reads best, with a
  small cache of decoded objects that lives for one read, so on a repacked
  store it decodes each delta chain about once and costs no more processor
  time than before; the order of the keys it finds is unchanged.
  On the object store, it fetches the frames of a read's delta chains
  together, one batched ranged request per pack, instead of one per object,
  so the walk sends far fewer requests and fetches fewer bytes.
- **Added.** `BlobStore::get_many_passing`, a `get_many` that leaves the
  store's caches as they were. The default calls `get_many`; the blob cache,
  the filesystem and object stores, and the server's store wrapper
  override it.
- **Added.** `BlobStore::read_order`, the positions of a list of hashes in
  the order the store reads them best (by pack and offset for packed
  stores), a hint from what the store already knows. The default is the
  order asked; the blob cache and the server's store wrapper pass it on.
