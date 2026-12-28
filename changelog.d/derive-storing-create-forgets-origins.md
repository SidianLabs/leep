### Storing creates stay cheap on long unlanded lines
- **Fixed.** Every ninth create on an unlanded line stores its tree
  (ADR 0069). It asked for the unstored nodes it keeps one at a time, and
  once the unstored-node cache was full each one derived its changeset's
  trees again, so on a server that saw many creates without a land the
  storing create grew from about 1 s to tens of seconds. It now derives its
  parent's line once from the nearest stored tree, whatever the cache
  holds. The nodes it stored also stayed known as unstored, and later
  storing creates wrote them again: a create now forgets the nodes it has
  made durable, their origins and cached copies, once its changeset row is
  stored, and `materialize_tree` does the same after its puts.
