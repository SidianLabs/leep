### The derived segments pass reads more tree nodes at once
- **Changed.** The content liveness walk of the derived segments pass
  (ADR 0106) read 64 tree nodes a call. Its reads now start at 64 in each
  level and double over narrow nodes up to 1,024. On the object store a
  call is one plan of ranged fetches, so a cold walk sends far fewer
  requests, fetches fewer bytes and takes less processor time. After wide
  nodes a read still asks for only as many as 262,144 entries of that
  width, so a level of wide directories holds about what it held before; a
  read that follows 960 narrow nodes of a level can hold 1,024 nodes of
  unknown width.
- **Fixed.** On the object store, when a pack the walk is reading was
  repacked away since it was listed, the walk lists `packs/` again and
  plans what is left on the new listing, instead of reading every object
  that pack held one at a time. Objects that must be read alone are read
  32 at once.
