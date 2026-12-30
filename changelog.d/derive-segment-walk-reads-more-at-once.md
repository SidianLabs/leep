### The derived segments pass reads more tree nodes at once
- **Changed.** The content liveness walk of the derived segments pass
  (ADR 0106) read 64 tree nodes a call. Its reads now start at 64 in each
  level and double over narrow nodes up to 1,024. On the object store a
  call is one plan of ranged fetches, so a cold walk sends far fewer
  requests, fetches fewer bytes and takes less processor time. A batch of
  reads holds at most 1,024 nodes, 262,144 entries and 8 MiB of nodes as
  read (decompressed), with the lengths taken from the pack indexes before the read, so
  1,024 versions of a wide directory are never read at once; a node whose
  length the store does not know (not packed yet) is read at most 64 at a
  time, as before.
- **Added.** `BlobStore::read_lens`, the length of each of a list of
  hashes where the store knows it without reading (the filesystem and
  object stores, from the indexes of the packs they have listed). The
  default knows none; the blob cache and the server's store wrapper pass it
  on.
- **Fixed.** On the object store, when a pack the walk is reading was
  repacked away since it was listed, the walk lists `packs/` again and
  plans what is left on the new listing, instead of reading every object
  that pack held one at a time. Objects that must be read alone are read
  32 at once.
