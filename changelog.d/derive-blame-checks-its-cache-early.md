### A blame finds a blame cached a few versions back sooner
- **Changed.** A blame looked cached blames up 32 changers at a time, so a
  blame cached one or two versions back, the usual case after a land or
  two, was found only after the walk had gone 32 versions down. The walk
  now also reads the files and looks up the changers found so far after
  4, 12 and 28 steps, then goes on as before. A first blame makes at most
  three more lookups of the cache and three more reads of files, whatever
  the steps are.
  Answers and what is stored are unchanged.
