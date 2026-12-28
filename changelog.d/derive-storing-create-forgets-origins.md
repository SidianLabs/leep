### Storing creates no longer write stored nodes again
- **Fixed.** Every ninth create on an unlanded line stores its tree
  (ADR 0069). The nodes it stored stayed known as unstored, so each later
  storing create on the line wrote them again and, once the unstored-node
  cache had dropped them, derived their trees again one node at a time. A
  create now forgets the nodes it has made durable, their origins and
  cached copies, once its changeset row is stored, and so asks the store
  for them; `materialize_tree` does the same after its puts.
