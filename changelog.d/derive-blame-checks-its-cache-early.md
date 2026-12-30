### A blame finds a blame cached a few versions back sooner
- **Changed.** A blame looked cached blames up 32 changers at a time, so a
  blame cached one or two versions back, the usual case after a land or
  two, was found only after the walk had gone 32 versions down. The first
  lookups now take 4, 8 and 16 changers, then 32 as before, in the walk in
  stretches and in the reference walk. A first blame of a long file makes
  at most three more lookups of the cache and three more reads of files.
  Answers and what is stored are unchanged.
