### Storing creates stay cheap on long unlanded lines
- **Fixed.** Every ninth create on an unlanded line stores its tree
  (ADR 0069). It took the nodes earlier storing creates or lands had stored
  for unstored still: it derived them again, one at a time once the
  unstored-node cache had dropped them, and wrote them again. On a server
  that saw a line of 72 creates without a land, the storing create grew from
  about 2 s to 43 s; a restart or a land of the line reset it. A create now
  forgets which unstored tree built the nodes it has made durable, and takes
  only nodes still known unstored from the caches; it asks the store for the
  rest.
